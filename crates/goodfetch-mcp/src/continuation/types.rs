//! Public request, policy, identity, and response types for MCP call
//! continuation (ADRs 0028, 0038, 0059, 0070; spec #4770, issue 4834).

use std::fmt;
use std::sync::Arc;

use goodfetch_protocol::catalog::OperationClass;
use goodfetch_protocol::cli::CommandError;
use goodfetch_protocol::jsonrpc::ErrorObject;
use goodfetch_protocol::mcp::ContinuationUnsupportedReason;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::errors::unsupported_error;
use crate::oauth::VerifiedToken;

/// Time source returning Unix epoch milliseconds (ADR 0059: avoids calling
/// `SystemTime::now()` or `Instant::now()` directly).
#[derive(Clone)]
pub struct ContinuationClock(Arc<dyn Fn() -> u64 + Send + Sync>);

impl fmt::Debug for ContinuationClock {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ContinuationClock")
            .finish_non_exhaustive()
    }
}

impl ContinuationClock {
    /// Wraps a closure returning the current Unix epoch time in milliseconds.
    #[must_use]
    pub fn new(now_ms: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        Self(Arc::new(now_ms))
    }

    /// Returns the current Unix epoch timestamp in milliseconds.
    #[must_use]
    pub fn now_ms(&self) -> u64 {
        (self.0)()
    }
}

/// Configured `mcp.continuation.*` Limit settings (ADR 0028; spec #4770 D1).
///
/// Unset (`None`) bounds fail closed on admission rather than inventing
/// numeric defaults.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ContinuationLimits {
    /// `mcp.continuation.retention_ms`
    pub retention_ms: Option<u64>,
    /// `mcp.continuation.max_concurrent_calls`
    pub max_concurrent_calls: Option<u64>,
    /// `mcp.continuation.max_retained_bytes`
    pub max_retained_bytes: Option<u64>,
    /// `mcp.continuation.max_read_bytes`
    pub max_read_bytes: Option<u64>,
    /// `mcp.continuation.max_wait_ms`
    pub max_wait_ms: Option<u64>,
}

/// Validated positive continuation Limits required before admitting a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ValidatedContinuationLimits {
    /// Fixed retention window from admission to expiry, in milliseconds.
    pub(crate) retention_ms: u64,
    /// Maximum concurrently tracked continuations.
    pub(crate) max_concurrent_calls: usize,
    /// Maximum concurrently tracked continuations (wire `u64`).
    pub(crate) max_concurrent_calls_u64: u64,
    /// Maximum retained bytes across active continuations.
    pub(crate) max_retained_bytes: usize,
    /// Maximum retained bytes across active continuations (wire `u64`).
    pub(crate) max_retained_bytes_u64: u64,
    /// Maximum bytes returned in a single `continuation_read` page.
    pub(crate) max_read_bytes: usize,
    /// Maximum wait duration on initial call or blocking read/cancel.
    pub(crate) max_wait_ms: u64,
}

impl ContinuationLimits {
    /// Returns `true` when every required `mcp.continuation.*` Limit is
    /// configured to a valid value (so discovery and tool schemas may advertise
    /// continuation).
    #[must_use]
    pub fn is_configured(self) -> bool {
        self.validate().is_ok()
    }

