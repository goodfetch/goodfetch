//! Why a Connection or one of its calls failed (ADR 0079): one opaque
//! [`Error`] whose code is the open [`ErrorCode`] (ADR 0099), with an
//! accessor per field the other SDKs' errors carry and its code's details
//! read by type. And [`BoxError`], the one error a program's own code
//! returns, read as ADR 0109 says.

use std::fmt;
use std::io;
use std::path::Path;

use goodfetch_protocol::catalog::{ErrorCodeDefinition, ErrorGroup};
use goodfetch_protocol::checkpoint::{
    FILE_WRITE_FAILED, FileWriteFailedDetails, PATH_NOT_WRITABLE, PathNotWritableDetails,
};
use goodfetch_protocol::connection::{
    CALL_CANCELLED, CLOSED, CONNECTION_FORKED, CONNECTION_LOST, CONNECTION_OVERLOADED,
    CallCancelledDetails, CancelledBy, ClosedValue, DEADLINE_EXCEEDED, DeadlineExceededDetails,
    ENGINE_EXITED, EngineExitedDetails, Form, INTERNAL, WaitedFor,
};
use goodfetch_protocol::daemon::DAEMON_UNREACHABLE;
use goodfetch_protocol::effect::{EFFECT_OUTPUT_INVALID, EFFECT_UNCERTAIN};
use goodfetch_protocol::entries;
use goodfetch_protocol::error_code::{ErrorCode, ErrorDetails};
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject, META, ProtocolFailure};
use goodfetch_protocol::naming;
use goodfetch_protocol::page::RESPONSE_NOT_JSON;
use goodfetch_protocol::page::ai_work::{NOT_VERIFIED, NotVerifiedDetails};
use goodfetch_protocol::page::events::BODY_UNAVAILABLE;
use goodfetch_protocol::run::UncertainEffect;
use goodfetch_protocol::settings::{
    SETTING_INVALID, SETTING_UNKNOWN, SettingInvalidDetails, SettingLimit, SettingUnknownDetails,
};
use goodfetch_rpc_client::error::{BoundsError, OverloadedError, RedirectError, WireError};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The error a program's own code returns, from a handler, a Hook, a login
/// step or any other function the SDK calls (ADR 0109): std's
/// `Box<dyn Error + Send + Sync>`, which `?` converts any such error into,
/// a `&str`, a `String` and the SDK's own [`Error`] included.
pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// The type name the details of a program's own error carry from Rust
/// (ADR 0109): the box erases the concrete type.
const BOX_ERROR: &str = "BoxError";

/// Why a Connection or one of its calls failed: an Error code, its group,
/// whether a retry may succeed, the message, the fields every error
/// carries and the code's details (ADR 0079). Match on [`Error::code`]
/// against [`ErrorCode`]'s constants; its `Display` is its message.
///
/// Backpressure and queue-deadline failures carry structured details:
/// - `deadline_exceeded` (with `DeadlineExceededDetails`): `waited_for`
///   names `calls_in_flight` when a call timed out queued behind
///   `max_calls_in_flight`, or `hello` when it timed out during initial
///   connect or while reconnecting to an Exposed Daemon; [`Error::limit`]
///   reports the explicit argument or resolved `hello.timeouts` setting.
/// - `connection_overloaded` (with `ConnectionOverloadedDetails`): raised
///   by the Client unsent when `connection.max_pending_calls` or
///   `connection.max_queued_write_bytes` is reached.
/// - `too_many_calls` (with `TooManyCallsDetails`): answered by the engine
///   when its own in-flight cap (`max`) is exceeded on a Connection.
/// - `listener_events_lost` (with `ListenerEventsLostDetails`): raised when
///   an unread event stream overflows `max_listener_queue`.
pub struct Error(Box<Inner>);

struct Inner {
    code: ErrorCode,
    group: ErrorGroup,
    retryable: bool,
    message: String,
    /// The fields every error carries and the code's details, in wire
    /// names, as the engine's `data` holds them beside the code.
    data: Map<String, Value>,
    /// Whether the engine answered the call with it.
    answered: bool,
    /// Whether this error originated from client-side pre-send validation (ADR 0095).
    local_validation: bool,
    source: Option<BoxError>,
}

impl Error {
    /// The Error code, as the engine sent it; one this SDK does not know
    /// stays a value.
    #[must_use]
    pub fn code(&self) -> ErrorCode {
        self.0.code
    }

    /// The code's group, named for its remedy.
    #[must_use]
    pub fn group(&self) -> ErrorGroup {
        self.0.group
    }

