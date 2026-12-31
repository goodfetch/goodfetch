//! Single-hop `run_moved` redirect orchestration and redirect-aware supervised
//! continuation handles for [`super::EngineLink`] (ADR 0055; spec #5151,
//! ticket #5159).
//!
//! Respects `crates/goodfetch-mcp/modules.toml` (`engine = ["sync"]`):
//! continuation expiry is injected through [`ExpiryBudget`] without importing
//! `crate::continuation`.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::connection::CancelledBy;
use goodfetch_protocol::jsonrpc::{ErrorObject, TraceContext};
use goodfetch_rpc_client::call_bounds::CallBounds;
use goodfetch_rpc_client::deadline::{Deadline, redirect_engine_deadline};
use goodfetch_rpc_client::redirect::{
    GreetedRedirect, RedirectOrchestrator, run_moved_advertise_url,
};
use goodfetch_rpc_client::wire::patch_map_timeout;
use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::actor::build_hello_params;
use super::admission::{
    Admission, CallFailure, CallMeta, CancelReply, cancelled_call_error, connection_closed_error,
};
use super::{CallOutcome, EngineLink, EngineLinkConfig, ProgressUpdate};
use crate::sync::Mutex;

/// Shared redirect configuration attached to a primary [`EngineLink`] when
/// `EngineLinkConfig::redirect_dialer` is configured.
#[derive(Clone, Debug)]
pub(super) struct RedirectContext {
    pub(super) orchestrator: RedirectOrchestrator,
    /// Config cloned onto temporary redirected links with `redirect_dialer: None`
    /// and `connect_timeout: None` so a second consecutive `run_moved` surfaces
    /// unchanged without looping.
    pub(super) temp_config: EngineLinkConfig,
    pub(super) bounds: CallBounds,
}

/// Closes a temporary redirected [`EngineLink`] on drop unless already closed
/// asynchronously via [`Self::close`].
pub(super) struct TempLinkGuard(Option<EngineLink>);

impl TempLinkGuard {
    pub(super) fn new(link: EngineLink) -> Self {
        Self(Some(link))
    }

    pub(super) fn link(&self) -> &EngineLink {
        self.0
            .as_ref()
            .expect("invariant: TempLinkGuard holds link until closed or dropped")
    }

    pub(super) async fn close(mut self) {
        if let Some(link) = self.0.take() {
            link.close().await;
        }
    }
}

impl Drop for TempLinkGuard {
    fn drop(&mut self) {
        if let Some(link) = self.0.take() {
            link.close_now();
        }
    }
}

/// Closes a temporary dial [`TaskTracker`] if a redirect handshake future is
/// dropped mid-dial before ownership transfers to a greeted [`EngineLink`].
pub(super) struct TrackerCloseGuard(Option<TaskTracker>);

impl TrackerCloseGuard {
    pub(super) fn new(tasks: TaskTracker) -> Self {
        Self(Some(tasks))
    }

    pub(super) fn tracker(&self) -> &TaskTracker {
        self.0
            .as_ref()
            .expect("invariant: TrackerCloseGuard holds tracker until taken")
    }

    pub(super) fn take(mut self) -> TaskTracker {
        self.0
            .take()
            .expect("invariant: TrackerCloseGuard holds tracker until taken")
    }

    pub(super) async fn close_and_wait(mut self) {
        if let Some(tasks) = self.0.take() {
            tasks.close();
            tasks.wait().await;
        }
    }
}

impl Drop for TrackerCloseGuard {
    fn drop(&mut self) {
        if let Some(tasks) = self.0.take() {
            tasks.close();
        }
    }
}

/// Admission-fixed expiry budget for a [`SupervisedEngineCall`], decoupled
/// from `crate::continuation` so `engine` remains independent (`modules.toml`).
#[derive(Clone)]
pub struct ExpiryBudget {
    now_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
    expires_at_ms: u64,
}

