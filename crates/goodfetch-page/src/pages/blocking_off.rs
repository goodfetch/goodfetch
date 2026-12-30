//! A page loaded once more with blocking off (ADR 0047), so that a Filter
//! list that breaks a site is caught: a page with no Block cause that fails
//! its Page check while its Session's lists are on, and a challenge whose
//! requests the lists blocked, are loaded once more at once with the lists
//! off, and blocking is learned off for the page's domain only when that
//! load passes: its Page check, or the challenge cleared. The second load
//! answers the call that waited for the navigation; it is neither a Run's
//! retry nor a failure, and Provenance records that blocking was off, why,
//! and whether it was learned off, a load that failed included. The first
//! load's Block cause is the one its navigation judged, and the second's is
//! judged the same way, so no document is read twice for it. A page later
//! loaded on a domain blocking was learned off for is recorded too.

use std::collections::BTreeSet;

use goodfetch_engine::CallError;
use goodfetch_engine::events::Events;
use goodfetch_protocol::page::PageResponse;
use goodfetch_protocol::page::{Navigated, PAGE_CHECK_FAILED, PageId, SessionId, WaitUntil};
use goodfetch_protocol::run::RunWarning;
use goodfetch_protocol::run::warning::FILTER_VENDOR_FLAGGED;
use serde_json::{Value, json};

use super::arrival::{arrived, judging};
use super::blocked::blocked;
use super::{ConsentDeadline, ConsentObserved, Pages};
use crate::blocks::Block;
use crate::cdp::driver::ArrivedDocument;
use crate::interception::{self, ListBlockedRequest, Lists};
use crate::navigation_provenance::NavigationKey;
use crate::page_events::PageEvents;
use crate::page_navigation::{self, Destination, NavigationArrived};
use crate::page_owner::VerdictWait;
use crate::recovery;
use crate::sessions::{OpenPage, PageEvent};
use crate::trace;

/// The Provenance action of a page loaded with blocking off.
const BLOCKING_OFF: &str = "blocking_off";

/// A navigation's first load, judged by its Page check.
pub(super) struct FirstLoad<'a> {
    pub(super) destination: Destination<'a>,
    pub(super) wait_until: WaitUntil,
    /// Its call's own `timeout` param (ADR 0080), which the load again
    /// waits under too.
    #[expect(
        clippy::option_option,
        reason = "the param's three states as the protocol carries them (ADR 0080): absent, `null` or a duration"
    )]
    pub(super) timeout: Option<Option<u64>>,
    /// Its document's response.
    pub(super) response: PageResponse,
    /// Its Page check's verdict.
    pub(super) judged: Result<(), CallError>,
    /// Its document's Block cause, as its navigation judged it.
    pub(super) block: Option<Block>,
    /// Whether the Filter lists blocked a request of its navigation.
    pub(super) touched: bool,
    /// Whether the Consent prompt runner's first pass found a prompt on the
    /// first load's document, with its committed `loaderId` when known.
    pub(super) consent_observed: ConsentObserved,
}

/// The second load's judged document returned by [`Pages::judged_again_opt`].
struct RetriedLoad {
    response: PageResponse,
    loader: Option<String>,
    judged: Result<(), CallError>,
    block: Option<Block>,
    consent_observed: ConsentObserved,
}

/// Navigation destination and wait condition for [`Pages::retry_challenge_without_lists`].
#[derive(Clone, Copy)]
pub(super) struct RetryTarget<'a> {
    pub(super) destination: Destination<'a>,
    pub(super) wait_until: WaitUntil,
}