    /// Validates that every required `mcp.continuation.*` bound is explicitly
    /// configured and positive (D1: fail closed, never invent defaults).
    ///
    /// # Errors
    ///
    /// Returns `continuation_unsupported` with `reason: unconfigured_limits`.
    pub(crate) fn validate(self) -> Result<ValidatedContinuationLimits, ErrorObject> {
        let missing = |key: &str| {
            unsupported_error(
                ContinuationUnsupportedReason::UnconfiguredLimits,
                format!(
                    "MCP call continuation requires `{key}` to be configured to a positive Limit before admitting calls."
                ),
                format!(
                    "Configure `{key}` (along with all `mcp.continuation.*` Limits) or call the tool without `continuation`."
                ),
            )
        };
        let retention_ms = self
            .retention_ms
            .filter(|&v| v >= 1)
            .ok_or_else(|| missing("mcp.continuation.retention_ms"))?;
        let max_concurrent_calls_u64 = self
            .max_concurrent_calls
            .filter(|&v| v >= 1)
            .ok_or_else(|| missing("mcp.continuation.max_concurrent_calls"))?;
        let max_retained_bytes_u64 = self
            .max_retained_bytes
            .filter(|&v| v >= 1)
            .ok_or_else(|| missing("mcp.continuation.max_retained_bytes"))?;
        let max_read_bytes_u64 = self
            .max_read_bytes
            .filter(|&v| v >= 1)
            .ok_or_else(|| missing("mcp.continuation.max_read_bytes"))?;
        let max_wait_ms = self
            .max_wait_ms
            .ok_or_else(|| missing("mcp.continuation.max_wait_ms"))?;

        Ok(ValidatedContinuationLimits {
            retention_ms,
            max_concurrent_calls: usize::try_from(max_concurrent_calls_u64).unwrap_or(usize::MAX),
            max_concurrent_calls_u64,
            max_retained_bytes: usize::try_from(max_retained_bytes_u64).unwrap_or(usize::MAX),
            max_retained_bytes_u64,
            max_read_bytes: usize::try_from(max_read_bytes_u64).unwrap_or(usize::MAX),
            max_wait_ms,
        })
    }

    /// Serializes configured limits for `ServerCapabilities.experimental["goodfetch/continuation"]`.
    #[must_use]
    pub(crate) fn discovery_json(self) -> Value {
        json!({
            "retention_ms": self.retention_ms,
            "max_concurrent_calls": self.max_concurrent_calls,
            "max_retained_bytes": self.max_retained_bytes,
            "max_read_bytes": self.max_read_bytes,
            "max_wait_ms": self.max_wait_ms,
        })
    }
}

/// Active continuation configuration attached to [`crate::server::ServerOptions`]
/// only when `mcp.continuation.enabled` is `true`.
#[derive(Clone, Debug)]
pub struct ContinuationConfig {
    /// Configured `mcp.continuation.*` Limits.
    pub limits: ContinuationLimits,
    /// Injected clock for admission, expiry, and deterministic tests.
    pub clock: ContinuationClock,
}

/// Eligibility policy classifying whether an MCP operation may use call
/// continuation (spec #4770, issue 4834).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContinuationPolicy {
    /// Eligible bounded non-Run operation whose execution bound comes from an
    /// explicit `timeout` argument or the engine's `HelloResult.timeouts`.
    BoundedOperation {
        /// Catalog `timeout.*` setting key governing this operation's default bound.
        timeout_setting: Option<&'static str>,
    },
    /// Operation already yields or operates on a usable `Run ID` (including
    /// `#4034` Recipe and Preset starts); continuation handle is suppressed.
    SuppressUseRunId,
    /// Operation is not opted in to MCP call continuation.
    Ineligible,
}

/// Classifies a catalog operation for MCP call continuation (spec #4770, #4834).
#[must_use]
pub(crate) fn policy_for_operation(
    operation: &str,
    timeout_setting: Option<&'static str>,
) -> ContinuationPolicy {
    match operation {
        "run.start" | "run.finish" | "run.cancel" | "run.progress" | "run.report"
        | "run.records" | "run.export" | "run.export_static" | "run.events" | "run.resume"
        | "run.retry_failed" | "recipe.start" | "catalog_run.start" | "crawl.start"
        | "crawl.resume" => ContinuationPolicy::SuppressUseRunId,
        "page.goto"
        | "page.reload"
        | "page.go_back"
        | "page.go_forward"
        | "page.read"
        | "page.evaluate"
        | "page.download"
        | "page.wait_for_url"
        | "page.wait_for_request"
        | "page.wait_for_response"
        | "page.wait_for_load_state"
        | "page.wait_for_function"
        | "page.act"
        | "page.extract"
        | "page.agent"
        | "page.invoke_site_tool"
        | "page.screenshot"
        | "page.pdf"
        | "page.content"
        | "page.formats"
        | "page.aria_snapshot" => ContinuationPolicy::BoundedOperation { timeout_setting },
        _ => ContinuationPolicy::Ineligible,
    }
}