impl fmt::Debug for ExpiryBudget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExpiryBudget")
            .field("expires_at_ms", &self.expires_at_ms)
            .finish_non_exhaustive()
    }
}

impl ExpiryBudget {
    /// Creates an expiry budget backed by an injected millisecond clock and
    /// fixed `expires_at_ms` epoch timestamp.
    #[must_use]
    pub fn from_clock_ms(
        now_ms: impl Fn() -> u64 + Send + Sync + 'static,
        expires_at_ms: u64,
    ) -> Self {
        Self {
            now_ms: Arc::new(now_ms),
            expires_at_ms,
        }
    }

    /// Returns the strictly positive duration remaining before expiry, or
    /// `None` once the budget has elapsed.
    #[must_use]
    pub(super) fn remaining(&self) -> Option<Duration> {
        self.expires_at_ms
            .checked_sub((self.now_ms)())
            .filter(|&rem| rem > 0)
            .map(Duration::from_millis)
    }
}

enum SupervisedCancelTarget {
    Primary {
        req_id: i64,
        admission: Arc<Admission>,
    },
    Handshaking {
        cancel: CancellationToken,
    },
    Redirected {
        req_id: i64,
        admission: Arc<Admission>,
    },
    Done,
}

struct SupervisedCancelState {
    cancel_requested: bool,
    target: SupervisedCancelTarget,
}

enum CancelAction {
    Call(i64, Arc<Admission>),
    Handshake(CancellationToken),
    None,
}

/// Cloneable, redirect-aware cancellation trigger for a
/// [`SupervisedEngineCall`].
///
/// Routes `request_cancel` to the primary link before redirect, aborts the
/// redirect dial/`hello` handshake immediately if called mid-handshake, and
/// sends `$/cancel` to the temporary redirected link once dispatched.
#[derive(Clone)]
pub struct SupervisedCancelHandle {
    state: Arc<Mutex<SupervisedCancelState>>,
}

impl fmt::Debug for SupervisedCancelHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SupervisedCancelHandle")
            .finish_non_exhaustive()
    }
}

impl SupervisedCancelHandle {
    /// Requests cancellation of the bound invocation without discarding its
    /// engine reply channel (preserving `#4870` place-holding and resolving
    /// cancel-vs-delivery races accurately).
    pub fn request_cancel(&self) {
        let action = {
            let mut state = self.state.lock();
            state.cancel_requested = true;
            match &state.target {
                SupervisedCancelTarget::Primary { req_id, admission }
                | SupervisedCancelTarget::Redirected { req_id, admission } => {
                    CancelAction::Call(*req_id, Arc::clone(admission))
                }
                SupervisedCancelTarget::Handshaking { cancel } => {
                    CancelAction::Handshake(cancel.clone())
                }
                SupervisedCancelTarget::Done => CancelAction::None,
            }
        };
        match action {
            CancelAction::Call(req_id, admission) => {
                admission.cancel(req_id, CancelReply::AwaitTerminal);
            }
            CancelAction::Handshake(cancel) => {
                cancel.cancel();
            }
            CancelAction::None => {}
        }
    }
}

/// Saved invocation payload held only when a [`RedirectContext`] is attached
/// so a primary `run_moved` (answered before execution under ADR 0055) can be
/// followed once without copying anything on non-redirecting links.
pub(super) struct SupervisedRedirectPayload {
    pub(super) context: Arc<RedirectContext>,
    pub(super) shared_across_callers: bool,
    pub(super) method: String,
    pub(super) arguments: Map<String, Value>,
    pub(super) trace: TraceContext,
    /// Cloned sender kept alive across primary `run_moved` so
    /// `spawn_continuation_supervisor` does not close `eng_progress_rx`
    /// before the redirected target begins streaming progress.
    pub(super) progress: Option<mpsc::Sender<ProgressUpdate>>,
    pub(super) meta: CallMeta,
}