impl Pages {
    /// Answers the navigation of the page `page_id` whose first load is
    /// `first`: loaded once more with blocking off when blocking may have
    /// broken it, else as its Page check judged it; a document on a domain
    /// blocking was learned off for is recorded in Provenance. Also answers
    /// whether the Consent prompt runner's first pass found a prompt on the
    /// winning load's document.
    pub(super) async fn unless_blocking_broke_it(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        first: FirstLoad<'_>,
        consent_deadline: &ConsentDeadline,
        events: Option<&Events>,
    ) -> Result<(Navigated, ConsentObserved), CallError> {
        let FirstLoad {
            response,
            judged,
            block,
            touched,
            ..
        } = &first;
        let loader_id = match &first.consent_observed {
            ConsentObserved::Detected {
                loader: Some(loader),
            } => loader.clone(),
            _ => page.owner.current_document().map_or_else(
                || PageEvents::loader_of(&response.request_id).to_owned(),
                |(loader, _, _)| loader,
            ),
        };
        let loaded = |domain| Loaded {
            page_id,
            loader_id: &loader_id,
            session: &page.session,
            url: &response.url,
            domain,
        };
        match page.owner.filter_lists_for(&response.url) {
            Lists::On => {
                if let Some(reason) = reason(block.as_ref(), judged, *touched) {
                    return self
                        .again_without_lists(
                            page_id,
                            page,
                            &first,
                            reason,
                            consent_deadline,
                            events,
                        )
                        .await;
                }
            }
            Lists::LearnedOff(domain) => {
                let key = NavigationKey::new(page_id.clone(), loader_id.clone());
                page.run
                    .navigation_provenance
                    .record_filter_list_learned(&key);
                trace::provenance_with(&page.run.trace, || loaded(Some(&domain)).learned()).await;
            }
            Lists::Off => {}
        }
        first.judged?;
        Ok((
            Navigated {
                response: Some(first.response),
            },
            first.consent_observed,
        ))
    }