/// Source of a continued call's finite execution bound (spec #4770).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExecutionBound {
    /// Explicit positive `timeout` argument passed on the tool call.
    ExplicitArgumentMs(u64),
    /// Finite `timeout.*` setting resolved by the engine during `hello`.
    EngineTimeoutSetting {
        /// Resolved finite timeout duration in milliseconds.
        duration_ms: u64,
    },
}

impl ExecutionBound {
    /// Returns the finite execution duration in milliseconds.
    #[must_use]
    pub(crate) const fn duration_ms(&self) -> u64 {
        match self {
            Self::ExplicitArgumentMs(ms) | Self::EngineTimeoutSetting { duration_ms: ms } => *ms,
        }
    }
}

/// Authorized secondary outcome reference that a caller may inspect after
/// losing the first reply or continuation handle without replaying an Effect.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum OutcomeReference {
    /// Authorized `Run ID` when the call ran inside a Run.
    RunId {
        /// The Run ID to inspect via `run_progress` / `run_report`.
        run_id: String,
    },
}

/// Verified HTTP caller authentication attached to `request.extensions()`
/// before stripping the raw `Authorization` header (ADRs 0017, 0067; #4834).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HttpCallerAuth {
    /// Loopback per-launch bearer token.
    LaunchToken,
    /// Verified OAuth 2.1 bearer token claims (never the raw bearer string).
    OAuth(VerifiedToken),
}

/// Verified OAuth 2.1 caller principal (`iss` + non-empty `sub`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct OAuthPrincipal {
    /// Verified `iss` claim.
    pub(crate) issuer: String,
    /// Verified non-empty `sub` claim.
    pub(crate) subject: String,
}

/// Verified caller identity bound to every continuation handle (spec #4770 D2).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum CallerIdentity {
    /// Single-peer stdio transport (`serve_stdio` / `serve_io`).
    Stdio,
    /// Stateful Streamable HTTP session (`Mcp-Session-Id`) with optional OAuth
    /// principal (when OAuth is configured, `principal` MUST be `Some`).
    HttpSession {
        /// `Mcp-Session-Id` header value.
        session_id: String,
        /// Verified OAuth principal, if OAuth authentication is active.
        principal: Option<OAuthPrincipal>,
    },
    /// Stateless `2026-07-28` Streamable HTTP with a verified OAuth `sub`.
    HttpOAuthStateless(OAuthPrincipal),
    /// Transport/authentication combination that cannot separate callers
    /// (e.g., stateless `2026-07-28` HTTP with shared `LaunchToken`, or
    /// OAuth without a non-empty `sub`). Always refused before execution.
    Unisolated,
}

impl CallerIdentity {
    /// Returns `true` when this identity can isolate independent callers.
    #[must_use]
    pub(crate) const fn is_isolated(&self) -> bool {
        !matches!(self, Self::Unisolated)
    }
}

/// Parsed per-call `"continuation"` opt-in argument from an eligible tool call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ContinuationCallRequest {
    /// Initial bounded wait in milliseconds before returning a partial reply.
    pub(crate) wait_ms: u64,
    /// Optional per-page byte cap override (`<= mcp.continuation.max_read_bytes`).
    pub(crate) max_bytes: Option<usize>,
}

