//! Network waits and kept responses on a `discovered_api` page (ADRs 0020,
//! 0093 and 0110): `page.wait_for_request`, `page.wait_for_response`,
//! `page.wait_for_request_finished`, `crawl_request.kept_response` and
//! `crawl_request.kept_responses`, answered from the JSON calls the tier
//! replays for the page's document, the plan its Label learned from a
//! sample's browser (the `discovered_api` module).
//!
//! As in the browser, `wait_for_*` is armed when its call arrives and answered
//! by a response that comes later: the calls the page's next navigation
//! (`goto`, `reload`, `goBack` or `goForward`) replays for the document it
//! reaches, its plan replayed one call at a time while a wait is still
//! armed. `kept_response` and `kept_responses` read from the page's
//! [`KeptResponses`] collector, lazily stepping the current document's replay
//! cursor so a handler reads the initial navigation's JSON with no reload,
//! while later navigations keep adding to the collector (ADR 0110).
//!
//! A wait no replayed call answers — because the plan ended, a call failed or
//! answered no JSON, no plan was learned, or no navigation came before its
//! deadline — is a call the tier cannot serve exactly: it escalates under
//! `auto` and fails with `browser_required` under a forced tier. A replayed
//! call whose answer nests past `network.max_json_depth` answers
//! `response_limit_exceeded`, and one the Run's egress policy refuses answers
//! `egress_refused` without escalating past the policy.

use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::response_limits::{JsonFailure, Limits, parse_json};
use goodfetch_page::BrowserRun;
use goodfetch_page::page_value::{ObservedResponse, ResponseObserver};
use goodfetch_page::url_pattern::UrlPattern;
use goodfetch_protocol::egress::EGRESS_REFUSED;
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_REQUEST_KEPT_RESPONSE, CRAWL_REQUEST_KEPT_RESPONSES,
};
use goodfetch_protocol::page::events::{PageExchange, PageRequest};
use goodfetch_protocol::page::request::PageRequestParams;
use goodfetch_protocol::page::route::UrlMatcher;
use goodfetch_protocol::page::{PageId, PageResponse};
use goodfetch_protocol::settings::TIMEOUT_WAIT;
use tokio::sync::oneshot;
use url::Url;

use super::super::{FetchTiers, Replayed, ServedPage, Waiter, lock};
use super::{encoded, page_response, ready, sent};
use crate::discovered_api::Replay;
use crate::kept_responses::KeptResponses;

/// Which shape an armed `page.wait_for_*` call returns when answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tiers) enum WaitKind {
    /// `page.wait_for_request`: returns [`PageRequest`].
    Request,
    /// `page.wait_for_response` and `page.wait_for_request_finished`: return
    /// [`PageExchange`].
    Exchange,
}

/// Serialized progress of replaying a `discovered_api` page's current document.
pub(in crate::tiers) struct ReplayCursor {
    state: CursorState,
}

enum CursorState {
    Active {
        replay: Box<Replay>,
        /// The call already pulled from `replay.next_call()` whose fetch or
        /// delivery has not completed yet. Kept on the cursor so dropping
        /// `step_one` mid-await leaves it available for the next read to retry
        /// without advancing `replay` into `end_series()`.
        in_flight: Option<Url>,
    },
    Exhausted,
    Broken,
    Failed(CallError),
}

impl ReplayCursor {
    /// Starts a cursor for `initial` (`None` when the document URL did not
    /// parse, treated as exhausted).
    pub(in crate::tiers) fn new(initial: Option<Replay>) -> Self {
        Self {
            state: match initial {
                Some(replay) => CursorState::Active {
                    replay: Box::new(replay),
                    in_flight: None,
                },
                None => CursorState::Exhausted,
            },
        }
    }

    fn reset(&mut self, replay: Replay) {
        self.state = CursorState::Active {
            replay: Box::new(replay),
            in_flight: None,
        };
    }
}

/// Outcome of advancing [`ReplayCursor`] by one call.
enum Step {
    /// One call was replayed (or a page-number series ended cleanly on a later
    /// non-2xx/non-JSON response and the next series, if any, can continue).
    Continued,
    /// Every series of the plan finished cleanly.
    Done,
    /// Replay broke off on a failed or non-JSON call that cannot end a series.
    Broken,
    /// Replay hit a terminal refusal (`egress_refused` or
    /// `response_limit_exceeded`).
    Failed(CallError),
    /// The served page closed while replaying.
    Closed,
}