    /// Loads a challenged page once more with its Filter lists off for the
    /// Challenge ladder's `detected` step (ADR 0047; spec #598/#599, tickets
    /// #1058 and #1065), recording the `blocking_off` Provenance entry,
    /// learning blocking off for the domain only when the retry clears the
    /// challenge and passes the Page check, and flagging the vendor in
    /// Provenance and the Run report (`filter_vendor_flagged`) when it clears.
    #[expect(
        clippy::too_many_arguments,
        reason = "carries page identity, retry target, initial challenge block, blocked requests for vendor flagging, and optional event stream"
    )]
    pub(super) async fn retry_challenge_without_lists(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        target: RetryTarget<'_>,
        first_url: &str,
        block: &Block,
        blocked_requests: &[ListBlockedRequest],
        events: Option<&Events>,
    ) -> Result<ChallengeRetryResult, CallError> {
        let RetryTarget {
            destination,
            wait_until,
        } = target;
        let again = retry_destination(destination);
        let prior_gen = page.owner.document_generation();
        let lists_off = page.owner.suspend_filter_lists();
        let navigated = Self::navigate_again(page, again, wait_until, None).await;
        let consent_deadline = ConsentDeadline::start_action(page);
        let loaded = match navigated {
            Ok(navigated) => {
                self.judged_again_opt(
                    page_id,
                    page,
                    again,
                    navigated,
                    prior_gen,
                    &consent_deadline,
                    events,
                )
                .await
            }
            Err(failure) => Err(failure),
        };
        drop(lists_off);
        let reason = Reason::Challenge(block.clone());
        let passed = match &loaded {
            Ok(Some(retried)) => passed(&retried.judged, retried.block.as_ref()),
            _ => false,
        };
        let retry_loader = match &loaded {
            Ok(Some(retried)) => retried
                .loader
                .clone()
                .unwrap_or_else(|| PageEvents::loader_of(&retried.response.request_id).to_owned()),
            _ => page
                .owner
                .current_document()
                .map(|(loader, _, _)| loader)
                .unwrap_or_default(),
        };
        self.retried(
            page_id,
            page,
            &retry_loader,
            first_url,
            reason,
            blocked_requests,
            passed,
        )
        .await;
        let Some(retried) = loaded? else {
            return Ok(ChallengeRetryResult::NoDocument);
        };
        let RetriedLoad {
            response,
            judged,
            block: retry_block,
            consent_observed,
            ..
        } = *retried;
        if passed {
            return Ok(ChallengeRetryResult::Cleared {
                response,
                consent_observed,
            });
        }
        Self::wait_uncleared_challenge_consent(
            page_id,
            page,
            &retry_loader,
            consent_observed,
            &consent_deadline,
        )
        .await?;
        Ok(ChallengeRetryResult::NotCleared {
            response,
            judged,
            block: retry_block,
        })
    }

    async fn navigate_again(
        page: &OpenPage,
        again: Destination<'_>,
        wait_until: WaitUntil,
        deadline: Option<goodfetch_engine::deadline::Deadline>,
    ) -> Result<NavigationArrived, CallError> {
        let navigated = page
            .life
            .call(
                PageEvent::Goto,
                page_navigation::navigate(
                    &page.owner,
                    page.driver.clone(),
                    again,
                    wait_until,
                    deadline,
                ),
            )
            .await;
        match Self::left_failure(page) {
            Some(failure) => Err(failure),
            None => navigated,
        }
    }

    /// Waits for the Consent prompt runner's verdict on a filter-list challenge
    /// retry that did not clear the challenge and flushes deferred provenance.
    async fn wait_uncleared_challenge_consent(
        page_id: &PageId,
        page: &OpenPage,
        retry_loader: &str,
        consent_observed: ConsentObserved,
        consent_deadline: &ConsentDeadline,
    ) -> Result<(), CallError> {
        let detected_loader = if let ConsentObserved::Detected { loader } = consent_observed {
            page.owner
                .note_consent_detected_in_frame(page.driver.main_frame(), loader.as_deref());
            loader
        } else {
            None
        };
        let waited = tokio::select! {
            biased;
            waited = page.owner.await_consent_verdict_until(
                detected_loader.as_deref(),
                consent_deadline.end(),
                page.clock,
            ) => waited,
            () = page.life.terminal() => VerdictWait::Retired,
        };
        match waited {
            VerdictWait::TimedOut => {
                tracing::debug!(
                    page_id = %page_id.0,
                    "the Consent prompt runner gave no verdict during challenge filter-list retry within the action deadline"
                );
                return Err(consent_deadline.exceeded(page.clock));
            }
            VerdictWait::Retired => {
                page.life.call(PageEvent::Read, async { Ok(()) }).await?;
                recovery::flush_deferred_provenance(&page.run, page_id, Some(retry_loader)).await;
            }
            VerdictWait::Settled => {
                recovery::flush_deferred_provenance(&page.run, page_id, Some(retry_loader)).await;
            }
        }
        Ok(())
    }

    /// The second load's document, `navigated` to `again`, with optional
    /// `events` (for unsent navigations judged on a later call without an
    /// event stream).
    #[expect(
        clippy::too_many_arguments,
        reason = "carries page identity, retry destination, arrived navigation, pre-retry document generation, consent deadline, and optional event stream"
    )]
    async fn judged_again_opt(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        again: Destination<'_>,
        navigated: NavigationArrived,
        prior_gen: u64,
        consent_deadline: &ConsentDeadline,
        events: Option<&Events>,
    ) -> Result<Option<Box<RetriedLoad>>, CallError> {
        let NavigationArrived {
            arrived: landed,
            read_encoding,
        } = navigated;
        let arrived_doc = match events {
            Some(events) => {
                arrived(
                    page.run.identity.id(),
                    page_id,
                    &page.driver,
                    landed,
                    events,
                )
                .await
            }
            None => match landed {
                crate::cdp::driver::Arrived::Document(doc) => doc.map(|doc| *doc),
                crate::cdp::driver::Arrived::Download { .. } => None,
            },
        };
        let Some(ArrivedDocument {
            mut response,
            mut loader,
            committed_response,
            settled_early: _,
        }) = arrived_doc
        else {
            return Ok(None);
        };
        // When an unblocked challenge script triggers `location.replace` or
        // `location.reload`, `Navigation::outcome` reports the initial 403
        // `response` alongside the replacement document's `loader` and
        // `committed_response`. Advance to the committed replacement document
        // before running header/DOM block detection so stale initial headers
        // (e.g. `cf-mitigated: challenge`) never re-fire on a cleared 200 page.
        if let Some(replacement) = committed_response {
            response = replacement;
        } else if page.owner.document_generation() > prior_gen
            && let Some((current_loader, current_response, _)) = page.owner.current_document()
            && current_loader != PageEvents::loader_of(&response.request_id)
        {
            response = current_response;
            loader = Some(current_loader);
        }
        super::record_navigation_observation(
            page,
            loader.as_deref().or_else(|| {
                Some(crate::page_events::PageEvents::loader_of(
                    &response.request_id,
                ))
            }),
        );
        page.owner.mark_document_judged(&response.request_id);
        let judging_ctx = judging(page, page_id, again, self.blocks.as_ref());
        let (block, consent_observed, read) = self
            .detect_navigation_with_deadline(
                page,
                &judging_ctx,
                &mut response,
                loader.as_deref(),
                read_encoding,
                None,
                consent_deadline,
            )
            .await?;
        let judged = recovery::judge_with_read(&judging_ctx, &response, read).await;
        Ok(Some(Box::new(RetriedLoad {
            response,
            loader,
            judged,
            block,
            consent_observed,
        })))
    }

    /// Loads the page `page_id` once more with its Filter lists off, since
    /// `first` failed for `reason`: to the URL its destination names, or
    /// else its document again. Blocking is learned off for the first
    /// document's domain only when this load passes; Provenance records it,
    /// a load that failed included, and this load's outcome answers the
    /// call: its document's Block cause, judged as the first's was, raises
    /// `blocked`.
    async fn again_without_lists(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        first: &FirstLoad<'_>,
        reason: Reason,
        consent_deadline: &ConsentDeadline,
        events: Option<&Events>,
    ) -> Result<(Navigated, ConsentObserved), CallError> {
        let again = retry_destination(first.destination);
        let deadline = page.driver.navigation_deadline(first.timeout)?;
        let prior_gen = page.owner.document_generation();
        let lists_off = page.owner.suspend_filter_lists();
        let navigated = Self::navigate_again(page, again, first.wait_until, deadline).await;
        let loaded = match navigated {
            Ok(navigated) => {
                self.judged_again_opt(
                    page_id,
                    page,
                    again,
                    navigated,
                    prior_gen,
                    consent_deadline,
                    events,
                )
                .await
            }
            Err(failure) => Err(failure),
        };
        drop(lists_off);
        let passed = match &loaded {
            Ok(Some(retried)) => passed(&retried.judged, retried.block.as_ref()),
            _ => false,
        };
        let retry_loader = match &loaded {
            Ok(Some(retried)) => retried
                .loader
                .clone()
                .unwrap_or_else(|| PageEvents::loader_of(&retried.response.request_id).to_owned()),
            _ => PageEvents::loader_of(&first.response.request_id).to_owned(),
        };
        self.retried(
            page_id,
            page,
            &retry_loader,
            &first.response.url,
            reason,
            &[],
            passed,
        )
        .await;
        let Some(retried) = loaded? else {
            return Ok((Navigated { response: None }, ConsentObserved::None));
        };
        let RetriedLoad {
            response,
            judged,
            block,
            consent_observed,
            ..
        } = *retried;
        if judged.is_err() || block.is_some() {
            recovery::flush_deferred_provenance(&page.run, page_id, Some(&retry_loader)).await;
        }
        if let Some(block) = block {
            let received = page
                .owner
                .response_answered_at(&response.request_id)
                .unwrap_or_else(|| page.clock.wall());
            return Err(blocked(block, &response, received));
        }
        judged?;
        Ok((
            Navigated {
                response: Some(response),
            },
            consent_observed,
        ))
    }

    /// Records in Provenance that the page `page_id`'s document at `url`
    /// was loaded once more with blocking off for `reason`, and whether that
    /// load `passed`, which learns blocking off for its domain. When a
    /// challenge retry clears (`passed` and [`Reason::Challenge`]), also flags
    /// the vendor in Provenance and the Run report (`filter_vendor_flagged`,
    /// ADR 0047, ADR 0102; ticket #1065). Accounted separately from C4's
    /// ordinary and consent Provenance bounds (ADR 0047, ADR 0140 Q4).
    #[expect(
        clippy::too_many_arguments,
        reason = "coordinates page identity, retry metadata, blocked-request evidence, and pass outcome for Provenance and Run warning reporting"
    )]
    async fn retried(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        loader_id: &str,
        url: &str,
        reason: Reason,
        blocked_requests: &[ListBlockedRequest],
        passed: bool,
    ) {
        let domain = if passed {
            page.owner.learn_filter_lists_off(url)
        } else {
            interception::domain_key(url)
        };
        let key = NavigationKey::new(page_id.clone(), loader_id);
        page.run
            .navigation_provenance
            .record_filter_list_retry(&key);
        let loaded = Loaded {
            page_id,
            loader_id,
            session: &page.session,
            url,
            domain: domain.as_deref(),
        };
        trace::provenance_with(&page.run.trace, || loaded.retried(&reason, passed)).await;
        if passed && let Reason::Challenge(block) = &reason {
            let vendor = flagged_vendor(
                self.blocks.vendor(block.rule),
                domain.as_deref(),
                blocked_requests,
                block.rule,
            );
            let flag = VendorFlag::new(vendor, block, blocked_requests);
            trace::provenance_with(&page.run.trace, || loaded.vendor_flagged(&flag)).await;
            let warning = loaded.vendor_flagged_warning(&flag);
            if let Err(error) = page.run.warnings.warn(warning).await {
                tracing::warn!(
                    %error,
                    vendor = %flag.vendor,
                    "the `filter_vendor_flagged` warning was not kept"
                );
            }
        }
    }
}

