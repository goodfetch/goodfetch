//! Canonical Hook header/URL validation, stage-ending classification, and RPC
//! error/timeout mapping shared between live attempt Hooks (`hook_call`) and
//! single-attempt `crawl.run_hook` (`hook_call::single`) (ADRs 0021, 0033,
//! 0093, and 0104).

use std::collections::BTreeMap;

use goodfetch_engine::client::ClientRequestError;
use goodfetch_engine::{CallError, hostile_input};
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::crawl::{HANDLER_FAILED, RETRY_REQUESTED};
use goodfetch_protocol::foxhound::hook::{
    CrawlHookDeclaration, CrawlHookEnding, CrawlHookHandled, CrawlHookStage,
    is_allowed_crawl_secret_header,
};
use goodfetch_protocol::hook::{
    HEADER_FORBIDDEN, HOOK_FAILED, HeaderForbiddenDetails, HookFailedDetails,
    is_forbidden_request_header, is_http_token,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::request::SecretHeader;
use goodfetch_protocol::page::{BLOCKED, PageResponse};
use serde_json::{Map, Value};

use super::super::{Answer, failed};
use crate::delivery::failure::AttemptFailure;

pub(super) type UnprotectedHeaderChanges = (
    Option<BTreeMap<String, Option<String>>>,
    Option<BTreeMap<String, SecretHeader>>,
);

/// Parses and scheme-checks a `before_request` Hook's rewritten URL under the
/// canonical Crawl rule (ADRs 0093 and 0104).
pub(super) fn parse_rewritten_url(
    hook: &CrawlHookDeclaration,
    label: &str,
    raw: &str,
) -> Result<goodfetch_frontier::Url, Box<AttemptFailure>> {
    let Ok(parsed) = goodfetch_frontier::Url::parse(raw) else {
        return Err(Box::new(invalid_hook_change_failure(
            hook,
            label,
            &format!("The rewritten URL `{raw}` is not a valid absolute URL."),
        )));
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(Box::new(invalid_hook_change_failure(
            hook,
            label,
            &format!(
                "The rewritten URL `{raw}` uses scheme `{}`, which a crawl cannot fetch.",
                parsed.scheme()
            ),
        )));
    }
    Ok(parsed)
}

fn is_claimed_header(claimed: &[String], name: &str) -> bool {
    claimed
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(name))
}

pub(super) fn apply_before_request_headers(
    hook: &CrawlHookDeclaration,
    label: &str,
    handled: CrawlHookHandled,
    plain_headers: &mut BTreeMap<String, String>,
    secret_headers: &mut BTreeMap<String, SecretHeader>,
) -> Result<UnprotectedHeaderChanges, Answer> {
    let claimed_before: Vec<String> = secret_headers.keys().cloned().collect();
    let mut plain_added_by_hook: Vec<String> = Vec::new();
    let mut kept_plain: BTreeMap<String, Option<String>> = BTreeMap::new();
    if let Some(returned) = handled.headers {
        for (name, value) in returned {
            check_hook_header_name(&name)?;
            if is_forbidden_request_header(&name) {
                return Err(forbidden_header_in_hook(hook, label, &name));
            }
            if is_claimed_header(&claimed_before, &name) {
                continue;
            }
            kept_plain.insert(name.clone(), value.clone());
            match value {
                Some(value) => {
                    hostile_input::check_header_value(&name, &value)
                        .map_err(|invalid| failed(&invalid.error()))?;
                    plain_added_by_hook.push(name.clone());
                    plain_headers.retain(|existing, _| !existing.eq_ignore_ascii_case(&name));
                    plain_headers.insert(name, value);
                }
                None => {
                    plain_headers.retain(|existing, _| !existing.eq_ignore_ascii_case(&name));
                }
            }
        }
    }
    let mut kept_secret: BTreeMap<String, SecretHeader> = BTreeMap::new();
    if let Some(returned) = handled.secret_headers {
        let mut added_by_hook: Vec<String> = Vec::new();
        for (name, secret_header) in returned {
            check_hook_header_name(&name)?;
            if !is_allowed_crawl_secret_header(&name, &secret_header) {
                return Err(forbidden_header_in_hook(hook, label, &name));
            }
            if is_claimed_header(&added_by_hook, &name) {
                return Err(failed(&CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("the header `{name}` is named twice in `secret_headers`"),
                )));
            }
            if is_claimed_header(&plain_added_by_hook, &name) {
                return Err(failed(&CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!(
                        "the header `{name}` cannot appear in both `headers` and `secret_headers`"
                    ),
                )));
            }
            check_secret_header_parts(&name, &secret_header)?;
            if is_claimed_header(&claimed_before, &name) {
                continue;
            }
            added_by_hook.push(name.clone());
            kept_secret.insert(name.clone(), secret_header.clone());
            plain_headers.retain(|existing, _| !existing.eq_ignore_ascii_case(&name));
            secret_headers.insert(name, secret_header);
        }
    }
    Ok((
        (!kept_plain.is_empty()).then_some(kept_plain),
        (!kept_secret.is_empty()).then_some(kept_secret),
    ))
}