impl ContinuationCallRequest {
    /// Parses the `"continuation"` object supplied on a tool call.
    ///
    /// # Errors
    ///
    /// Returns `continuation_unsupported` (`reason: invalid_bound`) when the
    /// payload is malformed or out of bounds.
    pub(crate) fn parse(value: &Value) -> Result<Self, ErrorObject> {
        let Some(object) = value.as_object() else {
            return Err(unsupported_error(
                ContinuationUnsupportedReason::InvalidBound,
                "The `continuation` argument must be an object with `wait_ms`.".to_owned(),
                "Pass `continuation: { \"wait_ms\": <non-negative integer> }` or omit `continuation` for an ordinary call.".to_owned(),
            ));
        };
        for key in object.keys() {
            if key != "wait_ms" && key != "max_bytes" {
                return Err(unsupported_error(
                    ContinuationUnsupportedReason::InvalidBound,
                    format!("Unknown `continuation` field `{key}`."),
                    "Pass only `wait_ms` and optional `max_bytes` inside `continuation`."
                        .to_owned(),
                ));
            }
        }
        let Some(wait_ms) = object.get("wait_ms").and_then(Value::as_u64) else {
            return Err(unsupported_error(
                ContinuationUnsupportedReason::InvalidBound,
                "The `continuation.wait_ms` field must be a non-negative integer in milliseconds."
                    .to_owned(),
                "Provide a non-negative integer `wait_ms` within `mcp.continuation.max_wait_ms`."
                    .to_owned(),
            ));
        };
        let max_bytes = match object.get("max_bytes") {
            None => None,
            Some(raw) => {
                let Some(val) = raw.as_u64().filter(|&v| v >= 1) else {
                    return Err(unsupported_error(
                        ContinuationUnsupportedReason::InvalidBound,
                        "The `continuation.max_bytes` field must be a positive integer.".to_owned(),
                        "Provide a positive `max_bytes` within `mcp.continuation.max_read_bytes`."
                            .to_owned(),
                    ));
                };
                Some(usize::try_from(val).unwrap_or(usize::MAX))
            }
        };
        Ok(Self { wait_ms, max_bytes })
    }
}

/// Parameters for the `continuation_read` MCP tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ContinuationReadParams {
    /// Opaque 256-bit hex continuation handle.
    pub(crate) continuation_id: String,
    /// Starting item cursor (`0` by default; idempotent on repeat).
    pub(crate) cursor: u64,
    /// Optional bounded wait duration in milliseconds (`0` by default).
    pub(crate) wait_ms: u64,
    /// Optional per-page byte cap (`<= mcp.continuation.max_read_bytes`).
    pub(crate) max_bytes: Option<usize>,
}

impl ContinuationReadParams {
    /// Parses `continuation_read` tool arguments.
    ///
    /// # Errors
    ///
    /// Returns `continuation_unsupported` (`reason: invalid_bound`) on malformed
    /// arguments.
    pub(crate) fn parse(arguments: &Map<String, Value>) -> Result<Self, ErrorObject> {
        for key in arguments.keys() {
            if !matches!(
                key.as_str(),
                "continuation_id" | "cursor" | "wait_ms" | "max_bytes"
            ) {
                return Err(unsupported_error(
                    ContinuationUnsupportedReason::InvalidBound,
                    format!("Unknown `continuation_read` argument `{key}`."),
                    "Pass only `continuation_id` and optional `cursor`, `wait_ms`, and `max_bytes`."
                        .to_owned(),
                ));
            }
        }
        let Some(continuation_id) = arguments
            .get("continuation_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err(unsupported_error(
                ContinuationUnsupportedReason::InvalidBound,
                "`continuation_read` requires a non-empty `continuation_id` string.".to_owned(),
                "Pass the `continuation_id` returned by the initial continued tool call."
                    .to_owned(),
            ));
        };
        let cursor = match arguments.get("cursor") {
            None => 0,
            Some(v) => v.as_u64().ok_or_else(|| {
                unsupported_error(
                    ContinuationUnsupportedReason::InvalidBound,
                    "`cursor` must be a non-negative integer.".to_owned(),
                    "Pass `cursor: 0` or the `next_cursor` from the previous read.".to_owned(),
                )
            })?,
        };
        let wait_ms = match arguments.get("wait_ms") {
            None => 0,
            Some(v) => v.as_u64().ok_or_else(|| {
                unsupported_error(
                    ContinuationUnsupportedReason::InvalidBound,
                    "`wait_ms` must be a non-negative integer.".to_owned(),
                    "Pass a non-negative integer `wait_ms` within `mcp.continuation.max_wait_ms`."
                        .to_owned(),
                )
            })?,
        };
        let max_bytes = match arguments.get("max_bytes") {
            None => None,
            Some(v) => {
                let raw = v.as_u64().filter(|&n| n >= 1).ok_or_else(|| {
                    unsupported_error(
                        ContinuationUnsupportedReason::InvalidBound,
                        "`max_bytes` must be a positive integer.".to_owned(),
                        "Pass a positive `max_bytes` within `mcp.continuation.max_read_bytes`."
                            .to_owned(),
                    )
                })?;
                Some(usize::try_from(raw).unwrap_or(usize::MAX))
            }
        };
        Ok(Self {
            continuation_id: continuation_id.to_owned(),
            cursor,
            wait_ms,
            max_bytes,
        })
    }
}