/// Outcome of ADR 0047's Filter-list retry run inside the Challenge ladder's
/// `detected` state.
pub(super) enum ChallengeRetryResult {
    /// The retry cleared the challenge and passed the Page check.
    Cleared {
        response: PageResponse,
        consent_observed: ConsentObserved,
    },
    /// The retry loaded a document that is still challenged, blocked, or failed
    /// its Page check.
    NotCleared {
        response: PageResponse,
        judged: Result<(), CallError>,
        block: Option<Block>,
    },
    /// The retry produced no document (e.g. a download).
    NoDocument,
}

/// Why a page is loaded once more with blocking off.
#[derive(Clone, Debug)]
enum Reason {
    /// It has no Block cause and failed its Page check.
    PageCheckFailed,
    /// It checks the browser, and the Filter lists blocked a request of its
    /// navigation.
    Challenge(Block),
}

impl Reason {
    /// Its name in Provenance.
    fn name(&self) -> &'static str {
        match self {
            Self::PageCheckFailed => "page_check_failed",
            Self::Challenge(_) => "challenge",
        }
    }
}

/// Why a document whose Block cause is `block`, which its Page check judged
/// `judged`, is loaded once more with blocking off, the page's Filter lists
/// being on and `touched` saying whether they blocked a request of its
/// navigation; none when it is not.
fn reason(block: Option<&Block>, judged: &Result<(), CallError>, touched: bool) -> Option<Reason> {
    let failed = judged
        .as_ref()
        .is_err_and(|error| error.code() == PAGE_CHECK_FAILED.name);
    if !failed && !touched {
        return None;
    }
    match block {
        Some(block) if touched && block.checks_the_browser() => {
            Some(Reason::Challenge(block.clone()))
        }
        // Any other Block cause is the site's refusal, never blocking's.
        Some(_) => None,
        None => failed.then_some(Reason::PageCheckFailed),
    }
}