/// Arms `page.wait_for_request`, `page.wait_for_response` or
/// `page.wait_for_request_finished` for the URLs `url` matches under
/// `timeout`, on the served page `page_id`, `page`, which replays the calls
/// of its Label's plan.
#[expect(
    clippy::option_option,
    reason = "the param's three states as the protocol carries them (ADR 0080): absent, `null` or a duration"
)]
pub(in crate::tiers) fn arm(
    tiers: &FetchTiers,
    page_id: &PageId,
    page: &ServedPage,
    (operation, kind): (&'static str, WaitKind),
    (url, timeout): (Option<&UrlMatcher>, Option<Option<u64>>),
) -> super::Served {
    let pattern = match url {
        None => UrlPattern::glob(""),
        Some(UrlMatcher::Glob { pattern }) => UrlPattern::glob(pattern),
        Some(UrlMatcher::Regex { pattern }) => UrlPattern::regex(pattern),
    };
    let pattern = match pattern {
        Ok(pattern) => pattern,
        Err(unsupported) => return ready(Err(unsupported.into())),
    };
    let (answer, answered) = oneshot::channel();
    {
        let mut pages = lock(&tiers.served.pages);
        let Some(replaying) = pages.replays.get_mut(page_id) else {
            drop(pages);
            return ready(Err(tiers.unserved(page_id, operation, true)));
        };
        replaying
            .waiters
            .retain(|waiter| !waiter.answer.is_closed());
        replaying.waiters.push(Waiter { pattern, answer });
    }
    let deadline = match timeout {
        Some(timeout) => timeout.map(Duration::from_millis),
        None => page
            .document
            .run
            .identity
            .settings()
            .map(|settings| settings.resolved().get::<Duration>(&TIMEOUT_WAIT)),
    };
    let clock = page.document.run.identity.clock();
    let tiers = tiers.clone();
    let page_id = page_id.clone();
    Box::pin(async move {
        let waited = async {
            match deadline {
                Some(deadline) => tokio::select! {
                    biased;
                    answer = answered => answer.ok(),
                    () = clock.sleep(deadline) => None,
                },
                None => answered.await.ok(),
            }
        };
        match waited.await {
            Some(Replayed::Answered(exchange)) => Ok(match kind {
                WaitKind::Request => encoded(&exchange.request),
                WaitKind::Exchange => encoded(&exchange),
            }),
            Some(Replayed::PastALimit(limit)) => Err(limit.error()),
            Some(Replayed::Refused(error)) => Err(error),
            Some(Replayed::NoneCame) | None => Err(tiers.unserved(&page_id, operation, true)),
        }
    })
}

/// Replays the calls of the plan of the served page `page_id` for the
/// document it reached at `document`, while a wait is armed; the waits none
/// answers are told so, and escalate.
pub(super) async fn replay(tiers: &FetchTiers, page_id: &PageId, document: &Url) {
    let Some((plan, kept, cursor)) =
        lock(&tiers.served.pages)
            .replays
            .get(page_id)
            .map(|replaying| {
                (
                    replaying.plan.clone(),
                    replaying.kept.clone(),
                    Arc::clone(&replaying.cursor),
                )
            })
    else {
        return;
    };
    let Some(run) = tiers
        .served_page(page_id)
        .map(|page| Arc::clone(&page.document.run))
    else {
        return;
    };
    let limits = Limits::of_run(run.identity.settings());
    let mut guard = cursor.lock().await;
    guard.reset(plan.replay(document));
    while armed(tiers, page_id) {
        match step_one(tiers, page_id, &run, &limits, kept.as_ref(), &mut guard).await {
            Step::Continued => {}
            Step::Done | Step::Broken | Step::Failed(_) | Step::Closed => break,
        }
    }
    drop(guard);
    // The waits left: told none came, so they escalate.
    tell(tiers, page_id, None, &Replayed::NoneCame);
}

/// Answers `crawl_request.kept_response` on the `discovered_api` page
/// `page_id` from its replayed calls, lazily advancing the current document's
/// replay cursor until a kept response matches `pattern`.
pub(in crate::tiers) async fn kept_response(
    tiers: &FetchTiers,
    page_id: &PageId,
    pattern: &UrlPattern,
) -> Result<PageResponse, CallError> {
    let KeptReplay { kept, cursor, run } =
        resolve_kept_replay(tiers, page_id, CRAWL_REQUEST_KEPT_RESPONSE.name)?;
    if let Some(found) = kept.first_matching(pattern) {
        return Ok(found);
    }
    let limits = Limits::of_run(run.identity.settings());
    let mut guard = cursor.lock().await;
    loop {
        if let Some(found) = kept.first_matching(pattern) {
            return Ok(found);
        }
        match step_one(tiers, page_id, &run, &limits, Some(&kept), &mut guard).await {
            Step::Continued => {}
            Step::Failed(error) => return Err(error),
            Step::Done | Step::Broken | Step::Closed => {
                if let Some(found) = kept.first_matching(pattern) {
                    return Ok(found);
                }
                return Err(tiers.unserved(page_id, CRAWL_REQUEST_KEPT_RESPONSE.name, true));
            }
        }
    }
}

/// Answers `crawl_request.kept_responses` on the `discovered_api` page
/// `page_id`, stepping the current document's replay cursor to its end and
/// returning the kept responses matching `filter` in arrival order.
pub(in crate::tiers) async fn kept_responses(
    tiers: &FetchTiers,
    page_id: &PageId,
    filter: Option<&UrlPattern>,
) -> Result<Vec<PageResponse>, CallError> {
    let KeptReplay { kept, cursor, run } =
        resolve_kept_replay(tiers, page_id, CRAWL_REQUEST_KEPT_RESPONSES.name)?;
    let limits = Limits::of_run(run.identity.settings());
    let mut guard = cursor.lock().await;
    loop {
        match step_one(tiers, page_id, &run, &limits, Some(&kept), &mut guard).await {
            Step::Continued => {}
            Step::Done => break,
            Step::Failed(error) => return Err(error),
            Step::Broken | Step::Closed => {
                return Err(tiers.unserved(page_id, CRAWL_REQUEST_KEPT_RESPONSES.name, true));
            }
        }
    }
    drop(guard);
    if !kept.has_any() {
        return Err(tiers.unserved(page_id, CRAWL_REQUEST_KEPT_RESPONSES.name, true));
    }
    Ok(kept.list(filter))
}

struct KeptReplay {
    kept: KeptResponses,
    cursor: Arc<crate::sync::AsyncMutex<ReplayCursor>>,
    run: Arc<BrowserRun>,
}

fn resolve_kept_replay(
    tiers: &FetchTiers,
    page_id: &PageId,
    operation: &'static str,
) -> Result<KeptReplay, CallError> {
    let resolved = {
        let pages = lock(&tiers.served.pages);
        let page = pages.open.get(page_id);
        match page {
            Some(page) if page.escalated.is_some() => Err(page.escalated),
            Some(page) => match pages.replays.get(page_id) {
                Some(replaying) => match &replaying.kept {
                    Some(kept) => Ok(KeptReplay {
                        kept: kept.clone(),
                        cursor: Arc::clone(&replaying.cursor),
                        run: Arc::clone(&page.document.run),
                    }),
                    None => Err(None),
                },
                None => Err(None),
            },
            None => Err(None),
        }
    };
    match resolved {
        Ok(found) => Ok(found),
        Err(Some(call)) => Err(tiers.unserved(page_id, call, false)),
        Err(None) => Err(tiers.unserved(page_id, operation, true)),
    }
}

/// Replays one call from `cursor`, feeding `kept` (when present) and any
/// matching armed `wait_for_*` waiters.
async fn step_one(
    tiers: &FetchTiers,
    page_id: &PageId,
    run: &Arc<BrowserRun>,
    limits: &Limits,
    kept: Option<&KeptResponses>,
    cursor: &mut ReplayCursor,
) -> Step {
    let call = match &mut cursor.state {
        CursorState::Active { replay, in_flight } => {
            if let Some(call) = in_flight.clone() {
                call
            } else if let Some(call) = replay.next_call() {
                *in_flight = Some(call.clone());
                call
            } else {
                cursor.state = CursorState::Exhausted;
                return Step::Done;
            }
        }
        CursorState::Exhausted => return Step::Done,
        CursorState::Broken => return Step::Broken,
        CursorState::Failed(error) => return Step::Failed(error.clone()),
    };
    let params = PageRequestParams {
        page_id: page_id.clone(),
        url: call.to_string(),
        method: None,
        headers: None,
        post_data: None,
        max_redirects: Some(0),
        secret_headers: None,
        json_secrets: None,
    };
    // The page is taken for each call and let go before its answer changes
    // it, which would copy it while this replay held it.
    let Some(page) = tiers.served_page(page_id) else {
        return Step::Closed;
    };
    let fetched = match sent(&page, &params).await {
        Ok(fetched) => fetched,
        Err(error) if error.code() == EGRESS_REFUSED.name => {
            // An egress refusal ends the replay without answering any wait or
            // escalating past the policy.
            tell(tiers, page_id, None, &Replayed::Refused(error.clone()));
            cursor.state = CursorState::Failed(error.clone());
            return Step::Failed(error);
        }
        Err(_) => return finish_call_failure(cursor),
    };
    drop(page);
    let json = if (200..300).contains(&fetched.status) {
        match parse_json(call.as_str(), &fetched.body, limits) {
            Ok(json) => Some(json),
            Err(JsonFailure::Limit(limit)) => {
                tell(
                    tiers,
                    page_id,
                    Some(call.as_str()),
                    &Replayed::PastALimit(limit.clone()),
                );
                let error = limit.error();
                cursor.state = CursorState::Failed(error.clone());
                return Step::Failed(error);
            }
            Err(JsonFailure::Malformed(_)) => None,
        }
    } else {
        None
    };
    let Some(json) = json else {
        // A call the site no longer answers as it answered the browser,
        // a signed one, a token taken once: no wait is answered from it.
        tracing::debug!(
            run_id = %run.identity.id(),
            origin = %call.origin().ascii_serialization(),
            status = fetched.status,
            "a replayed call was not answered with JSON"
        );
        return finish_call_failure(cursor);
    };
    if !deliver_replayed(tiers, page_id, run, kept, fetched).await {
        cursor.state = CursorState::Broken;
        return Step::Broken;
    }
    if let CursorState::Active { replay, in_flight } = &mut cursor.state {
        *in_flight = None;
        replay.answered(&json);
    }
    Step::Continued
}

fn finish_call_failure(cursor: &mut ReplayCursor) -> Step {
    if let CursorState::Active { replay, in_flight } = &mut cursor.state
        && replay.can_end_on_failure()
    {
        *in_flight = None;
        replay.failed();
        return Step::Continued;
    }
    cursor.state = CursorState::Broken;
    Step::Broken
}

/// Records `fetched` on `kept` (when set), stores its body in `page.bodies`
/// when a `wait_for_*` waiter needs it, and notifies all matching waiters.
async fn deliver_replayed(
    tiers: &FetchTiers,
    page_id: &PageId,
    run: &Arc<BrowserRun>,
    kept: Option<&KeptResponses>,
    fetched: crate::driver::Fetched,
) -> bool {
    let request_id = tiers.next_request(page_id);
    let response = page_response(
        &fetched.url,
        fetched.status,
        fetched.headers,
        request_id.clone(),
    );
    let url = response.url.clone();
    // Store directly in `page.bodies` when no `KeptResponses` collector owns
    // body capping, or when an armed `wait_for_*` waiter matches this call.
    if kept.is_none() || matches_waiter(tiers, page_id, &url) {
        let Ok(stored) = run.files.store_body(fetched.body.clone()).await else {
            return false;
        };
        tiers.keep_body(page_id, &request_id, stored);
    }
    if let Some(kept) = kept {
        let headers: Vec<(String, String)> = response
            .headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        kept.on_response(
            &ObservedResponse {
                page_id,
                request_id: &request_id,
                url: &url,
                body_length: fetched.body.len(),
                status: response.status,
                status_text: &response.status_text,
                headers: &headers,
                from_service_worker: false,
            },
            Some(fetched.body.as_ref()),
        );
    }
    let exchange = PageExchange {
        request: PageRequest {
            page_id: page_id.clone(),
            request_id,
            url: url.clone(),
            method: "GET".to_owned(),
            headers: std::collections::BTreeMap::new(),
            post_data: None,
            resource_type: "fetch".to_owned(),
            is_navigation_request: false,
            redirect_chain: Vec::new(),
            redirected_from: None,
            failure: None,
        },
        response,
    };
    tell(
        tiers,
        page_id,
        Some(&url),
        &Replayed::Answered(Box::new(exchange)),
    );
    true
}

/// Whether any live armed waiter on `page_id` matches `url`.
fn matches_waiter(tiers: &FetchTiers, page_id: &PageId, url: &str) -> bool {
    lock(&tiers.served.pages)
        .replays
        .get(page_id)
        .is_some_and(|replaying| {
            replaying
                .waiters
                .iter()
                .any(|waiter| !waiter.answer.is_closed() && waiter.pattern.matches(url))
        })
}

/// Whether a wait is armed on the served page `page_id`.
fn armed(tiers: &FetchTiers, page_id: &PageId) -> bool {
    lock(&tiers.served.pages)
        .replays
        .get(page_id)
        .is_some_and(|replaying| {
            replaying
                .waiters
                .iter()
                .any(|waiter| !waiter.answer.is_closed())
        })
}

/// Tells every wait armed on the served page `page_id` matching `url` (or all
/// armed waits when `url` is `None`) what came of the replay.
fn tell(tiers: &FetchTiers, page_id: &PageId, url: Option<&str>, replayed: &Replayed) {
    let mut pages = lock(&tiers.served.pages);
    let Some(replaying) = pages.replays.get_mut(page_id) else {
        return;
    };
    let (matched, waiting): (Vec<Waiter>, Vec<Waiter>) = match url {
        Some(url) => replaying
            .waiters
            .drain(..)
            .partition(|waiter| waiter.pattern.matches(url)),
        None => (std::mem::take(&mut replaying.waiters), Vec::new()),
    };
    replaying.waiters = waiting;
    for waiter in matched {
        let _ = waiter.answer.send(replayed.clone());
    }
}