    /// Whether the same call may succeed when made again.
    #[must_use]
    pub fn retryable(&self) -> bool {
        self.0.retryable
    }

    /// What went wrong, for people, as every SDK shows it; never match on
    /// it.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.0.message
    }

    /// The code's details as `D`, its details type, or none when `D` holds
    /// another code's details or the engine's do not fit it.
    #[must_use]
    pub fn details<D: ErrorDetails>(&self) -> Option<D> {
        if !D::CODES.contains(&self.0.code) {
            return None;
        }
        serde_json::from_value(Value::Object(self.0.data.clone())).ok()
    }

    /// What to do about it, when the engine or the SDK knows.
    #[must_use]
    pub fn fix(&self) -> Option<&str> {
        self.text("fix")
    }

    /// A string detail field by its wire key, when present.
    #[must_use]
    pub(crate) fn detail_text(&self, key: &str) -> Option<&str> {
        self.text(key)
    }

    /// The error's raw wire-named details map.
    #[must_use]
    pub(crate) fn raw_details(&self) -> &Map<String, Value> {
        &self.0.data
    }

    /// Clones this error's identity, message and wire details without its
    /// in-process `source`, for propagating a cancellation error out of a
    /// custom error wrapper in `run.effect` (ADR 0106).
    #[must_use]
    pub(crate) fn clone_without_source(&self) -> Self {
        Self(Box::new(Inner {
            code: self.0.code,
            group: self.0.group,
            retryable: self.0.retryable,
            message: self.0.message.clone(),
            data: self.0.data.clone(),
            answered: self.0.answered,
            local_validation: self.0.local_validation,
            source: None,
        }))
    }

    /// The same failure whose `fix` is `fix`, as an SDK that knows more
    /// of the remedy than the engine words it, such as the refusal of a
    /// Daemon that cannot hand over (ADR 0098).
    #[must_use]
    pub fn with_fix(mut self, fix: impl Into<String>) -> Self {
        self.0
            .data
            .insert("fix".to_owned(), Value::String(fix.into()));
        self
    }

    /// The operation the call made, by its canonical catalog name, such as
    /// `locator.click`.
    #[must_use]
    pub fn operation(&self) -> Option<&str> {
        self.text("operation")
    }

    /// The call's ID, which finds it in the Run trace.
    #[must_use]
    pub fn call_id(&self) -> Option<&str> {
        self.text("call_id")
    }

    /// The Run the call belonged to, inside a Run.
    #[must_use]
    pub fn run_id(&self) -> Option<&str> {
        self.text("run_id")
    }

    /// What the call acted on, as the engine rendered it in Rust.
    #[must_use]
    pub fn target(&self) -> Option<&str> {
        self.text("target")
    }

    /// The page's URL, where one applies.
    #[must_use]
    pub fn url(&self) -> Option<&str> {
        self.text("url")
    }

    /// What was there instead of what the call needed.
    #[must_use]
    pub fn observed(&self) -> Option<&str> {
        self.text("observed")
    }

    /// The setting that decided the outcome, with its value, the layer
    /// that set it and where the value came from (ADRs 0079, 0083). For a
    /// queued call that fails with `deadline_exceeded`, this preserves the
    /// caller's explicit argument (`layer: Run`, `origin: Argument`) or the
    /// resolved `hello.timeouts` entry's layer and origin.
    #[must_use]
    pub fn limit(&self) -> Option<SettingLimit> {
        self.0
            .data
            .get("limit")
            .and_then(|limit| SettingLimit::deserialize(limit).ok())
    }

    /// The engine's steps for the call, as Playwright's call log; empty
    /// when it sent none. Never a Secret's value (ADR 0015).
    #[must_use]
    pub fn call_log(&self) -> Vec<&str> {
        self.0
            .data
            .get("call_log")
            .and_then(Value::as_array)
            .map(|lines| lines.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    }

    /// The program's own error `error` as the SDK reads it (ADR 0109): a
    /// box that holds the SDK's own [`Error`] keeps it, code and retryable
    /// flag included; anything else, an error that wraps a Goodfetch error
    /// in its `source()` chain included, is the program's own, failing with
    /// `own`, the code the place that called the program gives it, such as
    /// a handler's `handler_failed`. A place that wraps every failure of
    /// the program, a Hook or a `for_each` function, does not call it.
    /// Its details name the type
    /// `BoxError`, its message is the error's `Display` followed by each
    /// `source()`, joined by `": "`, and its stack is empty; the box is its
    /// `source()`.
    #[must_use]
    pub fn of_program(error: BoxError, own: ErrorCode) -> Self {
        match error.downcast::<Self>() {
            Ok(error) => *error,
            Err(error) => {
                let mut chain = error.to_string();
                let mut cause = error.source();
                while let Some(next) = cause {
                    chain.push_str(": ");
                    chain.push_str(&next.to_string());
                    cause = next.source();
                }
                let (group, retryable) = catalogued(own).unwrap_or((ErrorGroup::Program, false));
                let mut data = Map::new();
                data.insert("exception_type".to_owned(), BOX_ERROR.into());
                data.insert("exception_message".to_owned(), chain.clone().into());
                data.insert("exception_stack".to_owned(), String::new().into());
                Self(Box::new(Inner {
                    code: own,
                    group,
                    retryable,
                    message: format!("the program's code failed with {BOX_ERROR}: {chain}"),
                    data,
                    answered: false,
                    local_validation: false,
                    source: Some(error),
                }))
            }
        }
    }

    /// The linked engine, which runs in the program's own process, could
    /// not start or failed (ADR 0087): `engine_exited`, with `source` as
    /// its cause and details that hold no exit code, signal or stderr. A
    /// Product crate's linked engine fails with it.
    #[must_use]
    pub fn engine_failed(source: impl Into<BoxError>) -> Self {
        let source = source.into();
        Self::of(
            &ENGINE_EXITED,
            format!("the linked engine failed: {source}"),
        )
        .with_details(&EngineExitedDetails::without_evidence())
        .caused_by(source)
    }

    /// The engine ended before the Client closed its Connection, leaving
    /// the call unanswered: `engine_exited`, with `details` telling how it
    /// ended, which its message names too but for its stderr (ADRs 0078
    /// and 0079).
    pub(crate) fn engine_exited(details: &EngineExitedDetails) -> Self {
        let how = match (&details.signal, details.exit_code) {
            (Some(signal), _) => format!(", with {signal}"),
            (None, Some(code)) => format!(", with exit code {code}"),
            (None, None) => String::new(),
        };
        Self::of(
            &ENGINE_EXITED,
            format!("the engine ended before its Connection was closed{how}"),
        )
        .with_details(details)
    }

    /// No Daemon could be reached where a Product crate's connection looked
    /// for one: `daemon_unreachable`, with `fix` saying what to do.
    #[must_use]
    pub fn daemon_unreachable(message: String, fix: String) -> Self {
        let mut error = Self::of(&DAEMON_UNREACHABLE, message);
        error.0.data.insert("fix".to_owned(), fix.into());
        error
    }

    /// A value a Product crate's connection reads before it reaches an
    /// engine, such as a remote Daemon's URL, is refused:
    /// `setting_invalid`, with `details`.
    #[must_use]
    pub fn setting_invalid(message: String, details: &SettingInvalidDetails) -> Self {
        Self::of(&SETTING_INVALID, message)
            .with_details(details)
            .mark_local_validation()
    }

    /// A protocol-coded pre-send validation error carrying the given
    /// `details` map and `message` (ADR 0095).
    pub(crate) fn of_protocol_details(
        defined: &ErrorCodeDefinition,
        message: String,
        details: Map<String, Value>,
    ) -> Self {
        let mut error = Self::of(defined, message);
        error.0.data.extend(details);
        error.mark_local_validation()
    }

    /// A redacted runtime protocol-coded error carrying only the given
    /// `details` map and `message`, used where caller errors must be
    /// redacted before crossing the wire (ADR 0067).
    pub(crate) fn redacted_protocol_details(
        defined: &ErrorCodeDefinition,
        message: String,
        details: Map<String, Value>,
    ) -> Self {
        let mut error = Self::of(defined, message);
        error.0.data.extend(details);
        error
    }

    /// A name a Product crate's connection reads before it reaches an
    /// engine, such as a `GOODFETCH_` variable off the closed list of
    /// deployment variables, is unknown: `setting_unknown`, with `details`
    /// and `fix` saying what to do.
    #[must_use]
    pub fn setting_unknown(message: String, details: &SettingUnknownDetails, fix: String) -> Self {
        let mut error = Self::of(&SETTING_UNKNOWN, message).with_details(details);
        error.0.data.insert("fix".to_owned(), fix.into());
        error.mark_local_validation()
    }

    /// A failure a Product crate's SDK raises itself, of the code
    /// `defined`, such as Foxhound's `label_duplicate` at a crawl's
    /// declaration: in ADR 0079's layout, what failed, then `fix`, which
    /// its field holds too, its data holding `details`' fields.
    #[must_use]
    pub fn of_sdk(
        defined: &ErrorCodeDefinition,
        what_failed: &str,
        fix: &str,
        details: &impl Serialize,
    ) -> Self {
        Self::of_runtime(defined, what_failed, fix).with_details(details)
    }

    /// A call refused before it is sent, as the engine would refuse its
    /// params: `invalid_params`, group `program`, not retryable, with `fix`
    /// and the operation. A Product crate's SDK refuses its own calls'
    /// params with it too, such as a crawl's start with no seed.
    #[must_use]
    pub fn refused(operation: &str, reason: &str, fix: &str) -> Self {
        let failure = ProtocolFailure::InvalidParams;
        let mut data = Map::new();
        data.insert("fix".to_owned(), fix.into());
        data.insert("operation".to_owned(), operation.into());
        Self(Box::new(Inner {
            code: ErrorCode::new(failure.name())
                .expect("invariant: a protocol failure's name fits an ErrorCode"),
            group: failure.group(),
            retryable: false,
            message: format!("{operation}: {reason}"),
            data,
            answered: false,
            local_validation: true,
            source: None,
        }))
    }

    /// A call whose params hold a `_meta` of the program's own, refused
    /// before it is sent: the SDK writes a request's envelope, and the raw
    /// mark in it (ADR 0099), which no program's params forge or remove.
    pub(crate) fn own_meta(operation: &str) -> Self {
        Self::refused(
            operation,
            &format!("`{META}` is the call's envelope, which the SDK writes"),
            &format!("Leave `{META}` out of its params."),
        )
    }

    /// The error the engine answered a call with.
    pub(crate) fn answered(object: ErrorObject) -> Self {
        let group = object.group();
        let ErrorObject { message, data, .. } = object;
        let ErrorData {
            code,
            retryable,
            details,
        } = data;
        Self(Box::new(Inner {
            code: ErrorCode::new(&code).unwrap_or(ErrorCode::INTERNAL),
            group,
            retryable,
            message,
            data: details,
            answered: true,
            local_validation: false,
            source: None,
        }))
    }

    /// Whether the engine answered the call with it, rather than the
    /// Connection failing it, as on a timeout.
    pub(crate) fn is_answer(&self) -> bool {
        self.0.answered
    }

    /// Whether this error originated from client-side pre-send validation
    /// (ADR 0095).
    pub(crate) fn is_local_validation(&self) -> bool {
        self.0.local_validation
    }

    /// Marks this error as originating from client-side pre-send validation
    /// (ADR 0095). Internal helper shared with Product crates; outside
    /// ADR 0079's public error surface.
    #[doc(hidden)]
    #[must_use]
    pub fn mark_local_validation(mut self) -> Self {
        self.0.local_validation = true;
        self
    }

    /// The JSON-RPC error object it answers an engine's request with.
    pub(crate) fn to_object(&self) -> ErrorObject {
        ErrorObject {
            code: self.0.group.json_rpc_class(),
            message: self.0.message.clone(),
            data: ErrorData {
                code: self.0.code.as_str().to_owned(),
                retryable: self.0.retryable,
                details: self.0.data.clone(),
            },
        }
    }

    /// The JSON-RPC wire error object representing this error.
    #[doc(hidden)]
    #[must_use]
    pub fn to_error_object(&self) -> ErrorObject {
        self.to_object()
    }

    /// A program asked AI work for an output its checks did not prove:
    /// `not_verified`, with `details` (ADR 0079).
    pub(crate) fn not_verified(details: &NotVerifiedDetails) -> Self {
        Self::of_runtime(
            &NOT_VERIFIED,
            &format!(
                "the AI work's Verdict is `{}`, so its output is not verified",
                details.verdict.as_str()
            ),
            "Read the result's `ended` and `verdict` to use an output its checks did not prove, or fix what the details' `reasons` name; the model's claim is never proof.",
        )
        .with_details(details)
    }

    /// The Connection, or the value the call was made on, is closed, so
    /// the call was never answered: `closed`. A Product crate's linked
    /// Connection fails with it too.
    #[must_use]
    pub fn closed() -> Self {
        Self::of_runtime(
            &CLOSED,
            "the Connection, or the value the call was made on, is closed",
            "Connect again, or open the value again: a closed one never reopens.",
        )
    }

    /// The program closed the Connection while the call was in flight, so
    /// the close cancelled it: `call_cancelled`, stopped by the program,
    /// its Connection closed under it (ADRs 0078 and 0113), saying what
    /// failed with no fix (ADR 0079's note of 2026-11-19). A call made once
    /// the Connection is closed fails with [`Error::closed`] instead.
    pub(crate) fn cancelled_by_close() -> Self {
        Self::of(
            &CALL_CANCELLED,
            "the call's Connection was closed".to_owned(),
        )
        .with_details(&CallCancelledDetails {
            by: CancelledBy::Program,
            closed: Some(ClosedValue::Connection),
            person: None,
        })
    }

    /// Whether a close failed the call: `closed`, or the runtime's own
    /// `call_cancelled`, which only [`Error::cancelled_by_close`] raises.
    pub(crate) fn is_ended_by_close(&self) -> bool {
        self.code() == ErrorCode::CLOSED
            || (!self.is_answer() && self.code() == ErrorCode::CALL_CANCELLED)
    }

    /// The call was made in another process than the one that opened its
    /// Connection, such as the child of a `fork`, where the Connection's
    /// tasks never run: `connection_forked` (ADR 0078).
    pub(crate) fn connection_forked() -> Self {
        Self::of_runtime(
            &CONNECTION_FORKED,
            "this Connection was opened by another process, such as the parent of a fork",
            "Connect in the child process: a Connection and every Run, Session or page under it belong to the process that opened them.",
        )
    }

    /// The engine ended the Connection, as a Daemon that dropped it, before
    /// it answered the call: `closed`, since the Connection is.
    pub(crate) fn dropped() -> Self {
        Self::of_runtime(
            &CLOSED,
            "the engine ended the Connection before it answered",
            "Connect again: a closed Connection never reopens.",
        )
    }

    /// The error, which the runtime raised, as the call `operation`, a
    /// catalog name, fails with it (ADRs 0079 and 0099): its message
    /// headed by the operation in Rust's spelling, and `operation` set to
    /// the catalog's name. An error the engine answered with, or one that
    /// already names its operation, stays as it is.
    #[must_use]
    pub(crate) fn in_call(mut self, operation: &str) -> Self {
        if self.0.answered || self.0.data.contains_key("operation") {
            return self;
        }
        self.0.message = format!(
            "{}: {}",
            naming::operation(Form::Rust, operation),
            self.0.message
        );
        self.0
            .data
            .insert("operation".to_owned(), operation.to_owned().into());
        self
    }

    /// The call's timeout ran out before its reply came:
    /// `deadline_exceeded`. A Product crate's linked Connection fails a
    /// close that runs out with it too.
    #[must_use]
    pub fn timed_out() -> Self {
        Self::of(&DEADLINE_EXCEEDED, "the call timed out".to_owned())
    }

    /// The program cancelled an in-flight multi-Run call before its reply
    /// arrived: `call_cancelled` (`by: program`).
    pub(crate) fn cancelled_by_program() -> Self {
        Self::of_runtime(
            &CALL_CANCELLED,
            "the call was cancelled by the program before its reply arrived",
            "Reconcile the Run's state through an authorized read before acting again.",
        )
        .with_details(&CallCancelledDetails {
            by: CancelledBy::Program,
            closed: None,
            person: None,
        })
    }

    /// The call's deadline `limit` ran out after `elapsed_ms` while it waited
    /// in the Client's queue for a place among the engine's calls in flight, so
    /// it was never sent: `deadline_exceeded`, its `waited_for`
    /// `calls_in_flight` (ADR 0038's note of 2026-11-21).
    pub(crate) fn queue_timed_out(limit: SettingLimit, elapsed_ms: u64) -> Self {
        Self::waited_unsent(
            limit,
            elapsed_ms,
            "for a place among the engine's calls in flight",
            "Make fewer calls at once on this Connection, or give the call a longer `timeout`.",
            WaitedFor::CALLS_IN_FLIGHT,
        )
    }

    /// The call's deadline `limit` ran out after `elapsed_ms` while the Client
    /// reached the engine again after the link dropped, so it was not sent on
    /// the new link: `deadline_exceeded`, its `waited_for` `hello` (spec 606).
    pub(crate) fn relink_timed_out(limit: SettingLimit, elapsed_ms: u64) -> Self {
        Self::waited_unsent(
            limit,
            elapsed_ms,
            "while the Client reached the engine again after the link dropped",
            "Give the call a longer `timeout`, or make it again once the engine is reached.",
            WaitedFor::HELLO,
        )
    }

    /// A call whose deadline `limit` ran out after `elapsed_ms` while it waited
    /// `while_`, unsent, for `waited_for`.
    fn waited_unsent(
        limit: SettingLimit,
        elapsed_ms: u64,
        while_: &str,
        fix: &str,
        waited_for: WaitedFor,
    ) -> Self {
        let value = limit.value.as_u64().unwrap_or(elapsed_ms);
        let key = &limit.key;
        Self::of_runtime(
            &DEADLINE_EXCEEDED,
            &format!("the call waited {value} ms, its `{key}`, {while_}, so it was not sent"),
            fix,
        )
        .with_details(&DeadlineExceededDetails {
            limit,
            elapsed: elapsed_ms,
            waited_for,
            ended_by: None,
            observed: None,
        })
    }

    /// A call the Client refused before sending it, of the code `defined`,
    /// saying what failed and its `fix`, with `details`, such as a call
    /// past a Connection's own bound (issue 3189).
    pub(crate) fn refused_by_client(
        defined: &ErrorCodeDefinition,
        what_failed: &str,
        fix: &str,
        details: &impl Serialize,
    ) -> Self {
        Self::of_runtime(defined, what_failed, fix).with_details(details)
    }

    /// Converts an internal `goodfetch-rpc-client` bounds validation error into
    /// an opaque `setting_invalid` SDK [`Error`] (`answered: false`).
    pub(crate) fn from_bounds_error(error: &BoundsError) -> Self {
        Self::setting_invalid(error.to_string(), &error.details())
    }

    /// Converts an internal `goodfetch-rpc-client` local admission refusal into
    /// an opaque `connection_overloaded` SDK [`Error`] (`answered: false`).
    pub(crate) fn from_overloaded(error: &OverloadedError) -> Self {
        Self::refused_by_client(
            &CONNECTION_OVERLOADED,
            &error.what_failed,
            &error.fix,
            &error.details(),
        )
    }

    /// Converts an internal `goodfetch-rpc-client` wire serialization error
    /// into an opaque `internal` SDK [`Error`] (`answered: false`).
    pub(crate) fn from_wire_error(error: WireError) -> Self {
        match error {
            WireError::Serialize(source) => Self::shape(source),
        }
    }

    /// Converts an internal `goodfetch-rpc-client` redirect failure into an
    /// opaque SDK [`Error`], preserving `original` (`run_moved`) unchanged when
    /// `advertise_url` was absent or rejected.
    pub(crate) fn from_redirect_error(error: RedirectError, original: Self) -> Self {
        match error {
            RedirectError::InvalidAdvertiseUrl => original,
            RedirectError::TimedOut => Self::timed_out(),
            RedirectError::Closed => Self::closed(),
            RedirectError::Unreachable {
                advertise_url,
                reason,
            } => Self::daemon_unreachable(
                format!("No Group member at {advertise_url} opened a WebSocket: {reason}"),
                "Check that the target Group member is running and reachable at its advertise_url."
                    .to_owned(),
            ),
            RedirectError::HelloRefused(refused) => Self::answered(*refused),
            RedirectError::InvalidHello(reason) => Self::shape(serde::de::Error::custom(reason)),
        }
    }

    /// The transport could not reach the engine: `connection_lost`, with
    /// the OS's error as its cause.
    pub(crate) fn unreachable(source: io::Error) -> Self {
        Self::of(
            &CONNECTION_LOST,
            format!("could not reach the engine: {source}"),
        )
        .caused_by(source)
    }

    /// The link to a remote Daemon dropped before the call was answered,
    /// and the catalog does not let the Client send it again, as an
    /// Effect: `connection_lost` (ADR 0079; spec 606).
    pub(crate) fn lost_call() -> Self {
        Self::of_runtime(
            &CONNECTION_LOST,
            "the Connection to the engine dropped before the call was answered, so whether it took effect is unknown, and it was not sent again",
            "Check the Run's Effect journal for whether it happened before making the call again: the Client reaches the engine again by itself.",
        )
    }

    /// The link to a remote Daemon dropped while the stream was open, and
    /// the Client cannot resume it: `connection_lost` (spec 606).
    pub(crate) fn lost_stream() -> Self {
        Self::of_runtime(
            &CONNECTION_LOST,
            "the Connection to the engine dropped while the stream was open, and it cannot be resumed, so it was not sent again",
            "Open the stream again: the Client reaches the engine again by itself.",
        )
    }

    /// The link to a remote Daemon dropped, and reaching it again failed
    /// within `timeout.connect`, for `source`, the last attempt's cause:
    /// `closed`, since the Connection is (spec 606).
    pub(crate) fn gave_up(source: io::Error) -> Self {
        Self::of_runtime(
            &CLOSED,
            "the Connection's link to the engine dropped, and reaching the engine again failed within timeout.connect",
            "Connect again: a closed Connection never reopens.",
        )
        .caused_by(source)
    }

    /// Another stream already serves the engine's requests of `method`, a
    /// bug in the program the catalog has no code of its own for:
    /// `internal`.
    pub(crate) fn already_served(method: &str) -> Self {
        Self::of(
            &INTERNAL,
            format!("the engine's requests of `{method}` are already served"),
        )
    }

    /// A Session's stream of `event` held as many unread events as its
    /// queue takes, then lost `lost` more of its own (ADR 0081):
    /// `listener_events_lost`, whose details name both.
    pub(crate) fn listener_events_lost(event: &str, lost: u64) -> Self {
        let mut error = Self::of_runtime(
            &goodfetch_protocol::events::LISTENER_EVENTS_LOST,
            &format!(
                "the stream of `{event}` held as many unread events as its queue takes, so it lost {lost} more and ended"
            ),
            "Read the stream sooner, or raise `max_listener_queue` where the connection opens, then ask for the events again.",
        );
        let details = goodfetch_protocol::events::ListenerEventsLostDetails {
            event: event.to_owned(),
            lost,
        };
        if let Ok(Value::Object(details)) = serde_json::to_value(details) {
            error.0.data.extend(details);
        }
        error
    }

    /// A call's params or result did not fit its type: `internal`, with
    /// serde's error as its cause.
    pub(crate) fn shape(source: serde_json::Error) -> Self {
        Self::of(
            &INTERNAL,
            format!("a message did not fit its type: {source}"),
        )
        .caused_by(source)
    }

    /// The file the engine keeps a response's body in could not be read
    /// whole, or no longer holds the body's bytes: `body_unavailable`, with
    /// the OS's error as its cause.
    pub(crate) fn body_unreadable(path: &Path, source: io::Error) -> Self {
        Self::of(
            &BODY_UNAVAILABLE,
            format!(
                "could not read the response's body from `{}`: {source}",
                path.display()
            ),
        )
        .caused_by(source)
    }

    /// A response's body could not be streamed or verified whole:
    /// `body_unavailable`, preserving `message` and an optional cause
    /// (ADR 0024).
    pub(crate) fn body_unavailable(message: String, source: Option<BoxError>) -> Self {
        let error = Self::of(&BODY_UNAVAILABLE, message);
        match source {
            Some(cause) => error.caused_by(cause),
            None => error,
        }
    }

    /// Normalizes a `page.body` failure (such as `body_not_found`) into
    /// `body_unavailable`, preserving its message, standard correlation fields
    /// (`operation`, `call_id`, `run_id`, `fix`), and attaching the original
    /// error as `source()` (ADR 0024).
    pub(crate) fn body_unavailable_from(source: Self) -> Self {
        let message = source.message().to_owned();
        let mut error = Self::body_unavailable(message, None);
        for key in ["operation", "call_id", "run_id", "fix"] {
            if let Some(value) = source.0.data.get(key) {
                error.0.data.insert(key.to_owned(), value.clone());
            }
        }
        error.caused_by(source)
    }

    /// A response's body is not JSON, or not the JSON the program reads it
    /// as: `response_not_json` (ADR 0085), with serde's error as its cause.
    pub(crate) fn response_not_json(url: String, source: serde_json::Error) -> Self {
        let message = format!("the body of {url} is not the JSON asked for: {source}");
        let mut error = Self::of(&RESPONSE_NOT_JSON, message).caused_by(source);
        error.0.data.insert("url".to_owned(), url.into());
        error
    }

    /// The program's path cannot be written for a reason the path causes:
    /// `path_not_writable` (ADR 0116), with the OS's error as its cause.
    pub(crate) fn path_not_writable(
        details: &PathNotWritableDetails,
        message: String,
        cause: Option<io::Error>,
    ) -> Self {
        Self::of(&PATH_NOT_WRITABLE, message).with_file_failure(details, None, cause)
    }

    /// The program's storage failed while a file was written to its path:
    /// `file_write_failed`, side `program` (ADR 0116), with the OS's error
    /// as its cause.
    pub(crate) fn file_write_failed(
        details: &FileWriteFailedDetails,
        message: String,
        fix: String,
        cause: Option<io::Error>,
    ) -> Self {
        Self::of(&FILE_WRITE_FAILED, message).with_file_failure(details, Some(fix), cause)
    }

    fn with_file_failure(
        mut self,
        details: &impl Serialize,
        fix: Option<String>,
        cause: Option<io::Error>,
    ) -> Self {
        self = self.with_details(details);
        if let Some(fix) = fix {
            self.0.data.insert("fix".to_owned(), fix.into());
        }
        if let Some(cause) = cause {
            self = self.caused_by(cause);
        }
        self
    }

    /// An Effect's body did not return a value the Effect journal keeps after
    /// something was sent, and is not repeatable (ADR 0106):
    /// `effect_uncertain`, with `effect` as its details and `cause` as its
    /// `source()`.
    pub(crate) fn effect_uncertain(effect: &UncertainEffect, cause: Option<BoxError>) -> Self {
        let message = format!(
            "The Effect {:?} may or may not have happened ({}): it is never run again until a person reconciles it.",
            effect.key.as_deref().unwrap_or_default(),
            effect.reason
        );
        let error = Self::of(&EFFECT_UNCERTAIN, message).with_details(effect);
        match cause {
            Some(source) => error.caused_by(source),
            None => error,
        }
    }

    /// An Effect's body returned a value that is not JSON or is larger than
    /// `effect.output.max_size` (ADR 0106): `effect_output_invalid`, naming
    /// `key` and `problem` in its details.
    pub(crate) fn effect_output_invalid(key: &str, problem: &str, size: Option<u64>) -> Self {
        let mut details = Map::new();
        details.insert("key".to_owned(), Value::String(key.to_owned()));
        details.insert("problem".to_owned(), Value::String(problem.to_owned()));
        if let Some(size) = size {
            details.insert("size".to_owned(), Value::from(size));
        }
        Self::of(
            &EFFECT_OUTPUT_INVALID,
            format!(
                "The body of the Effect {key:?} returned a value the Effect journal cannot keep: {problem}"
            ),
        )
        .with_details(&Value::Object(details))
    }

    /// A failure the runtime raises itself, of the code `defined`, in ADR
    /// 0079's layout: what failed, then `fix`, which its field holds too.
    /// [`Error::in_call`] heads it with the call's operation.
    fn of_runtime(defined: &ErrorCodeDefinition, what_failed: &str, fix: &str) -> Self {
        let mut error = Self::of(defined, format!("{what_failed}. {fix}"));
        error.0.data.insert("fix".to_owned(), fix.into());
        error
    }

    /// A failure of the SDK's own of the code `defined`.
    fn of(defined: &ErrorCodeDefinition, message: String) -> Self {
        Self(Box::new(Inner {
            code: ErrorCode::new(defined.name)
                .expect("invariant: codegen checks every catalog code fits an ErrorCode"),
            group: defined.group,
            retryable: defined.retryable,
            message,
            data: Map::new(),
            answered: false,
            local_validation: false,
            source: None,
        }))
    }

    /// The error, its data holding `details`' fields.
    fn with_details(mut self, details: &impl Serialize) -> Self {
        if let Ok(Value::Object(details)) = serde_json::to_value(details) {
            self.0.data.extend(details);
        }
        self
    }

    fn caused_by(mut self, source: impl Into<BoxError>) -> Self {
        self.0.source = Some(source.into());
        self
    }

    fn text(&self, key: &str) -> Option<&str> {
        self.0.data.get(key).and_then(Value::as_str)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0.message)
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Error")
            .field("code", &self.0.code)
            .field("group", &self.0.group)
            .field("retryable", &self.0.retryable)
            .field("message", &self.0.message)
            .field("data", &self.0.data)
            .field("source", &self.0.source)
            .finish()
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0
            .source
            .as_deref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

/// The group and retryable flag the catalog gives `code`, either
/// Product's, or none for a code neither Product knows, as a newer
/// engine's.
pub(crate) fn catalogued(code: ErrorCode) -> Option<(ErrorGroup, bool)> {
    entries::error_code(code.as_str()).map(|defined| (defined.group, defined.retryable))
}

/// C-SEND-SYNC and C-GOOD-ERR: an error crosses tasks and threads, and
/// converts into a [`BoxError`] with `?` (ADR 0109).
const _: () = {
    const fn send_sync_static<T: std::error::Error + Send + Sync + 'static>() {}
    send_sync_static::<Error>();
};

#[cfg(test)]
mod tests;