/// Normalizes a retry destination: `Url` stays `Url`, while history/reload
/// navigations retry by reloading the reached document.
fn retry_destination(destination: Destination<'_>) -> Destination<'_> {
    match destination {
        Destination::Url(url) => Destination::Url(url),
        Destination::Reload | Destination::Back | Destination::Forward => Destination::Reload,
    }
}

/// Whether the load with blocking off passed: its document passes its Page
/// check (`judged.is_ok()`) and has no remaining Block cause
/// (`block.is_none()`), so a non-challenge block such as `ip_block` or
/// `rate_limit` never learns blocking off or flags a challenge vendor.
fn passed(judged: &Result<(), CallError>, block: Option<&Block>) -> bool {
    block.is_none() && judged.is_ok()
}

/// Resolved vendor-flag details emitted to Provenance and the Run report
/// (`filter_vendor_flagged`) when a Filter-list retry clears a challenge
/// (ADR 0047, ADR 0102; ticket #1065).
struct VendorFlag<'a> {
    vendor: String,
    block: &'a Block,
    lists: Vec<&'static str>,
    blocked_requests: &'a [ListBlockedRequest],
}

impl<'a> VendorFlag<'a> {
    fn new(
        vendor: impl Into<String>,
        block: &'a Block,
        blocked_requests: &'a [ListBlockedRequest],
    ) -> Self {
        let lists = blocked_requests
            .iter()
            .map(|req| req.list.name())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        Self {
            vendor: vendor.into(),
            block,
            lists,
            blocked_requests,
        }
    }