/// Parameters for the `continuation_cancel` MCP tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ContinuationCancelParams {
    /// Opaque 256-bit hex continuation handle.
    pub(crate) continuation_id: String,
    /// Optional bounded wait duration for engine confirmation (`0` by default).
    pub(crate) wait_ms: u64,
}

impl ContinuationCancelParams {
    /// Parses `continuation_cancel` tool arguments.
    ///
    /// # Errors
    ///
    /// Returns `continuation_unsupported` (`reason: invalid_bound`) on malformed
    /// arguments.
    pub(crate) fn parse(arguments: &Map<String, Value>) -> Result<Self, ErrorObject> {
        for key in arguments.keys() {
            if !matches!(key.as_str(), "continuation_id" | "wait_ms") {
                return Err(unsupported_error(
                    ContinuationUnsupportedReason::InvalidBound,
                    format!("Unknown `continuation_cancel` argument `{key}`."),
                    "Pass only `continuation_id` and optional `wait_ms`.".to_owned(),
                ));
            }
        }
        let Some(continuation_id) = arguments
            .get("continuation_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err(unsupported_error(
                ContinuationUnsupportedReason::InvalidBound,
                "`continuation_cancel` requires a non-empty `continuation_id` string.".to_owned(),
                "Pass the `continuation_id` returned by the initial continued tool call."
                    .to_owned(),
            ));
        };
        let wait_ms = match arguments.get("wait_ms") {
            None => 0,
            Some(v) => v.as_u64().ok_or_else(|| {
                unsupported_error(
                    ContinuationUnsupportedReason::InvalidBound,
                    "`wait_ms` must be a non-negative integer.".to_owned(),
                    "Pass a non-negative integer `wait_ms` within `mcp.continuation.max_wait_ms`."
                        .to_owned(),
                )
            })?,
        };
        Ok(Self {
            continuation_id: continuation_id.to_owned(),
            wait_ms,
        })
    }
}

/// Lifecycle state of a tracked continuation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ContinuationStatus {
    /// The underlying engine invocation is still running.
    Running,
    /// The underlying engine invocation succeeded.
    Completed,
    /// The underlying engine invocation failed (including late panic or deadline).
    Failed,
    /// The underlying engine invocation was confirmed cancelled.
    Cancelled,
    /// The owning engine Connection or supervisor ended before confirmation.
    Lost,
}

/// Cancellation state reported in continuation read/cancel responses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CancellationStateKind {
    /// No invocation cancellation has been requested.
    None,
    /// Invocation cancellation was requested (`$/cancel` sent) and confirmation is pending.
    CancelRequested,
    /// Engine confirmed `call_cancelled` (`-32006`, `Unavailable`).
    ConfirmedCancelled,
    /// The underlying call completed before cancellation took effect.
    CompletedBeforeCancel,
}

/// Structured cancellation disclosure attached to continuation responses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CancellationDisclosure {
    /// Current invocation cancellation state.
    pub(crate) state: CancellationStateKind,
    /// `true` when an `Effect` may have occurred before or during cancellation/loss.
    pub(crate) uncertain_effect: bool,
}

/// One retained progress item in a continuation buffer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ContinuationItem {
    /// Monotonic zero-based item position (cursor address).
    pub(crate) position: u64,
    /// Entry kind (`"progress"`).
    pub(crate) kind: &'static str,
    /// Numeric progress counter.
    pub(crate) progress: f64,
    /// Optional total count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) total: Option<f64>,
    /// Human-readable progress message.
    pub(crate) message: String,
}