struct SupervisedDropGuard {
    state: Arc<Mutex<SupervisedCancelState>>,
    temp_link: Option<EngineLink>,
    armed: bool,
}

impl SupervisedDropGuard {
    fn new(state: Arc<Mutex<SupervisedCancelState>>) -> Self {
        Self {
            state,
            temp_link: None,
            armed: true,
        }
    }

    fn attach_temp_link(&mut self, link: EngineLink) {
        self.temp_link = Some(link);
    }

    fn disarm_and_take_temp_link(&mut self) -> Option<EngineLink> {
        self.armed = false;
        if let Some(mut state) = self.state.lock_if_live() {
            state.target = SupervisedCancelTarget::Done;
        }
        self.temp_link.take()
    }
}

impl Drop for SupervisedDropGuard {
    fn drop(&mut self) {
        if self.armed {
            // Cancel the active call / abort the handshake BEFORE closing the
            // temporary link so `$/cancel` enters the actor inbox ahead of
            // `Close` and flushes through `try_flush_pending_controls`.
            let target = self.state.lock_on_drop().map(|mut state| {
                std::mem::replace(&mut state.target, SupervisedCancelTarget::Done)
            });
            if let Some(target) = target {
                match target {
                    SupervisedCancelTarget::Primary { req_id, admission }
                    | SupervisedCancelTarget::Redirected { req_id, admission } => {
                        admission.cancel(req_id, CancelReply::Discard);
                    }
                    SupervisedCancelTarget::Handshaking { cancel } => {
                        cancel.cancel();
                    }
                    SupervisedCancelTarget::Done => {}
                }
            }
        }
        if let Some(temp_link) = self.temp_link.take() {
            temp_link.close_now();
        }
    }
}

/// An admitted engine call owned by a supervised continuation task rather than
/// a single MCP request future.
pub struct SupervisedEngineCall {
    cancel_state: Arc<Mutex<SupervisedCancelState>>,
    reply_rx: oneshot::Receiver<Result<CallOutcome, CallFailure>>,
    redirect: Option<Box<SupervisedRedirectPayload>>,
    expiry: Option<ExpiryBudget>,
}

impl SupervisedEngineCall {
    pub(super) fn new(
        req_id: i64,
        admission: Arc<Admission>,
        reply_rx: oneshot::Receiver<Result<CallOutcome, CallFailure>>,
        redirect: Option<Box<SupervisedRedirectPayload>>,
    ) -> Self {
        let cancel_state = Arc::new(Mutex::new(SupervisedCancelState {
            cancel_requested: false,
            target: SupervisedCancelTarget::Primary { req_id, admission },
        }));
        Self {
            cancel_state,
            reply_rx,
            redirect,
            expiry: None,
        }
    }

    /// Attaches the continuation's admission-fixed expiry budget so `run_moved`
    /// redirects are refused past expiry and handshake timeouts clamp to the
    /// tighter of `timeout.connect` and remaining expiry.
    #[must_use]
    pub fn with_expiry(mut self, expiry: ExpiryBudget) -> Self {
        self.expiry = Some(expiry);
        self
    }

    /// Returns a cloneable, redirect-aware cancellation handle bound to this
    /// supervised invocation.
    #[must_use]
    pub fn cancel_handle(&self) -> SupervisedCancelHandle {
        SupervisedCancelHandle {
            state: Arc::clone(&self.cancel_state),
        }
    }