    fn blocked_request_values(&self) -> Vec<Value> {
        self.blocked_requests
            .iter()
            .map(|req| json!({ "url": req.url.as_ref(), "list": req.list.name() }))
            .collect()
    }
}

/// Resolves the vendor name to flag in `filter_vendor_flagged` (ADR 0047, #1065):
/// 1. The classifier's vendor name for `rule`, when the rule is vendor-specific;
/// 2. The ADR 0004 domain of the first third-party blocked request (a challenge
///    vendor script hosted off the challenged site's domain);
/// 3. The ADR 0004 domain of the first blocked request;
/// 4. The challenged page's domain, or `rule` as final fallback.
fn flagged_vendor(
    classifier_vendor: Option<&str>,
    page_domain: Option<&str>,
    blocked_requests: &[ListBlockedRequest],
    rule: &str,
) -> String {
    if let Some(vendor) = classifier_vendor {
        return vendor.to_owned();
    }
    if let Some(third_party) = blocked_requests.iter().find_map(|req| {
        let req_domain = interception::domain_key(&req.url)?;
        (Some(req_domain.as_str()) != page_domain).then_some(req_domain)
    }) {
        return third_party;
    }
    if let Some(first_domain) = blocked_requests
        .iter()
        .find_map(|req| interception::domain_key(&req.url))
    {
        return first_domain;
    }
    page_domain.unwrap_or(rule).to_owned()
}

/// The page whose document a Provenance entry names.
struct Loaded<'a> {
    page_id: &'a PageId,
    loader_id: &'a str,
    session: &'a SessionId,
    /// Its document's URL.
    url: &'a str,
    /// Its domain, as ADR 0004 keys it.
    domain: Option<&'a str>,
}

