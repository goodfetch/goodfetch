//! Answer, stop, and error classification for single-attempt
//! `crawl.run_handler` execution (ADRs 0079 and 0105).

use goodfetch_engine::CallError;
use goodfetch_engine::client::ClientRequestError;
use goodfetch_fetch_tier::Stop;
use goodfetch_protocol::browser_cache::ARTIFACT_UNAVAILABLE_OFFLINE;
use goodfetch_protocol::connection::{CALL_CANCELLED, CLOSED};
use goodfetch_protocol::egress::EGRESS_REFUSED;
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::crawl::{CrawlRequestHandled, HANDLER_FAILED, RETRY_REQUESTED};
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::foxhound::run_handler::{AttemptEnd, AttemptEndError};
use goodfetch_protocol::page::SITE_PREFERENCES_REFUSED;
use goodfetch_protocol::run::{RECORDING_INVALID, RESPONSE_NOT_RECORDED};
use serde_json::{Map, Value};

use super::super::super::failure::{AttemptFailure, reported_block};
use super::super::{Answer, failed};

pub(super) fn judged_failure_to_attempt_end(error: &CallError) -> AttemptEnd {
    match failed(error) {
        Answer::Failed(failure) => classify_attempt_error((*failure).into()),
        Answer::Refused(reason) => AttemptEnd::Skipped {
            reason,
            message: None,
        },
        Answer::HookSkipped(message) => AttemptEnd::Skipped {
            reason: SkipReason::Hook,
            message: Some(message),
        },
        Answer::RobotsTxtUnreachable(message) | Answer::HopsRobotsTxtUnreachable(message) => {
            AttemptEnd::Skipped {
                reason: SkipReason::RobotsTxt,
                message: Some(message),
            }
        }
        Answer::Handled(_)
        | Answer::SourceRead(_)
        | Answer::Unchanged
        | Answer::Gone
        | Answer::LeaseEnded
        | Answer::ClientGone
        | Answer::Released => classify_attempt_error(call_error_to_attempt_end_error(error)),
    }
}

pub(super) fn classify_attempt_error(error: AttemptEndError) -> AttemptEnd {
    if let Some(block) = reported_block(&error.code, &error.details) {
        return AttemptEnd::Blocked {
            cause: block.cause.unwrap_or(BlockCause::Challenge),
        };
    }
    if error.code == SITE_PREFERENCES_REFUSED.name {
        let reason = match error.details.get("by").and_then(Value::as_str) {
            Some("robots_txt") => SkipReason::RobotsTxt,
            _ => SkipReason::UseSignals,
        };
        return AttemptEnd::Skipped {
            reason,
            message: Some(error.message),
        };
    }
    AttemptEnd::Failed { error }
}

pub(super) fn classify_handler_answer(
    answer: Result<CrawlRequestHandled, ClientRequestError>,
    escalated: Option<&'static str>,
) -> AttemptEnd {
    match answer {
        Ok(CrawlRequestHandled { skipped: None, .. }) => {
            if let Some(call) = escalated {
                AttemptEnd::Escalated {
                    call: short_call_name(call),
                }
            } else {
                AttemptEnd::Returned
            }
        }
        Ok(CrawlRequestHandled {
            skipped: Some(skip),
            ..
        }) => AttemptEnd::Skipped {
            reason: SkipReason::Handler,
            message: Some(skip.message),
        },
        Err(ClientRequestError::Failed {
            code,
            retryable,
            message,
            details,
        }) => {
            if let Some(call) = escalated {
                return AttemptEnd::Escalated {
                    call: short_call_name(call),
                };
            }
            if code == RETRY_REQUESTED.name {
                let handler_message = details
                    .get("message")
                    .and_then(Value::as_str)
                    .map_or(message, str::to_owned);
                return AttemptEnd::RetryRequested {
                    message: Some(handler_message),
                };
            }
            classify_attempt_error(AttemptEndError {
                code,
                message,
                retryable,
                details,
            })
        }
        Err(error) => {
            let message = match error {
                ClientRequestError::Malformed(message) => message,
                other => other.to_string(),
            };
            AttemptEnd::Failed {
                error: AttemptEndError {
                    code: HANDLER_FAILED.name.to_owned(),
                    message,
                    retryable: false,
                    details: Map::new(),
                },
            }
        }
    }
}

/// Renders an internal operation name like `"page.screenshot"` as `"screenshot"`
/// (ADR 0079 / ADR 0105).
pub(super) fn short_call_name(operation: &str) -> String {
    operation
        .split_once('.')
        .map_or_else(|| operation.to_owned(), |(_, member)| member.to_owned())
}

fn call_error_to_attempt_end_error(error: &CallError) -> AttemptEndError {
    AttemptEndError {
        code: error.code().to_owned(),
        message: error.message().to_owned(),
        retryable: error.retryable(),
        details: error.details().cloned().unwrap_or_default(),
    }
}

pub(super) fn single_stop_end(stop: Stop) -> AttemptEnd {
    match stop {
        Stop::Failed(failure) => AttemptEnd::Failed {
            error: call_error_to_attempt_end_error(&failure.into_error()),
        },
        Stop::Skipped(skip) => AttemptEnd::Skipped {
            reason: skip.reason,
            message: None,
        },
        Stop::RobotsTxtUnreachable { message, .. } => AttemptEnd::Skipped {
            reason: SkipReason::RobotsTxt,
            message: Some(message),
        },
        Stop::NotModified { .. } => AttemptEnd::Returned,
    }
}

impl From<AttemptFailure> for AttemptEndError {
    fn from(failure: AttemptFailure) -> Self {
        Self {
            code: failure.code,
            message: failure.message,
            retryable: failure.retryable,
            details: failure.details,
        }
    }
}

/// Maps a browser-open error on a single-attempt call into [`AttemptEnd`],
/// letting setup and cancellation errors propagate as [`CallError`] (ADR 0105).
pub(super) fn single_browser_error_end(
    recorded: Option<Stop>,
    error: CallError,
) -> Result<AttemptEnd, CallError> {
    if let Some(stop) = recorded {
        return Ok(single_stop_end(stop));
    }

    let code = error.code();
    if code == EGRESS_REFUSED.name {
        return Ok(AttemptEnd::Skipped {
            reason: SkipReason::DomainPolicy,
            message: Some(error.message().to_owned()),
        });
    }
    if error.details().is_none()
        || code == RESPONSE_NOT_RECORDED.name
        || code == ARTIFACT_UNAVAILABLE_OFFLINE.name
        || code == RECORDING_INVALID.name
        || code == CALL_CANCELLED.name
        || code == CLOSED.name
    {
        return Err(error);
    }
    Ok(classify_attempt_error(call_error_to_attempt_end_error(
        &error,
    )))
}
