//! Typed internal transport errors convertible losslessly into both
//! `goodfetch_collie_client::Error` and `goodfetch_protocol::jsonrpc::ErrorObject`
//! (ADRs 0038, 0055, and 0080).

use goodfetch_protocol::connection::{
    CONNECTION_LOST, CONNECTION_OVERLOADED, ConnectionOverloadedDetails, DEADLINE_EXCEEDED,
    DeadlineExceededDetails, OverloadedBound, WaitedFor,
};
use goodfetch_protocol::daemon::DAEMON_UNREACHABLE;
use goodfetch_protocol::jsonrpc::ErrorObject;
use goodfetch_protocol::settings::{
    SETTING_INVALID, SettingInvalidDetails, SettingLimit, SettingsLayer,
};
use serde_json::{Map, Value};

/// Validation failure when reading local `connection.*` admission bounds.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BoundsError {
    /// A `connection.*` bound is not a whole number of `1` or more.
    #[error("`{key}` is not valid: {reason}; {fix}.")]
    SettingInvalid {
        /// Canonical setting key (e.g. `connection.max_pending_calls`).
        key: &'static str,
        /// Why the provided value was rejected.
        reason: String,
        /// Remediation guidance for the caller.
        fix: String,
    },
}

impl BoundsError {
    /// Returns the structured `setting_invalid` payload at [`SettingsLayer::Run`].
    #[must_use]
    pub fn details(&self) -> SettingInvalidDetails {
        match self {
            Self::SettingInvalid { key, reason, fix } => SettingInvalidDetails {
                key: (*key).to_owned(),
                layer: Some(SettingsLayer::Run),
                reason: reason.clone(),
                limit: None,
                fix: Some(fix.clone()),
            },
        }
    }

    /// Converts this validation error into a canonical JSON-RPC `setting_invalid`
    /// [`ErrorObject`].
    #[must_use]
    pub fn to_error_object(&self) -> ErrorObject {
        let map = serde_json::to_value(self.details())
            .ok()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        ErrorObject::from_definition(&SETTING_INVALID, self.to_string(), map)
    }
}

/// Refusal raised synchronously before dispatch when local pending-call or
/// queued-write-byte admission bounds are saturated (`connection_overloaded`).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{what_failed}")]
pub struct OverloadedError {
    /// Which local admission bound was reached.
    pub bound: OverloadedBound,
    /// Enforced bound value.
    pub value: usize,
    /// Human-readable description of what failed.
    pub what_failed: String,
    /// Actionable remediation hint.
    pub fix: String,
}

impl OverloadedError {
    /// Returns the structured wire [`ConnectionOverloadedDetails`].
    #[must_use]
    pub fn details(&self) -> ConnectionOverloadedDetails {
        ConnectionOverloadedDetails {
            bound: self.bound,
            value: u64::try_from(self.value).unwrap_or(u64::MAX),
        }
    }

    /// Converts this refusal into a canonical JSON-RPC `connection_overloaded`
    /// [`ErrorObject`].
    #[must_use]
    pub fn to_error_object(&self) -> ErrorObject {
        let mut details = serde_json::to_value(self.details())
            .ok()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        details.insert("fix".to_owned(), Value::String(self.fix.clone()));
        ErrorObject::from_definition(&CONNECTION_OVERLOADED, self.what_failed.clone(), details)
    }
}

/// Expiry of a queued or held call before it was sent on the wire
/// (`deadline_exceeded`).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "the call waited {elapsed_ms} ms (limit `{}` = {} ms) while queued, so it was not sent",
    limit.key,
    limit.value
)]
pub struct QueueDeadlineError {
    /// Effective `timeout.*` setting limit attributed to the call.
    pub limit: SettingLimit,
    /// Whole milliseconds waited before expiring unsent.
    pub elapsed_ms: u64,
    /// What the call waited for (`calls_in_flight` or `hello`).
    pub waited_for: WaitedFor,
}

