//! The Permit of a request whose crawl runs a before-request Hook, taken
//! once those Hooks returned (#2905; the owner's decision of 2026-11-07 on
//! #1546): the attempt holds its lease while its Hooks run, then asks its
//! Run state for its domain's Permit, a second round trip a crawl with no
//! such Hook never makes, and sends nothing before it is granted.

use std::sync::Arc;

use goodfetch_engine::admission::{PermitAnswer, Wakes};
use goodfetch_engine::lease::PermitWait;
use goodfetch_fetch_tier::HandOver;
use goodfetch_protocol::foxhound::crawl::RESPONSE_UNAVAILABLE;
use goodfetch_protocol::foxhound::progress::DOMAIN_DELAY;
use goodfetch_protocol::foxhound::settings::POLITENESS_DOMAIN_DELAY;
use goodfetch_protocol::governor::WorkKind;

use super::super::failure::unsent;
use super::{Answer, AttemptFailure};
use crate::crawl_run::CrawlRun;
use crate::lease::WorkItemLease;
use crate::run_state::Asking;
use crate::work_items::Leased;

/// Attempt fields needed to ask for a Politeness Permit or re-acquire a
/// `WorkKind::Http` governor admission.
#[derive(Clone, Copy)]
pub(super) struct PermitTarget<'a> {
    pub(super) run: &'a CrawlRun,
    pub(super) leased: &'a Leased,
    pub(super) lease: &'a WorkItemLease,
    pub(super) hand_over: &'a Arc<HandOver>,
}

/// Its request's Permit, asked once per attempt by consuming `asking` via
/// `.take()`, when its crawl takes each Permit after the request's
/// before-request Hooks: `None` once granted, its reserved send kept for the
/// request's first send, or when it takes none here; else how the attempt
/// ended meanwhile. While it waits its lease is held as through a navigation
/// gate's permit wait (ADR 0093), and its request shows waiting for a Permit;
/// a Permit another request gives back on its key asks again at once, else it
/// asks again at the time the answer named. A site whose `Retry-After`
/// reaches further than the Run waits fails it unsent (ADR 0118).
pub(super) async fn permitted(
    target: PermitTarget<'_>,
    asking: &mut Option<Asking>,
    rewritten_url: Option<&goodfetch_frontier::ParsedUrl>,
) -> Option<Answer> {
    let asking = asking.take()?;
    // Release any held HTTP governor admission before awaiting Politeness
    // so every task obeys the global lock order (Politeness -> WorkKind::Http).
    let released = target.hand_over.fetch_admission.give_back();
    let (clock, leased, lease) = (target.run.identity().clock(), target.leased, target.lease);
    let effective_url = rewritten_url.map_or(
        leased.crawl_request.url.as_str(),
        goodfetch_frontier::ParsedUrl::as_str,
    );
    let effective_key = if rewritten_url.is_some() {
        target.hand_over.of_run.keys.key(effective_url)
    } else {
        leased.waiting.key.clone()
    };
    let (id, key) = (&leased.waiting.id, &effective_key);
    let mut waiting: Option<PermitWait> = None;
    loop {
        let answer = tokio::select! {
            biased;
            _ = lease.ended() => return Some(Answer::LeaseEnded),
            answer = asking.permit(id.clone(), key.clone()) => answer,
        };
        let (until, wakes) = match answer {
            Ok(PermitAnswer::Granted(send_at)) => {
                target.hand_over.reserved_send.reserve(send_at);
                drop(waiting);
                if released {
                    return reacquire_fetch_admission(target).await;
                }
                return None;
            }
            Ok(PermitAnswer::Refused(until)) => {
                let failure = unsent(until);
                return Some(Answer::failed(AttemptFailure::entered(
                    failure.code,
                    RESPONSE_UNAVAILABLE.retryable,
                    failure.message,
                    failure.details,
                )));
            }
            Ok(PermitAnswer::Wait { until, wakes }) => (until, wakes),
            // The Run state ended: the crawl is closing.
            Err(_) => return Some(Answer::LeaseEnded),
        };
        if waiting.is_none() {
            waiting = Some(target.hand_over.lease.permit_wait_for(
                effective_url,
                DOMAIN_DELAY,
                Some(POLITENESS_DOMAIN_DELAY.name),
            ));
        }
        tokio::select! {
            biased;
            _ = lease.ended() => return Some(Answer::LeaseEnded),
            () = clock.sleep_until(until) => {}
            () = woken(wakes, key) => {}
        }
    }
}

/// Re-acquires a `WorkKind::Http` governor admission after releasing it
/// during `before_request` Hooks or Politeness permit waits, obeying the
/// global Politeness -> `WorkKind::Http` order.
pub(super) async fn reacquire_fetch_admission(target: PermitTarget<'_>) -> Option<Answer> {
    let _waiting = target
        .hand_over
        .lease
        .permit_wait(&target.leased.crawl_request.url);
    let permit = tokio::select! {
        biased;
        _ = target.lease.ended() => return Some(Answer::LeaseEnded),
        permit = target.run.governor().share().admit(WorkKind::Http) => permit,
    };
    target.hand_over.fetch_admission.replace(permit);
    None
}

/// Returns once `wakes` names `key`, or fell behind; never without
/// `wakes`.
async fn woken(wakes: Option<Wakes>, key: &str) {
    let Some(mut wakes) = wakes else {
        return std::future::pending().await;
    };
    while let Some(woke) = wakes.next().await {
        if woke == key {
            return;
        }
    }
}
