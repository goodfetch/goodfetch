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

use goodfetch_engine::CallError;
use goodfetch_engine::events::Events;
use goodfetch_protocol::page::PageResponse;
use goodfetch_protocol::page::{Navigated, PAGE_CHECK_FAILED, PageId, SessionId, WaitUntil};
use serde_json::{Value, json};

use super::arrival::{arrived, judging};
use super::blocked::blocked;
use super::{ConsentDeadline, ConsentObserved, DetectedNavigation, Pages};
use crate::blocks::Block;
use crate::cdp::driver::ArrivedDocument;
use crate::interception::{self, Lists};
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
    /// Inline pool-state observation read from `page_check.js` on the first load.
    pub(super) pool_state: Option<recovery::ObservedPoolState>,
    /// Whether `page_check.js` executed on the first load.
    pub(super) read_ran: bool,
}

/// The second load's judged document returned by [`Pages::judged_again_opt`].
struct RetriedLoad {
    response: PageResponse,
    loader: Option<String>,
    judged: Result<(), CallError>,
    block: Option<Block>,
    consent_observed: ConsentObserved,
    pool_state: Option<recovery::ObservedPoolState>,
    read_ran: bool,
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
        events: &Events,
    ) -> Result<
        (
            Navigated,
            ConsentObserved,
            Option<recovery::ObservedPoolState>,
            bool,
        ),
        CallError,
    > {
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
                    return Box::pin(self.again_without_lists(
                        page_id,
                        page,
                        &first,
                        reason,
                        consent_deadline,
                        events,
                    ))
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
            first.pool_state,
            first.read_ran,
        ))
    }

    /// Loads a challenged page once more with its Filter lists off for the
    /// Challenge ladder's `detected` step (ADR 0047; spec #599, ticket #1058),
    /// recording the `blocking_off` Provenance entry and learning blocking off
    /// for the domain only when the retry clears the challenge and passes the
    /// Page check.
    pub(super) async fn retry_challenge_without_lists(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        target: RetryTarget<'_>,
        first_url: &str,
        block: &Block,
        events: Option<&Events>,
    ) -> Result<ChallengeRetryResult, CallError> {
        let RetryTarget {
            destination,
            wait_until,
        } = target;
        let again = match destination {
            Destination::Url(url) => Destination::Url(url),
            Destination::Reload | Destination::Back | Destination::Forward => Destination::Reload,
        };
        let lists_off = page.owner.suspend_filter_lists();
        let navigated = page
            .life
            .call(
                PageEvent::Goto,
                page_navigation::navigate(
                    &page.owner,
                    page.driver.clone(),
                    again,
                    wait_until,
                    None,
                ),
            )
            .await;
        let navigated = match Self::left_failure(page) {
            Some(failure) => Err(failure),
            None => navigated,
        };
        let consent_deadline = ConsentDeadline::start_action(page);
        let loaded = match navigated {
            Ok(navigated) => {
                self.judged_again_opt(page_id, page, again, navigated, &consent_deadline, events)
                    .await
            }
            Err(failure) => Err(failure),
        };
        drop(lists_off);
        let reason = Reason::Challenge(block.clone());
        let passed = match &loaded {
            Ok(Some(retried)) => {
                retried.judged.is_ok() && passed(&reason, &retried.judged, retried.block.as_ref())
            }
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
        self.retried(page_id, page, &retry_loader, first_url, reason, passed)
            .await;
        match loaded {
            Ok(Some(retried)) => {
                let RetriedLoad {
                    response,
                    judged,
                    block: retry_block,
                    consent_observed,
                    ..
                } = *retried;
                if passed {
                    Ok(ChallengeRetryResult::Cleared {
                        response,
                        consent_observed,
                    })
                } else {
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
            }
            Ok(None) => Ok(ChallengeRetryResult::NoDocument),
            Err(error) => Err(error),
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

    /// Like [`Self::judged_again`], with optional `events` (for unsent
    /// navigations judged on a later call without an event stream).
    async fn judged_again_opt(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        again: Destination<'_>,
        navigated: NavigationArrived,
        consent_deadline: &ConsentDeadline,
        events: Option<&Events>,
    ) -> Result<Option<Box<RetriedLoad>>, CallError> {
        let NavigationArrived {
            arrived: landed,
            read_encoding,
        } = navigated;
        let arrived_doc = match events {
            Some(events) => arrived(page_id, landed, events).await,
            None => match landed {
                crate::cdp::driver::Arrived::Document(doc) => doc.map(|doc| *doc),
                crate::cdp::driver::Arrived::Download { .. } => None,
            },
        };
        let Some(ArrivedDocument {
            mut response,
            loader,
        }) = arrived_doc
        else {
            return Ok(None);
        };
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
        let DetectedNavigation {
            block,
            consent_observed,
            mut read,
        } = self
            .detect_navigation_with_deadline(
                page,
                &judging_ctx,
                &mut response,
                loader.as_deref(),
                read_encoding,
                consent_deadline,
            )
            .await?;
        let pool_state = read.take_pool_state();
        let read_ran = read.ran();
        let judged = recovery::judge_with_read(&judging_ctx, &response, read).await;
        Ok(Some(Box::new(RetriedLoad {
            response,
            loader,
            judged,
            block,
            consent_observed,
            pool_state,
            read_ran,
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
        events: &Events,
    ) -> Result<
        (
            Navigated,
            ConsentObserved,
            Option<recovery::ObservedPoolState>,
            bool,
        ),
        CallError,
    > {
        let again = match first.destination {
            Destination::Url(url) => Destination::Url(url),
            Destination::Reload | Destination::Back | Destination::Forward => Destination::Reload,
        };
        let deadline = page.driver.navigation_deadline(first.timeout)?;
        let lists_off = page.owner.suspend_filter_lists();
        let navigated = page
            .life
            .call(
                PageEvent::Goto,
                page_navigation::navigate(
                    &page.owner,
                    page.driver.clone(),
                    again,
                    first.wait_until,
                    deadline,
                ),
            )
            .await;
        let navigated = match Self::left_failure(page) {
            Some(failure) => Err(failure),
            None => navigated,
        };
        let loaded = match navigated {
            Ok(navigated) => {
                self.judged_again(page_id, page, again, navigated, consent_deadline, events)
                    .await
            }
            Err(failure) => Err(failure),
        };
        drop(lists_off);
        let passed = match &loaded {
            Ok(Some(retried)) => passed(&reason, &retried.judged, retried.block.as_ref()),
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
            passed,
        )
        .await;
        let Some(retried) = loaded? else {
            return Ok((
                Navigated { response: None },
                ConsentObserved::None,
                None,
                false,
            ));
        };
        let RetriedLoad {
            response,
            judged,
            block,
            consent_observed,
            pool_state,
            read_ran,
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
            pool_state,
            read_ran,
        ))
    }

    /// The second load's document, `navigated` to `again`: its response,
    /// its Page check's verdict, its Block cause, and whether Consent
    /// detected a prompt, judged in one composed detection read as the first
    /// load's were; none when no document arrived.
    async fn judged_again(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        again: Destination<'_>,
        navigated: NavigationArrived,
        consent_deadline: &ConsentDeadline,
        events: &Events,
    ) -> Result<Option<Box<RetriedLoad>>, CallError> {
        self.judged_again_opt(
            page_id,
            page,
            again,
            navigated,
            consent_deadline,
            Some(events),
        )
        .await
    }

    /// Records in Provenance that the page `page_id`'s document at `url`
    /// was loaded once more with blocking off for `reason`, and whether that
    /// load `passed`, which learns blocking off for its domain. Accounted
    /// separately from C4's ordinary and consent Provenance bounds (ADR 0047,
    /// ADR 0140 Q4).
    async fn retried(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        loader_id: &str,
        url: &str,
        reason: Reason,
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

/// Whether the load with blocking off for `reason` passed: its document
/// passes its Page check, as `judged` says, or, its Block cause being
/// `block`, no longer checks the browser.
fn passed(reason: &Reason, judged: &Result<(), CallError>, block: Option<&Block>) -> bool {
    match reason {
        Reason::PageCheckFailed => judged.is_ok(),
        Reason::Challenge(_) => block.is_none_or(|block| !block.checks_the_browser()),
    }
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
