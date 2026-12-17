//! What an attempt's ending tells its domain's Politeness (ADRs 0021,
//! 0086 and 0118): the backoff, the 429's halving and the time a
//! `Retry-After` asked for, and the requests a site's time holds further
//! away than the Run waits, which end `failed` unsent.

use std::time::{Duration, SystemTime};

use goodfetch_engine::admission::{Admission, Admitted, Ended};
use goodfetch_engine::retry_after::{self, RetryAfter};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::runs::outcome::record_outcome;
use goodfetch_fetch_tier::CutResponseHead;
use goodfetch_frontier::backoff_classes::{Class, Met, class};
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::crawl::RESPONSE_UNAVAILABLE;
use tokio::time::Instant;

use super::attempt::Answer;
use super::document_answer::{self, Document};
use super::failure::{Why, unsent};
use crate::run_state::{Ran, RunState, StateError};
use crate::work_items::Changed;

/// What an attempt's ending says of its domain (ADRs 0021, 0053, 0086 and
/// 0118; the `backoff_classes` rule): what its handler's failure says
/// ([`failure_ending`]), else what the site's answer to the request's own
/// document, `document`, says, the engine having fetched it on any tier,
/// whatever the handler made of the page: a 429 halves the domain's
/// concurrency and backs it off, a 502, 503 or 504 backs it off, each
/// until the time its `Retry-After` names when that is later, and a 500 or
/// any other status says nothing. An answer the Run's proxy gave itself
/// (`document.forwarded`: an `http:` hop actually forwarded by an HTTP or
/// HTTPS proxy, never a `proxy.bypass` or direct hop) backs no domain off:
/// its limits are the proxy's (ADR 0053). Times are read at `wall` when
/// the monotonic clock read `now`.
pub(super) fn domain_ending(
    answer: &Answer,
    document: Option<&Document>,
    now: Instant,
    wall: SystemTime,
    asked: SystemTime,
) -> Ended {
    match failure_ending(answer, now, wall, asked) {
        Ended::Done => {
            document.map_or(Ended::Done, |document| document_ending(document, now, wall))
        }
        ended => ended,
    }
}

/// What an attempt's failure says of its domain: a fetch that failed
/// because the site refused or timed out the connection, or reset it with
/// HTTP/2's `ENHANCE_YOUR_CALM` (`navigation_failed` naming that network
/// error), and a handler's failure that says the site did not answer in
/// time (a `deadline_exceeded` whose `limit` is the response's first byte
/// or the navigation), back the domain off (ADRs 0086 and 0118); one that
/// says the site refused for too many requests (`blocked` for a
/// `rate_limit`, a 429) halves its concurrency (ADR 0021); one that says
/// the site was failing for now (`response_unavailable` for a 502, 503 or
/// 504) backs it off (ADR 0086). The time a failure's `retry_after` names
/// holds the domain until then (ADR 0118). A proxy's own refusal backs no
/// domain off.
fn failure_ending(answer: &Answer, now: Instant, wall: SystemTime, asked_at: SystemTime) -> Ended {
    let failure = match answer {
        Answer::Failed(failure) => failure,
        // robots.txt is the whole origin's file: one that answers 429 or
        // 5xx, or no answer, backs off the domain as a 503 does (ADR 0086).
        // A hop's on another domain key says nothing of this request's.
        Answer::RobotsTxtUnreachable(_) => return Ended::BackOff(None),
        _ => return Ended::Done,
    };
    let asked = || failure.retry_after().map(|asked| at(asked, now, wall));
    match failure.why() {
        Why::Blocked(BlockCause::RateLimit) => Ended::TooManyRequests(asked()),
        Why::Unavailable(Some(status)) if class(site_response(*status)) == Class::BackOff => {
            Ended::BackOff(asked())
        }
        Why::Unreachable | Why::TimedOut => Ended::BackOff(None),
        Why::Other => failure.cut_head().map_or(Ended::Done, |head| {
            cut_head_ending(head, now, wall, asked_at)
        }),
        Why::Blocked(_)
        | Why::Unavailable(_)
        | Why::PageCheckFailed { .. }
        | Why::LoggedOut
        | Why::Proxy
        | Why::Handler
        | Why::Hook
        | Why::OutcomeNotWritten
        | Why::Panicked => Ended::Done,
    }
}

/// What a cut 429/502/503/504 response head asks of its answering domain,
/// keeping trusted site backoff and `Retry-After` while ignoring proxy
/// refusals (ADR 0118; #4851).
fn cut_head_ending(
    head: &CutResponseHead,
    now: Instant,
    wall: SystemTime,
    asked: SystemTime,
) -> Ended {
    let met_class = class(Met::Response {
        status: head.status,
        proxy_status: head.proxy_status.as_deref(),
        forwarded: head.forwarded,
    });
    let until = || {
        head.retry_after.as_deref().and_then(|value| {
            match retry_after::read(value, head.date.as_deref(), asked) {
                RetryAfter::Until(until) => Some(at(until, now, wall)),
                RetryAfter::NoWait | RetryAfter::Unparsable => None,
            }
        })
    };
    match met_class {
        Class::TooManyRequests => Ended::TooManyRequests(until()),
        Class::BackOff => Ended::BackOff(until()),
        Class::Done | Class::ProxyRefusal => Ended::Done,
    }
}

