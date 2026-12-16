//! Settings, Error codes, and shared type values for the Model Context Protocol
//! server (ADRs 0017, 0028, 0038, 0067, 0070, 0090, 0095, 0099; specs #608 and
//! #4770, issues 1363, 1367 and 4834).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::{
    Authority, Entries, ErrorCodeDefinition, ErrorGroup, ProtocolVersion, Setting, SharedType,
    SharedTypeValue, ValueKind,
};

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// The five Collie MCP profiles, carried identically by Collie and Foxhound
/// (ADRs 0090, 0095; issue 1363).
pub const PROFILES: &[&str] = &["browser", "agent", "run", "code", "full"];

/// All MCP profiles recognized across Collie and Foxhound (issues 1363 and 1516).
pub const ALL_PROFILES: &[&str] = &["browser", "agent", "run", "code", "full", "crawl", "data"];

fn browser() -> serde_json::Value {
    serde_json::Value::String("browser".to_owned())
}

fn disabled() -> serde_json::Value {
    serde_json::Value::Bool(false)
}

fn unset() -> serde_json::Value {
    serde_json::Value::Null
}

/// `mcp.profile` (ADRs 0070, 0090, 0095; issues 1363 and 1516).
pub const PROFILE: Setting = Setting {
    name: "mcp.profile",
    description: "Which tool profile `mcp` serves when `--profile` is not passed: `browser` (Collie's default), `agent`, `run`, `code` or `full`, plus Foxhound's `crawl` (Foxhound's default) and `data`. A Collie profile offers the same tools in both Collie and Foxhound executables.",
    kind: ValueKind::Choice(ALL_PROFILES),
    default: browser,
    clearable: false,
    authority: Authority::Configuration,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `mcp.oauth.issuer` (ADRs 0017, 0028, 0067; issue 1367).
pub const OAUTH_ISSUER: Setting = Setting {
    name: "mcp.oauth.issuer",
    description: "The OAuth 2.1 authorization server issuer URL (`https://…`; plain `http://` only for a loopback test stub) a remote Streamable HTTP MCP server trusts and publishes in its RFC 9728 protected-resource metadata (`authorization_servers`). Unset by default; required alongside `mcp.oauth.audience` and TLS (`daemon.tls.*`) whenever `mcp --http` binds a non-loopback address. Set in user configuration or an Operator policy only.",
    kind: ValueKind::Text,
    default: unset,
    clearable: true,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `mcp.oauth.audience` (ADRs 0017, 0028, 0067; issue 1367).
pub const OAUTH_AUDIENCE: Setting = Setting {
    name: "mcp.oauth.audience",
    description: "The expected OAuth 2.1 audience (`aud` claim and RFC 9728 `resource` identifier) a remote Streamable HTTP MCP server requires on incoming bearer tokens. Unset by default; required alongside `mcp.oauth.issuer` and TLS (`daemon.tls.*`) whenever `mcp --http` binds a non-loopback address. Tokens with another audience are refused and never passed to the engine or a Daemon. Set in user configuration or an Operator policy only.",
    kind: ValueKind::Text,
    default: unset,
    clearable: true,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `mcp.continuation.enabled` (ADRs 0028, 0038, 0070; spec #4770, issue 4834).
pub const CONTINUATION_ENABLED: Setting = Setting {
    name: "mcp.continuation.enabled",
    description: "Whether the MCP server accepts explicit opt-in call continuation for eligible bounded non-Run operations. Off by default with zero added tools, background work, or retained state.",
    kind: ValueKind::Boolean,
    default: disabled,
    clearable: false,
    authority: Authority::Configuration,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `mcp.continuation.retention_ms` (ADRs 0028, 0038, 0070; spec #4770, issue 4834).
pub const CONTINUATION_RETENTION_MS: Setting = Setting {
    name: "mcp.continuation.retention_ms",
    description: "Total retention window, in milliseconds from admission to fixed expiry, for a continued MCP call. Unset by default; must be explicitly configured to exceed the call's finite execution bound so output remains readable after completion.",
    kind: ValueKind::Duration,
    default: unset,
    clearable: true,
    authority: Authority::Configuration,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `mcp.continuation.max_concurrent_calls` (ADRs 0028, 0038, 0070; spec #4770, issue 4834).
pub const CONTINUATION_MAX_CONCURRENT_CALLS: Setting = Setting {
    name: "mcp.continuation.max_concurrent_calls",
    description: "Maximum number of tracked continued MCP calls retained concurrently in memory. Unset by default; must be explicitly configured to a positive Limit before continuation calls are admitted.",
    kind: ValueKind::Count,
    default: unset,
    clearable: true,
    authority: Authority::Configuration,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `mcp.continuation.max_retained_bytes` (ADRs 0028, 0038, 0070; spec #4770, issue 4834).
pub const CONTINUATION_MAX_RETAINED_BYTES: Setting = Setting {
    name: "mcp.continuation.max_retained_bytes",
    description: "Maximum retained progress and result bytes held across active continued MCP calls. Unset by default; must be explicitly configured to a positive Limit before continuation calls are admitted.",
    kind: ValueKind::Count,
    default: unset,
    clearable: true,
    authority: Authority::Configuration,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `mcp.continuation.max_read_bytes` (ADRs 0028, 0038, 0070; spec #4770, issue 4834).
pub const CONTINUATION_MAX_READ_BYTES: Setting = Setting {
    name: "mcp.continuation.max_read_bytes",
    description: "Maximum bytes returned by a single `continuation_read` page. Unset by default; must be explicitly configured to a positive Limit before continuation calls are admitted.",
    kind: ValueKind::Count,
    default: unset,
    clearable: true,
    authority: Authority::Configuration,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `mcp.continuation.max_wait_ms` (ADRs 0028, 0038, 0070; spec #4770, issue 4834).
pub const CONTINUATION_MAX_WAIT_MS: Setting = Setting {
    name: "mcp.continuation.max_wait_ms",
    description: "Maximum bounded wait duration, in milliseconds, permitted on an initial continued tool call or a `continuation_read` / `continuation_cancel` call. Unset by default; must be explicitly configured before continuation calls are admitted.",
    kind: ValueKind::Duration,
    default: unset,
    clearable: true,
    authority: Authority::Configuration,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// Refusal before starting an MCP call when continuation is disabled,
/// ineligible, unconfigured, unbounded, or not isolated across callers
/// (ADRs 0038, 0070; spec #4770, issue 4834).
pub const CONTINUATION_UNSUPPORTED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "continuation_unsupported",
    description: "Call continuation was refused before execution because continuation is disabled, unconfigured, ineligible for the operation, unbounded, lacks retrieval margin after completion, or cannot isolate callers on this transport.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// Why a continuation request was refused before execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContinuationUnsupportedReason {
    /// `mcp.continuation.enabled` is false.
    Disabled,
    /// The operation is not opted in to MCP call continuation.
    OperationNotEligible,
    /// A usable `Run ID` (or Recipe / Preset retrieval) already covers this operation.
    UseRunId,
    /// The active transport and authentication mode cannot separate independent callers.
    TransportNotIsolated,
    /// The call has no finite execution bound.
    UnboundedExecution,
    /// Configured `mcp.continuation.retention_ms` leaves no retrieval margin after the latest completion.
    InsufficientRetentionWindow,
    /// A requested wait, read, or timeout bound was invalid or exceeded configured Limits.
    InvalidBound,
    /// One or more required `mcp.continuation.*` Limit settings are unset or zero.
    UnconfiguredLimits,
}

/// Typed details for [`CONTINUATION_UNSUPPORTED`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContinuationUnsupportedDetails {
    /// Structured reason why continuation was refused before execution.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub reason: ContinuationUnsupportedReason,
    /// Concrete remediation step for the caller or operator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fix: Option<String>,
}

/// Refusal before starting an MCP call when continuation capacity or retained
/// byte Limits are full (ADRs 0038, 0070; spec #4770, issue 4834).
pub const CONTINUATION_CAPACITY_EXCEEDED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "continuation_capacity_exceeded",
    description: "Call continuation was refused before execution because the active concurrent continuation Limit or retained byte Limit has been reached.",
    group: ErrorGroup::Unavailable,
    retryable: true,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// Which continuation capacity Limit refused admission.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContinuationCapacityLimit {
    /// `mcp.continuation.max_concurrent_calls` was reached.
    MaxConcurrentCalls,
    /// `mcp.continuation.max_retained_bytes` would be exceeded.
    MaxRetainedBytes,
}

/// Typed details for [`CONTINUATION_CAPACITY_EXCEEDED`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContinuationCapacityExceededDetails {
    /// Which configured continuation Limit was reached.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub limit: ContinuationCapacityLimit,
    /// The configured maximum value of that Limit.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub max: u64,
    /// Concrete remediation step for the caller or operator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fix: Option<String>,
}

/// Unknown continuation handle or caller/profile mismatch (deliberately
/// indistinguishable to prevent cross-caller probing; spec #4770, issue 4834).
pub const CONTINUATION_NOT_FOUND: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "continuation_not_found",
    description: "No continued call matching the handle is visible to this caller and profile. Do not replay an Effect automatically; inspect an authorized outcome reference if one is available.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// Typed details for [`CONTINUATION_NOT_FOUND`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContinuationNotFoundDetails {
    /// Whether an underlying Effect's completion state may be uncertain.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub uncertain_effect: bool,
    /// Concrete guidance for checking authorized outcome references without replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fix: Option<String>,
}

/// Continuation handle whose fixed retention expiry has passed (spec #4770, issue 4834).
pub const CONTINUATION_EXPIRED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "continuation_expired",
    description: "The continued call passed its fixed retention expiry and its retained state was evicted; it is never restarted automatically.",
    group: ErrorGroup::Unavailable,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// Typed details for [`CONTINUATION_EXPIRED`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContinuationExpiredDetails {
    /// Fixed RFC 3339 UTC timestamp at which retention expired.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub expires_at: String,
    /// Concrete remediation step for the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fix: Option<String>,
}

/// A blocking `continuation_read` wait was cancelled by the caller while the
/// underlying engine invocation stayed running (spec #4770, issue 4834).
pub const CONTINUATION_READ_CANCELLED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "continuation_read_cancelled",
    description: "The waiting `continuation_read` request was cancelled without cancelling the underlying call or extending its fixed expiry.",
    group: ErrorGroup::Unavailable,
    retryable: true,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// Typed details for [`CONTINUATION_READ_CANCELLED`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContinuationReadCancelledDetails {
    /// The opaque continuation handle whose read wait stopped.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub continuation_id: String,
    /// Fixed RFC 3339 UTC retention expiry (unchanged by the cancelled read).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub expires_at: String,
    /// Concrete remediation step for the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fix: Option<String>,
}

/// The owning Connection or supervisor state disappeared before completion was
/// confirmed (spec #4770, issue 4834).
pub const CONTINUATION_OWNER_LOST: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "continuation_owner_lost",
    description: "The owning engine Connection or supervisor ended before confirming the call's outcome. The server never replays or silently restarts the call.",
    group: ErrorGroup::Unavailable,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// Typed details for [`CONTINUATION_OWNER_LOST`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContinuationOwnerLostDetails {
    /// Whether an underlying Effect's completion state is uncertain.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub uncertain_effect: bool,
    /// Concrete remediation step for the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fix: Option<String>,
}

/// The shared type values of `SharedType::McpProfile` for Collie's five
/// profiles (ADR 0095, issue 1363).
pub const PROFILE_VALUES: &[SharedTypeValue] = &[
    SharedTypeValue {
        shared_type: SharedType::McpProfile,
        name: "browser",
        description: "Collie's default MCP profile: Run lifecycle, Session and page opening/closing, navigation and reading, locator actions, and Saved identity listing.",
        arrived_in: ARRIVED_IN,
    },
    SharedTypeValue {
        shared_type: SharedType::McpProfile,
        name: "agent",
        description: "The `browser` MCP profile plus `page_agent`.",
        arrived_in: ARRIVED_IN,
    },
    SharedTypeValue {
        shared_type: SharedType::McpProfile,
        name: "run",
        description: "Runs, Run reports, `recipe_start`, `catalog_run_start`, `schedule_*`, `usage_*`, and Run index reads, with no page tools.",
        arrived_in: ARRIVED_IN,
    },
    SharedTypeValue {
        shared_type: SharedType::McpProfile,
        name: "code",
        description: "Code mode (`code_mode_run`) and product documentation resources, with no per-operation tools.",
        arrived_in: ARRIVED_IN,
    },
    SharedTypeValue {
        shared_type: SharedType::McpProfile,
        name: "full",
        description: "Every agent-surface operation of the Product, excluding person-only and granting operations.",
        arrived_in: ARRIVED_IN,
    },
];

/// The MCP server's catalog entries.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[],
    events: &[],
    handler_requests: &[],
    error_codes: &[
        CONTINUATION_UNSUPPORTED,
        CONTINUATION_CAPACITY_EXCEEDED,
        CONTINUATION_NOT_FOUND,
        CONTINUATION_EXPIRED,
        CONTINUATION_READ_CANCELLED,
        CONTINUATION_OWNER_LOST,
    ],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[
        PROFILE,
        OAUTH_ISSUER,
        OAUTH_AUDIENCE,
        CONTINUATION_ENABLED,
        CONTINUATION_RETENTION_MS,
        CONTINUATION_MAX_CONCURRENT_CALLS,
        CONTINUATION_MAX_RETAINED_BYTES,
        CONTINUATION_MAX_READ_BYTES,
        CONTINUATION_MAX_WAIT_MS,
    ],
    hook_stages: &[],
    shared_type_values: PROFILE_VALUES,
};