fn check_hook_header_name(name: &str) -> Result<(), Answer> {
    hostile_input::check_header_value(name, name).map_err(|invalid| failed(&invalid.error()))?;
    if !is_http_token(name) {
        return Err(failed(&CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("The header name `{name}` is not a valid HTTP header token."),
        )));
    }
    Ok(())
}

fn check_secret_header_parts(name: &str, header: &SecretHeader) -> Result<(), Answer> {
    match header {
        SecretHeader::Value {
            prefix: Some(prefix),
            ..
        } => {
            hostile_input::check_header_value(name, prefix)
                .map_err(|invalid| failed(&invalid.error()))?;
        }
        SecretHeader::Basic { username, .. } => {
            hostile_input::check_header_value(name, username)
                .map_err(|invalid| failed(&invalid.error()))?;
        }
        SecretHeader::Value { prefix: None, .. } => {}
    }
    Ok(())
}

/// Wraps `header_forbidden` in `hook_failed` for a `before_request` Hook that
/// returned a forbidden header (ADRs 0033 and 0104).
fn forbidden_header_in_hook(hook: &CrawlHookDeclaration, label: &str, name: &str) -> Answer {
    let error = CallError::new(
        &HEADER_FORBIDDEN,
        format!(
            "The header `{name}` is forbidden on a crawl request: remove it and use the engine's session, proxy or method APIs instead."
        ),
        &HeaderForbiddenDetails {
            name: name.to_owned(),
        },
    );
    let empty = Map::new();
    Answer::failed(raised(
        &hook.stage,
        (&hook.name, label),
        (error.code().to_owned(), error.retryable()),
        error.message(),
        error.details().unwrap_or(&empty),
    ))
}

/// Validates and applies a `before_request` Hook's returned plain and secret
/// headers using the canonical crawl rule (ADR 0104), returning the
/// unprotected header deltas or an [`AttemptFailure`] on forbidden or
/// malformed headers.
pub(super) fn validate_before_request_headers(
    hook: &CrawlHookDeclaration,
    label: &str,
    handled: CrawlHookHandled,
    plain_headers: &mut BTreeMap<String, String>,
    secret_headers: &mut BTreeMap<String, SecretHeader>,
) -> Result<UnprotectedHeaderChanges, Box<AttemptFailure>> {
    match apply_before_request_headers(hook, label, handled, plain_headers, secret_headers) {
        Ok(deltas) => Ok(deltas),
        Err(Answer::Failed(failure)) => Err(failure),
        Err(_) => Err(Box::new(invalid_hook_change_failure(
            hook,
            label,
            "Invalid header change from `before_request` Hook.",
        ))),
    }
}

/// Valid stage-specific Hook ending after canonical `(stage, ending)` validation.
pub(in super::super) enum StageEnding {
    Skip {
        message: String,
    },
    Block {
        cause: BlockCause,
        message: Option<String>,
    },
    Retry {
        message: String,
    },
    Drop {
        reason: String,
    },
    Reject {
        reason: String,
    },
}

