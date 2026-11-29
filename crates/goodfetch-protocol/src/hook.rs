//! The Error code a Hook that raises fails with (ADRs 0033, 0051, 0079 and
//! 0104): a crawl's Hook in code, or a Collie Run's Script Hook, which
//! names the `script_*` code it wraps. The codes only a crawl's Hooks raise
//! are Foxhound's own, in [`crate::foxhound::hook`].

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::{Entries, ErrorCodeDefinition, ErrorGroup, HookStage, ProtocolVersion};
use crate::open_value::UnknownValue;

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// A second Hook of one name in a scope's `hooks` or on a crawl (ADRs 0088 and
/// 0104).
pub const HOOK_DUPLICATE: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "hook_duplicate",
    description: "A scope's `hooks` setting or a crawl declares a second Hook of a name one of its Hooks already carries, so opening the scope or declaring the Hook failed at once, with no I/O: a name identifies one Hook, in `hook_failed`, in the Run trace and for a test's `runHook`. The details name the Hook and its stage. Give each Hook its own `name`.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// What `hook_duplicate` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HookDuplicateDetails {
    /// The name both Hooks carry.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub hook: String,
    /// The stage of the second Hook, the one refused.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub stage: String,
}

/// A Hook that raised (ADRs 0104, 0079 and 0109).
pub const HOOK_FAILED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "hook_failed",
    description: "A Hook raised, so its work failed: an attempt commits nothing, and one that failed at the Record stage commits none of what it staged. The message always names the exception. The details name the stage, the Hook, the request's Label (`null` at a lifecycle stage or outside a crawl), the exception's type, message and stack, and the Goodfetch code raised inside (`null` for the program's own exception). A wrapped code is retried when its own retryable flag says so; in a crawl, the program's own exception only when `crawl.retry.handler_failed` is on, since a bug fails the same way every time, and either retry draws on `crawl.retry.max`.",
    group: ErrorGroup::Program,
    retryable: true,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// A forbidden request header (ADRs 0033 and 0104).
pub const HEADER_FORBIDDEN: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "header_forbidden",
    description: "A seed, enqueue or Hook tried to set a header the engine owns (`Host`, `Cookie`, `Authorization`, `Proxy-*`, or a method-override header), so nothing was added or changed. The details name the forbidden header. Remove the header, or use the engine's own session, proxy or method APIs instead.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// What `header_forbidden` details.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HeaderForbiddenDetails {
    /// The forbidden header name, as given.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: String,
}

/// Whether `name` is one of ADR 0033's forbidden request headers (`Host`,
/// `Cookie`, `Authorization`, `Proxy-*`, or method-override headers),
/// compared ASCII case-insensitively.
#[must_use]
pub fn is_forbidden_request_header(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "host"
            | "cookie"
            | "authorization"
            | "x-http-method-override"
            | "x-http-method"
            | "x-method-override"
    ) || lower.starts_with("proxy-")
}

/// Whether `byte` is an RFC 9110 `tchar` token byte.
const fn is_http_token_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'!' | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'\''
            | b'*'
            | b'+'
            | b'-'
            | b'.'
            | b'^'
            | b'_'
            | b'`'
            | b'|'
            | b'~'
            | b'0'..=b'9'
            | b'A'..=b'Z'
            | b'a'..=b'z'
    )
}

/// Whether `(name, header)` is allowed in a crawl request's `secret_headers`
/// or a route override on a crawl request's own document fetch (ADRs 0033,
/// 0092 and 0104): any non-forbidden header is allowed, and `Authorization` is
/// the one exception to ADR 0033's forbidden headers when its whole value is a
/// Secret placeholder, optionally after an HTTP auth scheme followed by a
/// single space (such as `Bearer `). Every other forbidden header (`Host`,
/// `Cookie`, `Proxy-*`, method overrides) and every other `Authorization` form
/// is refused.
#[must_use]
pub fn is_allowed_crawl_secret_header(
    name: &str,
    header: &crate::page::request::SecretHeader,
) -> bool {
    if !is_forbidden_request_header(name) {
        return true;
    }
    if !name.trim().eq_ignore_ascii_case("authorization") {
        return false;
    }
    match header {
        crate::page::request::SecretHeader::Value {
            prefix: None,
            placeholder,
        } => !placeholder.is_empty(),
        crate::page::request::SecretHeader::Value {
            prefix: Some(prefix),
            placeholder,
        } => {
            if placeholder.is_empty() {
                return false;
            }
            if prefix.is_empty() {
                return true;
            }
            prefix
                .strip_suffix(' ')
                .is_some_and(|scheme| !scheme.is_empty() && scheme.bytes().all(is_http_token_byte))
        }
        crate::page::request::SecretHeader::Basic { .. } => false,
    }
}

