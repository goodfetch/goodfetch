//! A document that stops before handler dispatch has no staged actions.
//! The caller still reports an attempt unless setup or cancellation prevented
//! the call itself (ADR 0105).

use std::collections::BTreeMap;

use goodfetch_engine::CallError;
use goodfetch_fetch_tier::{BrowserStop, Stop};
use goodfetch_protocol::browser_cache::ARTIFACT_UNAVAILABLE_OFFLINE;
use goodfetch_protocol::connection::{CALL_CANCELLED, CLOSED};
use goodfetch_protocol::egress::EGRESS_REFUSED;
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::foxhound::run_handler::{AttemptEnd, CrawlRunHandlerResult};
use goodfetch_protocol::run::{RECORDING_INVALID, RESPONSE_NOT_RECORDED, RunUsage};

use super::classify_attempt_error;
use crate::ephemeral::attempt_end_error;

/// A refusal recorded by the navigation gate explains why the browser failed.
/// The later browser error is only authoritative when the gate did not stop it.
pub(super) fn browser_error(
    recorded: &BrowserStop,
    error: CallError,
) -> Result<CrawlRunHandlerResult, CallError> {
    if let Some(stop) = recorded.take() {
        return Ok(stopped(FetchTier::Browser, stop));
    }

    let code = error.code();
    let ended = if code == EGRESS_REFUSED.name {
        AttemptEnd::Skipped {
            reason: SkipReason::DomainPolicy,
            message: Some(error.message().to_owned()),
        }
    } else if error.details().is_none()
        || code == RESPONSE_NOT_RECORDED.name
        || code == ARTIFACT_UNAVAILABLE_OFFLINE.name
        || code == RECORDING_INVALID.name
        || code == CALL_CANCELLED.name
        || code == CLOSED.name
    {
        return Err(error);
    } else {
        classify_attempt_error(attempt_end_error(&error))
    };
    Ok(unstaged(FetchTier::Browser, ended))
}

pub(super) fn stopped(tier: FetchTier, stop: Stop) -> CrawlRunHandlerResult {
    let ended = match stop {
        Stop::Failed(failure) => AttemptEnd::Failed {
            error: attempt_end_error(&failure.into_error()),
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
    };
    unstaged(tier, ended)
}

fn unstaged(tier: FetchTier, ended: AttemptEnd) -> CrawlRunHandlerResult {
    CrawlRunHandlerResult {
        ended,
        tier,
        records: BTreeMap::new(),
        enqueued: Vec::new(),
        seeds: Vec::new(),
        key_value_writes: Vec::new(),
        effects: Vec::new(),
        usage: RunUsage::default(),
    }
}