impl Loaded<'_> {
    /// The Provenance entry of the page loaded once more with blocking off
    /// for `reason`, and whether blocking was `learned` off for its domain.
    fn retried(&self, reason: &Reason, learned: bool) -> Value {
        let mut entry = self.entry(reason.name());
        entry["learned"] = json!(learned);
        if let Reason::Challenge(block) = reason {
            entry["block"] = json!({ "cause": block.cause.as_str(), "rule": block.rule });
        }
        entry
    }

    /// The Provenance entry of the page loaded with blocking off since it
    /// was learned off for its domain.
    fn learned(&self) -> Value {
        self.entry("learned")
    }

    /// The Provenance entry flagging a challenge vendor whose request Filter
    /// lists blocked before the one retry cleared the challenge (ADR 0047;
    /// ticket #1065).
    fn vendor_flagged(&self, flag: &VendorFlag<'_>) -> Value {
        json!({
            "action": FILTER_VENDOR_FLAGGED,
            "page_id": self.page_id,
            "loader_id": self.loader_id,
            "session_id": self.session,
            "url": self.url,
            "domain": self.domain,
            "vendor": flag.vendor,
            "block": { "cause": flag.block.cause.as_str(), "rule": flag.block.rule },
            "lists": flag.lists,
            "blocked_requests": flag.blocked_request_values(),
        })
    }

    /// The Run report warning flagging a challenge vendor whose request Filter
    /// lists blocked before the one retry cleared the challenge (ADR 0047,
    /// ADR 0102; ticket #1065).
    fn vendor_flagged_warning(&self, flag: &VendorFlag<'_>) -> RunWarning {
        let lists_label = if flag.lists.is_empty() {
            "filter lists".to_owned()
        } else {
            flag.lists.join(", ")
        };
        let target = self.domain.unwrap_or(self.url);
        let mut details = serde_json::Map::new();
        details.insert("vendor".to_owned(), json!(flag.vendor));
        if let Some(domain) = self.domain {
            details.insert("domain".to_owned(), json!(domain));
        }
        details.insert("url".to_owned(), json!(self.url));
        details.insert("block_cause".to_owned(), json!(flag.block.cause.as_str()));
        details.insert("block_rule".to_owned(), json!(flag.block.rule));
        details.insert("lists".to_owned(), json!(flag.lists));
        details.insert(
            "blocked_requests".to_owned(),
            Value::Array(flag.blocked_request_values()),
        );
        RunWarning {
            code: FILTER_VENDOR_FLAGGED.to_owned(),
            message: format!(
                "Filter lists ({lists_label}) blocked a request of a {} ({}) on {target}; retrying with blocking off cleared it and learned blocking off for this domain. Report {} so it can be added to the never-block list.",
                flag.block.cause.as_str(),
                flag.vendor,
                flag.vendor,
            ),
            sessions: vec![self.session.0.clone()],
            folder: None,
            path: None,
            details: Some(details),
        }
    }

    fn entry(&self, reason: &str) -> Value {
        json!({
            "action": BLOCKING_OFF,
            "page_id": self.page_id,
            "loader_id": self.loader_id,
            "session_id": self.session,
            "url": self.url,
            "domain": self.domain,
            "reason": reason,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use goodfetch_clean_up_rules::list::List;
    use goodfetch_protocol::block::BlockCause;
    use goodfetch_protocol::run::warning::FILTER_VENDOR_FLAGGED;

    use super::*;
    use crate::interception::ListBlockedRequest;

    #[test]
    fn passed_requires_no_block_and_ok_page_check_for_challenge_retry() {
        let challenge = Block {
            cause: BlockCause::Challenge,
            rule: "interstitial_challenge",
        };
        let ip_block = Block {
            cause: BlockCause::IpBlock,
            rule: "cloudflare_block",
        };

        assert!(passed(&Ok(()), None));
        assert!(
            !passed(&Ok(()), Some(&challenge)),
            "still-challenged document did not clear"
        );
        assert!(
            !passed(&Ok(()), Some(&ip_block)),
            "a non-challenge Block cause must not count as cleared or learn blocking off"
        );
        let page_check_err = CallError::new(&PAGE_CHECK_FAILED, "page check failed", &json!({}));
        assert!(!passed(&Err(page_check_err), None));
    }

    #[test]
    fn flagged_vendor_prefers_classifier_then_third_party_domain_then_first_party_domain() {
        let third_party = vec![
            ListBlockedRequest {
                seq: 1,
                url: Arc::from("https://shop.example/js/tracker.js"),
                list: List::Trackers,
            },
            ListBlockedRequest {
                seq: 2,
                url: Arc::from("https://cdn.bot-vendor.test/challenge.js"),
                list: List::Trackers,
            },
        ];
        assert_eq!(
            flagged_vendor(
                Some("Cloudflare"),
                Some("shop.example"),
                &third_party,
                "cloudflare_challenge",
            ),
            "Cloudflare"
        );
        assert_eq!(
            flagged_vendor(
                None,
                Some("shop.example"),
                &third_party,
                "interstitial_challenge",
            ),
            "bot-vendor.test"
        );

        let first_party_only = vec![ListBlockedRequest {
            seq: 1,
            url: Arc::from("http://clean-up.test:41234/js/fingerprint2.min.js"),
            list: List::Trackers,
        }];
        assert_eq!(
            flagged_vendor(
                None,
                Some("clean-up.test"),
                &first_party_only,
                "interstitial_challenge",
            ),
            "clean-up.test"
        );
        assert_eq!(
            flagged_vendor(None, None, &[], "interstitial_challenge"),
            "interstitial_challenge"
        );
    }

    #[test]
    fn vendor_flagged_provenance_and_run_warning_name_vendor_lists_and_requests() {
        let page_id = PageId("p-1".to_owned());
        let session_id = SessionId("s-1".to_owned());
        let block = Block {
            cause: BlockCause::Challenge,
            rule: "cloudflare_challenge",
        };
        let blocked_requests = vec![
            ListBlockedRequest {
                seq: 1,
                url: Arc::from("https://challenges.cloudflare.com/turnstile/v0/api.js"),
                list: List::Trackers,
            },
            ListBlockedRequest {
                seq: 2,
                url: Arc::from("https://challenges.cloudflare.com/turnstile/v0/check.js"),
                list: List::Ads,
            },
        ];
        let loaded = Loaded {
            page_id: &page_id,
            loader_id: "loader-2",
            session: &session_id,
            url: "https://shop.example/checkout",
            domain: Some("shop.example"),
        };
        let flag = VendorFlag::new("Cloudflare", &block, &blocked_requests);

        let entry = loaded.vendor_flagged(&flag);
        assert_eq!(entry["action"], json!(FILTER_VENDOR_FLAGGED));
        assert_eq!(entry["page_id"], json!("p-1"));
        assert_eq!(entry["loader_id"], json!("loader-2"));
        assert_eq!(entry["session_id"], json!("s-1"));
        assert_eq!(entry["url"], json!("https://shop.example/checkout"));
        assert_eq!(entry["domain"], json!("shop.example"));
        assert_eq!(entry["vendor"], json!("Cloudflare"));
        assert_eq!(
            entry["block"],
            json!({ "cause": "challenge", "rule": "cloudflare_challenge" })
        );
        assert_eq!(entry["lists"], json!(["ads", "trackers"]));
        assert_eq!(
            entry["blocked_requests"],
            json!([
                { "url": "https://challenges.cloudflare.com/turnstile/v0/api.js", "list": "trackers" },
                { "url": "https://challenges.cloudflare.com/turnstile/v0/check.js", "list": "ads" },
            ])
        );

        let warning = loaded.vendor_flagged_warning(&flag);
        assert_eq!(warning.code, FILTER_VENDOR_FLAGGED);
        assert_eq!(warning.sessions, vec!["s-1"]);
        assert!(warning.message.contains("Cloudflare"));
        let details = warning.details.expect("structured details present");
        assert_eq!(details.get("vendor"), Some(&json!("Cloudflare")));
        assert_eq!(details.get("domain"), Some(&json!("shop.example")));
        assert_eq!(details.get("block_cause"), Some(&json!("challenge")));
        assert_eq!(
            details.get("block_rule"),
            Some(&json!("cloudflare_challenge"))
        );
        assert_eq!(details.get("lists"), Some(&json!(["ads", "trackers"])));
    }
}