    /// Awaits the engine's terminal response or error for this invocation,
    /// following a single-hop `run_moved` redirect when configured, not
    /// cancelled, and still within the admission-fixed expiry budget.
    ///
    /// # Errors
    ///
    /// Returns the engine's [`ErrorObject`], `deadline_exceeded`,
    /// `call_cancelled`, `engine_panicked`, or `connection_lost`.
    ///
    /// # Cancel safety
    ///
    /// Dropping this future withdraws/cancels the active call (or aborts an
    /// in-flight redirect handshake) and closes any temporary redirected link.
    pub async fn wait(self) -> Result<Value, ErrorObject> {
        let mut guard = SupervisedDropGuard::new(Arc::clone(&self.cancel_state));
        let first_reply = self.reply_rx.await;
        let failure = match first_reply {
            Ok(Ok(outcome)) => {
                let _ = guard.disarm_and_take_temp_link();
                return outcome.into_value();
            }
            Ok(Err(failure)) => failure,
            Err(_) => {
                let _ = guard.disarm_and_take_temp_link();
                return Err(connection_closed_error(
                    "The engine connection closed before answering.",
                ));
            }
        };

        let Some(redirect_payload) = self.redirect else {
            let _ = guard.disarm_and_take_temp_link();
            return Err(failure.error);
        };
        if run_moved_advertise_url(&failure.error).is_none() {
            let _ = guard.disarm_and_take_temp_link();
            return Err(failure.error);
        }

        wait_redirected(
            &self.cancel_state,
            &mut guard,
            *redirect_payload,
            self.expiry.as_ref(),
            failure.error,
            failure.first_dispatched_timeout_ms,
        )
        .await
    }
}

async fn wait_redirected(
    cancel_state: &Arc<Mutex<SupervisedCancelState>>,
    guard: &mut SupervisedDropGuard,
    mut redirect_payload: SupervisedRedirectPayload,
    expiry: Option<&ExpiryBudget>,
    original: ErrorObject,
    first_dispatched_timeout_ms: Option<u64>,
) -> Result<Value, ErrorObject> {
    let HandshakeBudget::Open(call_timeout) = resolve_supervised_handshake_timeout(
        &redirect_payload,
        expiry,
        first_dispatched_timeout_ms,
    ) else {
        let _ = guard.disarm_and_take_temp_link();
        return Err(original);
    };
    if let Some(reduced_ms) = first_dispatched_timeout_ms {
        patch_map_timeout(&mut redirect_payload.arguments, reduced_ms);
    }
    // Preserve the exact first-dispatched wire timeout already stamped in
    // `redirect_payload.arguments` instead of re-subtracting task-wakeup
    // jitter on the single-call temporary link (ADR 0038 / #5219).
    redirect_payload.meta.timeout_setting = None;

    let handshake_cancel = CancellationToken::new();
    {
        let mut state = cancel_state.lock();
        if state.cancel_requested {
            state.target = SupervisedCancelTarget::Done;
            drop(state);
            let _ = guard.disarm_and_take_temp_link();
            return Err(original);
        }
        state.target = SupervisedCancelTarget::Handshaking {
            cancel: handshake_cancel.clone(),
        };
    }

    let (greeted, temp_tasks) = match open_redirect_link(
        &redirect_payload.context,
        original.clone(),
        call_timeout,
        &handshake_cancel,
        "The continued call was cancelled during redirect handshake.",
    )
    .await
    {
        Ok(pair) => pair,
        Err(err) => {
            let _ = guard.disarm_and_take_temp_link();
            return Err(err);
        }
    };

    let temp_link = EngineLink::from_greeted(
        greeted,
        redirect_payload.context.temp_config.clone(),
        redirect_payload.context.bounds,
        redirect_payload.shared_across_callers,
        temp_tasks,
    );
    guard.attach_temp_link(temp_link.clone());

    if expiry.is_some_and(|budget| budget.remaining().is_none()) {
        close_disarmed(guard).await;
        return Err(original);
    }
    if cancel_state.lock().cancel_requested {
        close_disarmed(guard).await;
        return Err(cancelled_call_error(
            CancelledBy::Client,
            "The continued call was cancelled during redirect handshake.",
        ));
    }

    run_on_redirected_link(cancel_state, guard, &temp_link, redirect_payload).await
}

enum HandshakeBudget {
    Expired,
    Open(Option<Duration>),
}