/// The stage a Hook that raised ran at, as `hook_failed` reports it, by
/// the catalog's name (ADR 0104): a crawl's Hooks in code run at the stages
/// whose answer changes the work, and Plugins and Script Hooks also at the
/// observe-only `request_ended`. A Run's lifecycle stage reads as a stage
/// this reader does not know, its name kept.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("open" = true), transform = crate::open_value::known_members)]
#[non_exhaustive]
pub enum ReportedHookStage {
    /// Before each fetch of a request, its retries included.
    BeforeRequest,
    /// After the request's final response, redirects followed.
    AfterResponse,
    /// Before a navigation to the request's URL, on the tiers that
    /// navigate.
    BeforeNavigation,
    /// After that navigation.
    AfterNavigation,
    /// Just before the handler, with its page, on every tier.
    PageReady,
    /// Before each Record the attempt staged commits.
    BeforeRecordCommit,
    /// Once a crawl request ended, with its outcome; observe-only.
    RequestEnded,
    /// A stage this reader does not know, such as a lifecycle stage or a
    /// newer engine's, kept as received (ADR 0079).
    #[serde(untagged)]
    #[schemars(skip)]
    Unknown(UnknownValue),
}

impl ReportedHookStage {
    /// Its name in the catalog and on the wire.
    pub const fn as_str(&self) -> &str {
        match self {
            Self::BeforeRequest => "before_request",
            Self::AfterResponse => "after_response",
            Self::BeforeNavigation => "before_navigation",
            Self::AfterNavigation => "after_navigation",
            Self::PageReady => "page_ready",
            Self::BeforeRecordCommit => "before_record_commit",
            Self::RequestEnded => "request_ended",
            Self::Unknown(stage) => stage.as_str(),
        }
    }
}

/// What `hook_failed` details: the Hook, and the exception as
/// `handler_failed`'s details name a handler's (ADR 0079's notes of
/// 2026-10-24 and 2026-10-27).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HookFailedDetails {
    /// The stage the Hook ran at.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub stage: ReportedHookStage,
    /// The Hook that raised.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub hook: String,
    /// The request's Label, or none at a lifecycle stage, which has no
    /// request, and outside a crawl.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub label: Option<String>,
    /// The exception's type name: `BoxError` or `panic` from Rust (ADR
    /// 0109).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub exception_type: String,
    /// The exception's message.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub exception_message: String,
    /// The frames of the program's code, as one text; empty from Rust.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub exception_stack: String,
    /// The Goodfetch code raised inside the Hook, such as
    /// `header_forbidden`, or none for the program's own exception.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub wrapped_code: Option<String>,
}

/// The Error codes of Hooks shared by Collie and Foxhound, and Collie's Hook
/// stages (ADRs 0033, 0088 and 0104).
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[],
    events: &[],
    handler_requests: &[],
    error_codes: &[HEADER_FORBIDDEN, HOOK_DUPLICATE, HOOK_FAILED],
    plugin_kinds: &[],
    metrics: &[],
    settings: &[],
    hook_stages: &[
        HookStage {
            name: "before_navigation",
            description: "Before a main-frame navigation is sent.",
            arrived_in: ARRIVED_IN,
        },
        HookStage {
            name: "after_navigation",
            description: "Once a navigation's response arrived, before the engine's own page work.",
            arrived_in: ARRIVED_IN,
        },
        HookStage {
            name: "page_ready",
            description: "At a navigation's `load`.",
            arrived_in: ARRIVED_IN,
        },
        HookStage {
            name: "run_started",
            description: "Once a Run started; observe-only.",
            arrived_in: ARRIVED_IN,
        },
        HookStage {
            name: "checkpoint_taken",
            description: "Once a Checkpoint was taken; observe-only.",
            arrived_in: ARRIVED_IN,
        },
        HookStage {
            name: "run_migrated",
            description: "Once a Run moved to another Group member; observe-only.",
            arrived_in: ARRIVED_IN,
        },
        HookStage {
            name: "limit_reached",
            description: "Once a Limit was reached; observe-only.",
            arrived_in: ARRIVED_IN,
        },
        HookStage {
            name: "run_ended",
            description: "Once a Run ended; observe-only.",
            arrived_in: ARRIVED_IN,
        },
    ],
    shared_type_values: &[],
};

#[cfg(test)]
mod tests;