/// Canonical `(stage, ending)` validation shared across live attempt Hooks and
/// single-attempt `crawl.run_hook` (ADR 0104).
pub(in super::super) fn classify_stage_ending(
    hook: &CrawlHookDeclaration,
    label: &str,
    ending: CrawlHookEnding,
) -> Result<StageEnding, Box<AttemptFailure>> {
    match (&hook.stage, ending) {
        (CrawlHookStage::BeforeRequest, CrawlHookEnding::Skip { message }) => {
            Ok(StageEnding::Skip { message })
        }
        (CrawlHookStage::AfterResponse, CrawlHookEnding::Block { cause, message }) => {
            Ok(StageEnding::Block { cause, message })
        }
        (CrawlHookStage::AfterResponse, CrawlHookEnding::Retry { message }) => {
            Ok(StageEnding::Retry { message })
        }
        (CrawlHookStage::BeforeRecordCommit, CrawlHookEnding::Drop { reason }) => {
            Ok(StageEnding::Drop { reason })
        }
        (CrawlHookStage::BeforeRecordCommit, CrawlHookEnding::Reject { reason }) => {
            Ok(StageEnding::Reject { reason })
        }
        (_, other) => Err(Box::new(unexpected_ending_failure(hook, label, &other))),
    }
}

/// Wraps an invalid Hook change message as `hook_failed` [`AttemptFailure`].
fn invalid_hook_change_failure(
    hook: &CrawlHookDeclaration,
    label: &str,
    message: &str,
) -> AttemptFailure {
    let empty = Map::new();
    raised(
        &hook.stage,
        (&hook.name, label),
        ("invalid_params".to_owned(), false),
        message,
        &empty,
    )
}

/// Wraps a wrong-stage Hook ending call as `hook_failed` [`AttemptFailure`].
fn unexpected_ending_failure(
    hook: &CrawlHookDeclaration,
    label: &str,
    ending: &CrawlHookEnding,
) -> AttemptFailure {
    let kind = match ending {
        CrawlHookEnding::Skip { .. } => "skip",
        CrawlHookEnding::Block { .. } => "block",
        CrawlHookEnding::Retry { .. } => "retry",
        CrawlHookEnding::Drop { .. } => "drop",
        CrawlHookEnding::Reject { .. } => "reject",
    };
    invalid_hook_change_failure(
        hook,
        label,
        &format!(
            "The `{}` Hook `{}` cannot end with `{kind}`.",
            hook.stage.as_str(),
            hook.name
        ),
    )
}

/// Wraps a wrong-stage ending call in `hook_failed`.
pub(super) fn unexpected_ending_in_hook(
    hook: &CrawlHookDeclaration,
    label: &str,
    ending: &CrawlHookEnding,
) -> Answer {
    Answer::failed(unexpected_ending_failure(hook, label, ending))
}

/// Builds the `blocked` [`AttemptFailure`] of an `after_response` Hook's
/// `block(cause, message?)` call (ADRs 0021 and 0104).
pub(super) fn blocked_in_hook(
    cause: &BlockCause,
    message: Option<String>,
    response: Option<&PageResponse>,
    url: &str,
) -> AttemptFailure {
    let mut details = Map::new();
    details.insert(
        "cause".to_owned(),
        serde_json::to_value(cause).unwrap_or_else(|_| Value::String(cause.as_str().to_owned())),
    );
    details.insert(
        "url".to_owned(),
        Value::String(response.map_or_else(|| url.to_owned(), |resp| resp.url.clone())),
    );
    if let Some(resp) = response {
        details.insert("status".to_owned(), Value::from(resp.status));
    }
    details.insert("retry_after".to_owned(), Value::Null);
    let message = message.unwrap_or_else(|| {
        format!(
            "An `after_response` Hook marked the response blocked (`{}`).",
            cause.as_str()
        )
    });
    AttemptFailure::entered(BLOCKED.name.to_owned(), false, message, details)
}