/// The site's own response of `status`, as the backoff classes read it.
fn site_response(status: u16) -> Met<'static> {
    Met::Response {
        status,
        proxy_status: None,
        forwarded: false,
    }
}

/// What the answer `document` to a request's own document says of its
/// domain, by the backoff classes, with the time its `Retry-After` names,
/// measured against its own `Date` when it has one (ADR 0118).
fn document_ending(document: &Document, now: Instant, wall: SystemTime) -> Ended {
    let asked = document_answer::asked(&document.response, document.forwarded, wall);
    let until = || match asked.retry_after? {
        (_, RetryAfter::Until(until)) => Some(at(until, now, wall)),
        (_, RetryAfter::NoWait | RetryAfter::Unparsable) => None,
    };
    match asked.class {
        Class::TooManyRequests => Ended::TooManyRequests(until()),
        Class::BackOff => Ended::BackOff(until()),
        Class::Done | Class::ProxyRefusal => Ended::Done,
    }
}

/// The monotonic moment of the wall time `until`, the monotonic clock
/// reading `now` at the wall time `wall`.
fn at(until: SystemTime, now: Instant, wall: SystemTime) -> Instant {
    retry_after::saturating_add_instant(now, until.duration_since(wall).unwrap_or_default())
}

/// The time the `retry_after` of the handler's failure `answer` names when
/// it is further away than the Run waits, `longest_wait`, from `asked`, the
/// moment the site asked: when its handler request went out, never when
/// the failure arrived, so the time the handler and the engine took to
/// report it never shortens the site's wait (ADR 0118). Only domain-wide
/// backoff classes (`rate_limit` 429 and 502/503/504 `response_unavailable`)
/// hold the domain; a redirect chain's long 3xx wait stays local to that
/// chain (ADR 0118; Spec #4754). `None` for any other answer, and when the
/// Run waits for nothing.
pub(super) fn held_past_bound(
    answer: &Answer,
    asked: SystemTime,
    longest_wait: Option<Duration>,
) -> Option<SystemTime> {
    let longest_wait = longest_wait?;
    let Answer::Failed(failure) = answer else {
        return None;
    };
    if let Some(head) = failure.cut_head() {
        let met_class = class(Met::Response {
            status: head.status,
            proxy_status: head.proxy_status.as_deref(),
            forwarded: head.forwarded,
        });
        if matches!(met_class, Class::TooManyRequests | Class::BackOff)
            && let Some(value) = head.retry_after.as_deref()
            && let RetryAfter::Until(until) = retry_after::read(value, head.date.as_deref(), asked)
            && until
                .duration_since(asked)
                .is_ok_and(|wait| wait > longest_wait)
        {
            return Some(until);
        }
        return None;
    }
    let holds_domain = match failure.why() {
        Why::Blocked(BlockCause::RateLimit) => true,
        Why::Unavailable(Some(status)) => class(site_response(*status)) == Class::BackOff,
        _ => false,
    };
    if !holds_domain {
        return None;
    }
    failure.retry_after().filter(|until| {
        until
            .duration_since(asked)
            .is_ok_and(|wait| wait > longest_wait)
    })
}

/// Ends `failed` with `response_unavailable` each request admitted while
/// its domain's site asked for a time further away than the Run waits, with
/// no handler request sent: its status `null`, that time as `retry_after`
/// and a `fix` naming `politeness.retry_after.max` (ADR 0118). Its attempt
/// counts, so `run.failed_requests` lists it and `run.retry_failed`
/// re-admits it. Answers what ending them changed of the crawl's requests
/// by state, with the commits acknowledged when its job ran.
pub(super) async fn end_unsent(
    run: &RunIdentity,
    state: &RunState,
    admission: &mut Admission,
    refused: Vec<(Admitted, SystemTime)>,
) -> Result<Ran<Changed>, StateError> {
    let unsent = refused
        .iter()
        .map(|(admitted, until)| (admitted.id.clone(), unsent(*until)))
        .collect();
    let ended = state.end_unsent(unsent, run.point_in_time()).await?;
    let now = run.clock().now();
    for (admitted, _) in refused {
        record_outcome(run, RESPONSE_UNAVAILABLE.name);
        admission
            .ended(&admitted.id, &admitted.key, None, now, Ended::Done)
            .await;
    }
    Ok(ended)
}

#[cfg(test)]
mod tests;