/// Resolves whether the continuation is still within its admission-fixed
/// expiry budget and returns the `call_timeout` for
/// `RedirectOrchestrator::open_for_run_moved`, clamping any reduced
/// first-dispatched wire timeout against the continuation's remaining expiry.
fn resolve_supervised_handshake_timeout(
    payload: &SupervisedRedirectPayload,
    expiry: Option<&ExpiryBudget>,
    first_dispatched_timeout_ms: Option<u64>,
) -> HandshakeBudget {
    let initial_deadline = payload
        .meta
        .timeout_setting
        .and_then(|key| Deadline::from_wire_params(key, payload.arguments.get("timeout")));
    let (_, explicit_call_timeout) =
        redirect_engine_deadline(initial_deadline, first_dispatched_timeout_ms);
    match expiry {
        Some(budget) => match budget.remaining() {
            Some(remaining) => {
                let bounded = explicit_call_timeout.map_or(remaining, |ct| remaining.min(ct));
                HandshakeBudget::Open(Some(bounded))
            }
            None => HandshakeBudget::Expired,
        },
        None => HandshakeBudget::Open(explicit_call_timeout),
    }
}

async fn close_disarmed(guard: &mut SupervisedDropGuard) {
    if let Some(link) = guard.disarm_and_take_temp_link() {
        link.close().await;
    }
}

async fn run_on_redirected_link(
    cancel_state: &Arc<Mutex<SupervisedCancelState>>,
    guard: &mut SupervisedDropGuard,
    temp_link: &EngineLink,
    redirect_payload: SupervisedRedirectPayload,
) -> Result<Value, ErrorObject> {
    let (temp_req_id, temp_reply_rx) = match temp_link.admission.submit(
        &redirect_payload.method,
        &redirect_payload.arguments,
        &redirect_payload.trace,
        redirect_payload.meta,
        redirect_payload.progress,
        None,
    ) {
        Ok(pair) => pair,
        Err(err) => {
            close_disarmed(guard).await;
            return Err(err.into_error());
        }
    };

    let cancel_immediately = {
        let mut state = cancel_state.lock();
        state.target = SupervisedCancelTarget::Redirected {
            req_id: temp_req_id,
            admission: Arc::clone(&temp_link.admission),
        };
        state.cancel_requested
    };
    if cancel_immediately {
        temp_link
            .admission
            .cancel(temp_req_id, CancelReply::AwaitTerminal);
    }

    let second_reply = temp_reply_rx.await;
    close_disarmed(guard).await;
    match second_reply {
        Ok(Ok(outcome)) => outcome.into_value(),
        Ok(Err(second_failure)) => Err(second_failure.error),
        Err(_) => Err(connection_closed_error(
            "The redirected engine connection closed before answering.",
        )),
    }
}

pub(super) async fn open_redirect_link(
    context: &RedirectContext,
    original: ErrorObject,
    call_timeout: Option<Duration>,
    handshake_cancel: &CancellationToken,
    cancel_message: &str,
) -> Result<(GreetedRedirect, TaskTracker), ErrorObject> {
    let hello_params = build_hello_params(&context.temp_config);
    let tracker_guard = TrackerCloseGuard::new(TaskTracker::new());
    let runtime = tokio::runtime::Handle::current();
    tokio::select! {
        biased;
        () = handshake_cancel.cancelled() => {
            drop(tracker_guard);
            Err(cancelled_call_error(
                CancelledBy::Client,
                cancel_message,
            ))
        }
        res = context.orchestrator.open_for_run_moved(
            original,
            &hello_params,
            call_timeout,
            &runtime,
            tracker_guard.tracker(),
            None,
        ) => match res {
            Ok(greeted) => Ok((greeted, tracker_guard.take())),
            Err(err) => {
                tracker_guard.close_and_wait().await;
                Err(err)
            }
        }
    }
}