/// Builds the `retry_requested` [`AttemptFailure`] of an `after_response`
/// Hook's `retry(message)` call (ADRs 0093 and 0104).
pub(super) fn retry_in_hook(message: &str) -> AttemptFailure {
    let mut details = Map::new();
    details.insert("message".to_owned(), Value::String(message.to_owned()));
    AttemptFailure::entered(
        RETRY_REQUESTED.name.to_owned(),
        RETRY_REQUESTED.retryable,
        format!("An `after_response` Hook asked to retry its attempt: {message}"),
        details,
    )
}

/// Canonical classification of a `crawl_hook.handle` RPC error shared by live
/// attempt Hooks and single-attempt `crawl.run_hook`.
pub(super) enum HookRpcError {
    Failed(AttemptFailure),
    Transport(ClientRequestError),
}

pub(super) fn classify_rpc_error(
    stage: &CrawlHookStage,
    hook_and_label: (&str, &str),
    error: ClientRequestError,
) -> HookRpcError {
    match error {
        ClientRequestError::Failed {
            code,
            retryable,
            message,
            details,
        } => HookRpcError::Failed(raised(
            stage,
            hook_and_label,
            (code, retryable),
            &message,
            &details,
        )),
        ClientRequestError::Malformed(message) => HookRpcError::Failed(raised(
            stage,
            hook_and_label,
            (HOOK_FAILED.name.to_owned(), true),
            &message,
            &Map::new(),
        )),
        other @ ClientRequestError::Gone => HookRpcError::Transport(other),
    }
}

/// Converts a `Deadline::within` timeout error into its canonical
/// [`AttemptFailure`].
pub(super) fn deadline_exceeded_failure(exceeded: &CallError) -> AttemptFailure {
    AttemptFailure::entered(
        exceeded.code().to_owned(),
        exceeded.retryable(),
        exceeded.message().to_owned(),
        exceeded.details().cloned().unwrap_or_default(),
    )
}

/// The `hook_failed` of the Hook `hook` at `stage` on a request of
/// `label`, whose call failed with `code`, retryable or not, `message` and
/// `details`. The program's own exception, a `hook_failed` or a
/// `handler_failed` as an SDK answers it, keeps what its details say of the
/// exception and the code it wraps, if any; any other code is the code the
/// Hook raised, wrapped, and retried as its own flag says.
pub(super) fn raised(
    stage: &CrawlHookStage,
    (hook, label): (&str, &str),
    (code, retryable): (String, bool),
    message: &str,
    details: &Map<String, Value>,
) -> AttemptFailure {
    let text = |name: &str| details.get(name).and_then(Value::as_str).map(str::to_owned);
    let own = code == HOOK_FAILED.name || code == HANDLER_FAILED.name;
    let exception_message = text("exception_message").unwrap_or_else(|| message.to_owned());
    let exception_type = text("exception_type").unwrap_or_else(|| {
        if own {
            "Error".to_owned()
        } else {
            code.clone()
        }
    });
    let wrapped_code = if own {
        text("wrapped_code").filter(|_| code == HOOK_FAILED.name)
    } else {
        Some(code)
    };
    let retryable = match wrapped_code.as_deref() {
        Some(wrapped) => goodfetch_protocol::entries::error_code(wrapped)
            .map_or(retryable, |definition| definition.retryable),
        None => retryable,
    };
    let message = format!(
        "The `{}` Hook `{hook}` failed with {exception_type}: {exception_message}",
        stage.as_str()
    );
    let failed = HookFailedDetails {
        stage: stage.into(),
        hook: hook.to_owned(),
        label: Some(label.to_owned()),
        exception_type,
        exception_message,
        exception_stack: text("exception_stack").unwrap_or_default(),
        wrapped_code,
    };
    let Ok(Value::Object(details)) = serde_json::to_value(&failed) else {
        unreachable!("invariant: `hook_failed`'s details write as an object")
    };
    AttemptFailure::entered(HOOK_FAILED.name.to_owned(), retryable, message, details)
}