/// Bounded response returned by an initial partial continued call,
/// `continuation_read`, or `continuation_cancel`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct ContinuationPage {
    /// Opaque 256-bit hex continuation handle.
    pub(crate) continuation_id: String,
    /// Canonical catalog operation name (e.g. `page.goto`).
    pub(crate) operation: String,
    /// Current invocation lifecycle state.
    pub(crate) status: ContinuationStatus,
    /// Cursor requested for this page.
    pub(crate) cursor: u64,
    /// Next cursor to pass on the following read.
    pub(crate) next_cursor: u64,
    /// Whether additional items or terminal output may still be read.
    pub(crate) has_more: bool,
    /// `true` when progress or payload output exceeded retained/read byte bounds.
    pub(crate) truncated: bool,
    /// Fixed RFC 3339 UTC retention expiry disclosed at admission (never extended).
    pub(crate) expires_at: String,
    /// Fixed RFC 3339 UTC execution deadline disclosed at admission.
    pub(crate) execution_deadline: String,
    /// Retained progress items starting at `cursor`.
    pub(crate) items: Vec<ContinuationItem>,
    /// Completed tool result, present ONLY once `status == completed` and the
    /// final buffered item slice has been reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) result: Option<Value>,
    /// Typed CLI/MCP error, present when `status` is `failed`, `cancelled`, or `lost`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<CommandError>,
    /// Authorized outcome reference, when available (e.g., an existing `Run ID`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) outcome_reference: Option<OutcomeReference>,
    /// Explicit cancellation and Effect-uncertainty status.
    pub(crate) cancellation: CancellationDisclosure,
    /// Optional extracted screenshot `(base64_data, mime_type)` carried out-of-band
    /// for `ContentBlock::image` projection (never serialized into JSON/text!).
    #[serde(skip)]
    pub(crate) extracted_screenshot: Option<(String, String)>,
}

/// Request parameters passed to [`super::ContinuationStore::admit`].
#[derive(Clone, Debug)]
pub(crate) struct AdmissionRequest<'a> {
    /// Verified caller identity.
    pub(crate) caller: CallerIdentity,
    /// Active MCP profile name (handles are bound to caller + profile).
    pub(crate) profile: &'a str,
    /// Canonical catalog operation name.
    pub(crate) operation: &'a str,
    /// Catalog operation class (`Read`, `IdempotentWrite`, or `Effect`).
    pub(crate) class: OperationClass,
    /// Policy classified by [`policy_for_operation`].
    pub(crate) policy: ContinuationPolicy,
    /// Tool arguments (after stripping `"continuation"`).
    pub(crate) arguments: &'a Map<String, Value>,
    /// Resolved finite engine timeout (ms) for `policy`'s `timeout_setting`, if any.
    pub(crate) resolved_engine_timeout_ms: Option<u64>,
    /// Parsed `"continuation"` call request.
    pub(crate) request: ContinuationCallRequest,
}

/// Successfully admitted continuation reservation ready to dispatch to the engine.
#[derive(Clone, Debug)]
pub(crate) struct AdmittedContinuation {
    /// Opaque 256-bit hex continuation handle.
    pub(crate) continuation_id: String,
    /// Fixed RFC 3339 UTC retention expiry.
    pub(crate) expires_at: String,
    /// Admission-fixed expiry timestamp in Unix epoch milliseconds.
    pub(crate) expires_at_ms: u64,
    /// Initial bounded wait duration in milliseconds.
    pub(crate) wait_ms: u64,
    /// Optional per-page byte cap for the initial response.
    pub(crate) max_bytes: Option<usize>,
}

/// Outcome of the initial bounded wait on a continued tool call.
#[derive(Clone, Debug)]
pub(crate) enum InitialWaitOutcome {
    /// Completed cleanly within `wait_ms` with no partial progress needed.
    CompletedImmediately {
        /// Stripped JSON result value.
        result: Value,
        /// Optional extracted screenshot `(base64, mime_type)`.
        extracted_screenshot: Option<(String, String)>,
    },
    /// Still running (or produced progress/error/truncation); return a
    /// structured [`ContinuationPage`] carrying the handle and fixed expiry.
    Continued(Box<ContinuationPage>),
}
