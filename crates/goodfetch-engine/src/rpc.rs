//! The protocol server (ADRs 0024 and 0038) over each Connection
//! `transport` gives it: newline-delimited JSON-RPC 2.0, or on an Exposed
//! Daemon's address the same messages over WebSocket (ADR 0049), opened by
//! `hello`, with `$/cancel`, dispatch to the composition's handlers, and the one
//! place where a [`CallError`](crate::CallError) becomes the wire's
//! `{code, message, data: {code, retryable, …}}`. Dispatch emits one
//! `tracing` record per request, at `trace` under the target
//! [`DISPATCH_TARGET`], with its method and its reply's Error code, and one
//! per event sent, with its name, which ADR 0072's exercise audit reads,
//! and one per `$/cancel` that stops a call in flight.
//! The streaming calls, `events.subscribe` and `page.body`, send their
//! events and chunks as the credits the Client grants with `$/credit` allow.
//! Each Connection receives the engine's log events as `$/log` at the level
//! its `hello` names, which `connection.set_log_level` changes.
//! Dispatch takes each request's Trace context out of its params' `_meta`,
//! refusing one with another key with `invalid_params`, and runs its
//! handler in the request's `SERVER` span, which it alone opens; a handler
//! request the engine sends has its `CLIENT` span, whose Trace context its
//! `_meta` carries ([`crate::trace`], ADR 0132).

mod connection;
mod handshake;
mod http;
mod raw_call;
mod stream;
mod websocket;

pub use self::stream::send_events;
pub(crate) use self::stream::{SseStream, open_forwarded_sse_stream, open_sse_stream};

use std::num::NonZeroU64;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{
    CALL_CANCELLED, CallCancelledDetails, CancelledBy, Form, NOT_IN_PRODUCT,
};

use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::log::{CONNECTION_SET_LOG_LEVEL, LogLevelSet, SetLogLevelParams};

use crate::call_error::CallError;
use crate::composition::{CallContext, Handler};
use crate::product::{Identity, Requested};
use crate::wire;

pub(crate) use crate::wire::{Line, notification_line, success_line};

pub(crate) use connection::{Access, Dispatch, local_dispatcher, serve, terminate_tls};
pub use handshake::version_refusal;
pub(crate) use http::{
    HttpAnswer, HttpContext, HttpRecordsRequest, HttpRequest, HttpStatus, check_http_hello,
    http_error_bytes, serve_http_records, serve_http_request,
};

/// How many calls the engine keeps in flight on one Connection, as
/// `hello`'s result advertises it (issue 2529): one more is refused with
/// `too_many_calls`.
pub fn max_calls_in_flight() -> Option<NonZeroU64> {
    u64::try_from(connection::MAX_IN_FLIGHT)
        .ok()
        .and_then(NonZeroU64::new)
}

/// The protocol server's own operations: the streaming calls and
/// `connection.set_log_level`.
pub(crate) fn handlers() -> [Handler; 3] {
    let [subscribe, body] = stream::handlers();
    [
        subscribe,
        body,
        Handler::new(&CONNECTION_SET_LOG_LEVEL, set_log_level),
    ]
}

async fn set_log_level(
    params: SetLogLevelParams,
    context: CallContext,
) -> Result<LogLevelSet, CallError> {
    context.log().set(params.log_level);
    Ok(LogLevelSet {})
}

/// The `tracing` target of dispatch's records.
pub const DISPATCH_TARGET: &str = "goodfetch::rpc::dispatch";

/// Records one request: its method and its reply's Error code, if any.
fn record(method: &str, error_code: Option<&str>) {
    match error_code {
        None => tracing::trace!(target: DISPATCH_TARGET, method, "request answered"),
        Some(error_code) => {
            tracing::trace!(target: DISPATCH_TARGET, method, error_code, "request failed");
        }
    }
}

/// Records a `$/cancel` that stopped a call in flight.
fn record_cancel(notification: &str) {
    tracing::trace!(target: DISPATCH_TARGET, notification, "cancel received");
}

/// Records one event sent to a Client: its name.
fn record_event(event: &str) {
    tracing::trace!(target: DISPATCH_TARGET, event, "event sent");
}

/// `not_in_product` for `requested`, which `needs` carries.
fn not_in_product(
    identity: &Identity,
    requested: Requested<'_>,
    needs: Product,
    behind_gateway: bool,
) -> CallError {
    let (message, details) = identity.not_in_product(requested, needs, behind_gateway);
    CallError::new(&NOT_IN_PRODUCT, message, &details)
}

/// The error of a call its Client cancelled.
fn cancelled_by_client() -> CallError {
    CallError::new(
        &CALL_CANCELLED,
        "The call was cancelled by its Client.",
        &CallCancelledDetails {
            by: CancelledBy::Client,
            closed: None,
            person: None,
        },
    )
}

/// Applies the Connection-closing error when a cooperatively cancelled call
/// settled with `call_cancelled` while its Connection was closing.
fn resolve_settled_cancel(
    answered: Result<crate::composition::Answered, CallError>,
    token: &tokio_util::sync::CancellationToken,
    closing: Option<&crate::composition::Closing>,
) -> Result<crate::composition::Answered, CallError> {
    if token.is_cancelled()
        && matches!(&answered, Err(error) if error.code() == CALL_CANCELLED.name)
        && let Some(close_error) = closing.and_then(crate::composition::Closing::error)
    {
        return Err(close_error);
    }
    answered
}

/// The line of a failure, the one conversion of an error for the wire, its
/// names spelled in `form`, the Connection's (ADR 0099).
fn failure_line(id: Option<RequestId>, error: &CallError, form: Form) -> Vec<u8> {
    wire::failure_line(id, error.to_error_object_in(form))
}