impl QueueDeadlineError {
    /// Converts this expiry into a canonical JSON-RPC `deadline_exceeded`
    /// [`ErrorObject`] carrying `limit`, `elapsed`, `waited_for`, and `fix`.
    #[must_use]
    pub fn to_error_object(&self) -> ErrorObject {
        let limit_key = &self.limit.key;
        let limit_value = &self.limit.value;
        let elapsed = self.elapsed_ms;
        let (message, fix) = if self.waited_for == WaitedFor::HELLO {
            (
                format!(
                    "The call waited {elapsed} ms (limit `{limit_key}` = {limit_value} ms) while reaching the engine again, so it was not sent."
                ),
                "Give the call a longer `timeout`, or make it again once the engine is reached.",
            )
        } else {
            (
                format!(
                    "The call waited {elapsed} ms (limit `{limit_key}` = {limit_value} ms) for a place among the engine's calls in flight, so it was not sent."
                ),
                "Make fewer calls at once on this Connection, or give the call a longer `timeout`.",
            )
        };
        let mut details: Map<String, Value> = serde_json::to_value(DeadlineExceededDetails {
            limit: self.limit.clone(),
            elapsed: self.elapsed_ms,
            waited_for: self.waited_for.clone(),
            ended_by: None,
            observed: None,
        })
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
        details.insert("fix".to_owned(), Value::String(fix.to_owned()));
        ErrorObject::from_definition(&DEADLINE_EXCEEDED, message, details)
    }
}

/// JSON-RPC wire frame encoding error.
#[derive(Debug, thiserror::Error)]
pub enum WireError {
    /// Serializing a JSON-RPC frame failed.
    #[error("failed to serialize JSON-RPC frame: {0}")]
    Serialize(#[from] serde_json::Error),
}

/// Failure returned by a [`crate::redirect::RedirectDialer`] when dialing an
/// `advertise_url`.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RedirectDialError {
    /// `advertise_url` is malformed or disallowed by transport policy; callers
    /// must surface the original `run_moved` error unchanged.
    #[error("invalid or disallowed advertise_url")]
    InvalidUrl,
    /// Opening the byte stream to `advertise_url` failed.
    #[error("{0}")]
    Transport(String),
}

/// Failure opening and greeting a temporary redirected Group member connection.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum RedirectError {
    /// `advertise_url` was missing, blank, or rejected by the dialer; callers
    /// must surface the original `run_moved` error unchanged.
    #[error("invalid or absent advertise_url")]
    InvalidAdvertiseUrl,
    /// Opening the redirected transport failed.
    #[error("No Group member at {advertise_url} opened a connection: {reason}")]
    Unreachable {
        /// The `advertise_url` that could not be reached.
        advertise_url: String,
        /// Underlying transport failure description.
        reason: String,
    },
    /// The redirect handshake budget expired before `hello` completed.
    #[error("redirect handshake timed out")]
    TimedOut,
    /// The redirected connection or dial task closed before `hello` answered.
    #[error("redirected connection closed before hello completed")]
    Closed,
    /// The target Group member refused `hello` with a JSON-RPC error.
    #[error("redirected Group member refused hello: {}", .0.message)]
    HelloRefused(Box<ErrorObject>),
    /// Serializing `hello` or deserializing `HelloResult` failed.
    #[error("invalid redirect hello payload: {0}")]
    InvalidHello(String),
}

impl RedirectError {
    /// Converts a redirect failure into a JSON-RPC [`ErrorObject`], preserving
    /// `original` (`run_moved`) unchanged when `advertise_url` was absent or
    /// rejected by the dialer.
    #[must_use]
    pub fn into_error_object(self, original: ErrorObject) -> ErrorObject {
        match self {
            Self::InvalidAdvertiseUrl => original,
            Self::HelloRefused(error) => *error,
            Self::Unreachable {
                advertise_url,
                reason,
            } => ErrorObject::from_definition(
                &DAEMON_UNREACHABLE,
                format!("No Group member at {advertise_url} opened a connection: {reason}"),
                fix_details(
                    "Check that the target Group member is running and reachable at its advertise_url.",
                ),
            ),
            Self::TimedOut => ErrorObject::from_definition(
                &DEADLINE_EXCEEDED,
                "The redirect handshake timed out before the target Group member answered `hello`."
                    .to_owned(),
                fix_details(
                    "Check network latency to the target Group member, or raise `timeout.connect`.",
                ),
            ),
            Self::Closed => ErrorObject::from_definition(
                &CONNECTION_LOST,
                "The redirected Group member connection closed before `hello` completed."
                    .to_owned(),
                fix_details("Retry the call or inspect the target Group member."),
            ),
            Self::InvalidHello(reason) => ErrorObject::from_definition(
                &CONNECTION_LOST,
                format!("Invalid `hello` response from redirected Group member: {reason}"),
                fix_details("Check that every Group member runs a compatible Goodfetch version."),
            ),
        }
    }
}

fn fix_details(fix: &str) -> Map<String, Value> {
    let mut details = Map::new();
    details.insert("fix".to_owned(), Value::String(fix.to_owned()));
    details
}
