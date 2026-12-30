//! `goto`, `reload`, `goBack` and `goForward` on a page a document tier
//! serves (ADR 0093): each fetches its URL over the same tier, the page's
//! Run's HTTP transport, through the navigation gate of the attempt the
//! page belongs to, its first hop and every redirect it follows each
//! judged by the Run's egress policy first, then taking its own permit
//! while that attempt's lease holds, as the crawl request's own fetch
//! follows them (ADR 0118). A refresh stub is the page its tier gives,
//! never followed: a document tier runs no refresh (ADR 0118).
//!
//! The document it reaches is judged as a browser page's is (ADRs 0086,
//! 0092 and 0093): one whose AI-use signals refuse the Run's Purpose
//! raises `site_preferences_refused` and leaves the page on a blank
//! document, and a Challenge or a captcha moves the request to the browser
//! under `auto`, its page escalated at `blocked`, or raises `blocked`
//! under a forced tier, the page left as it was. Any other document takes
//! the old one's place, and its response is the call's answer, a 404 or a
//! 500 a value. The page keeps a history of its own: `goBack` at its first
//! entry and `goForward` at its last answer no response, as the browser
//! does.

use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use goodfetch_engine::CallError;
use goodfetch_extractor::BuiltIn;
use goodfetch_page::BrowserRun;
use goodfetch_page::page_value::{DocumentResponse, NavigationGate, Permit};
use goodfetch_protocol::egress::EGRESS_REFUSED;
use goodfetch_protocol::page::{
    BLOCKED, NAVIGATION_FAILED, Navigated, NavigationFailedDetails, PageId,
};
use url::Url;

use super::super::decoding::Opened;
use super::super::http_auth::HttpAuth;
use super::super::http_tier::{HttpTier, PageRequestTransport};
use super::super::provenance::page_response;
use super::super::served::{History, Served, ServedPage};
use super::{answered, leased, refused};
use crate::chain::{FollowRuntime, Gating, HopGate, Skip, Stop, follow};
use crate::driver::{FetchFailure, Fetched, Hop};
use crate::gate::{self, Gate, HandOver};
use crate::untouched::UntouchedReaders;

/// Which navigation a call asks of a served page.
#[derive(Clone, Debug)]
pub(in crate::tiers) enum Step {
    /// `goto`: to this URL, a new entry of its history.
    To(String),
    /// `reload`: its entry's URL again.
    Reload,
    /// `goBack`: the entry before.
    Back,
    /// `goForward`: the entry after.
    Forward,
}

/// The navigation `step` of the served page `page_id`, `page`, answered as
/// the call `operation` answers it: a document only a guess could read is
/// a call its tier cannot serve exactly (ADR 0119).
///
/// # Errors
///
/// `navigation_failed` for a URL that does not parse or a fetch that
/// reached no document, `egress_refused` with its URL for a hop the Run's
/// egress policy refuses, `site_preferences_refused` for a hop the gate
/// refuses or a document whose use signals refuse the Run's Purpose,
/// `blocked` for a Challenge under a forced tier, `attempt_ended` for a
/// hop once the attempt's lease ended or a Challenge under `auto`, and the
/// chain's `too_many_redirects`, `response_unavailable` and
/// `response_truncated`.
fn resolve_step(page: &ServedPage, step: Step) -> Option<(String, History)> {
    match step {
        Step::To(url) => Some((url, History::Pushed)),
        Step::Reload => page.history_entry(0),
        Step::Back => page.history_entry(-1),
        Step::Forward => page.history_entry(1),
    }
}

async fn fetch_navigation_hop(
    run: &BrowserRun,
    http: &HttpTier,
    http_auth: Option<&HttpAuth>,
    nav_hand_over: &HandOver,
    hop: &Hop,
    operation: &'static str,
) -> Result<Fetched, FetchFailure> {
    let clock = run.identity.clock();
    let fetched = if http_auth.is_some_and(|auth| auth.covers(&hop.url)) {
        http.send_page_request(hop, &clock, PageRequestTransport::Secret)
            .await?
    } else {
        http.fetch_hop(hop, &clock).await?
    };
    let Some(auth) = http_auth else {
        return Ok(fetched);
    };
    auth.retry_if_challenged(run, http, hop, fetched, |wire_hop| {
        let clock = &clock;
        async move {
            leased(nav_hand_over, operation).map_err(FetchFailure::from)?;
            nav_hand_over
                .sent(wire_hop.url.as_str(), false)
                .await
                .map_err(FetchFailure::from)?;
            run.send_window
                .sending(Some(nav_hand_over.lease.as_ref()), operation)
                .await
                .map_err(FetchFailure::from)?;
            http.send_page_request(&wire_hop, clock, PageRequestTransport::Secret)
                .await
        }
    })
    .await
}

async fn follow_navigation(
    page: &ServedPage,
    run: &Arc<BrowserRun>,
    url: Url,
    operation: &'static str,
) -> Result<Fetched, CallError> {
    let gate = Navigating {
        hand_over: Arc::clone(page.hand_over()),
        operation,
    };
    let first = Hop::get(url);
    let mut permit = Some(gate.admit(&first).await.map_err(stopped)?);
    let identity = &run.identity;
    let clock = identity.clock();
    let http = &page.http().with_attempt(
        Arc::clone(&page.hand_over().lease),
        &page.hand_over().label_settings,
    );
    let http_auth = HttpAuth::bind(run, &page.hand_over().label_settings, http)?;
    let nav_hand_over = page.hand_over();
    // A document tier runs no refresh: a handler's own navigation is given
    // the stub (ADR 0118).
    let following = http.following_without_refresh();
    // The transport's refusal of a hop at its connection, which the chain
    // turns into a crawl request's skip: the call answers it as it is.
    let refused_at_connection = OnceLock::new();
    let on = FollowRuntime {
        clock: &clock,
        owner: identity.owner(),
        work: identity.metrics().counted_work(),
    };
    follow(first, &following, &gate, on, |hop| {
        // The first hop's permit is released once its answer arrived; a
        // later hop's, by the chain (ADR 0118).
        let held = permit.take();
        let refused_at_connection = &refused_at_connection;
        let http_auth = http_auth.as_ref();
        async move {
            let fetched =
                fetch_navigation_hop(run, http, http_auth, nav_hand_over, &hop, operation).await;
            drop(held);
            if let Err(failure) = &fetched
                && failure.error().code() == EGRESS_REFUSED.name
            {
                let _ = refused_at_connection.set(failure.error().clone());
            }
            fetched
        }
    })
    .await
    .map_err(|stop| match (stop, refused_at_connection.get()) {
        (Stop::Skipped(_), Some(refused)) => refused.clone(),
        (other, _) => stopped(other),
    })
}

pub(in crate::tiers) async fn navigate(
    tiers: &Served,
    page_id: &PageId,
    page: Arc<ServedPage>,
    step: Step,
    operation: &'static str,
) -> Result<Navigated, CallError> {
    let Some((url, at)) = resolve_step(&page, step) else {
        return Ok(Navigated { response: None });
    };
    let url = Url::parse(&url).map_err(|error| failed(&url, &error))?;
    let run = Arc::clone(&page.document().run);
    let fetched = follow_navigation(&page, &run, url, operation).await?;
    let extractor = page.document().extractor;
    let (hand_over, forced) = (Arc::clone(page.hand_over()), page.choice().forced.is_some());
    // The page changes below, which would copy it while this call held it.
    drop(page);
    if let Err(refusal) = Gate::new(Arc::clone(&hand_over))
        .judge_document(&DocumentResponse {
            url: fetched.url.as_str(),
            status: fetched.status,
            headers: fetched.headers.as_pairs(),
            body: &fetched.body,
        })
        .await
    {
        tiers.navigated(
            page_id,
            blank(&run, &fetched.url, (extractor, &hand_over.untouched)),
            None,
            at,
        );
        return Err(refused(fetched.url.as_str(), &refusal));
    }
    // A handler's own navigation takes no `fetch.encoding` and no
    // `crawl.content_types` (ADR 0119): a response that is no document
    // leaves the page holding none, and a document only a guess could read
    // is never served. The document is read on the CPU pool.
    let opened = opened_on(&run, &fetched, (extractor, &hand_over.untouched)).await;
    if opened.is_guess_only() {
        return Err(tiers.unserved(page_id, operation, false));
    }
    check_block(tiers, page_id, &run, &fetched, &opened, forced).await?;
    let observed_at = fetched.observed_at;
    let document_encoding = opened.encoding_name();
    let mut response = answered(
        tiers,
        page_id,
        &run.files,
        fetched,
        document_encoding.as_deref(),
    )
    .await?;
    response.encoding = document_encoding;
    tiers.navigated(page_id, opened, observed_at, at);
    Ok(Navigated {
        response: Some(response),
    })
}

/// Checks whether a handler navigation's HTML document hits a Challenge or
/// captcha (spec #600): escalates under `auto` or raises `blocked` under a
/// forced tier.
async fn check_block(
    tiers: &Served,
    page_id: &PageId,
    run: &BrowserRun,
    fetched: &Fetched,
    opened: &Opened,
    forced: bool,
) -> Result<(), CallError> {
    let Some(document) = opened.document_if_html() else {
        return Ok(());
    };
    let reached = page_response(
        &fetched.url,
        fetched.status,
        fetched.headers.clone(),
        String::new(),
    );
    if let Some((_, error)) = tiers
        .classified(&run.identity, reached, document)
        .await
        .filter(|(block, _)| block.checks_the_browser())
    {
        return Err(if forced {
            error
        } else {
            tiers.unserved(page_id, BLOCKED.name, false)
        });
    }
    Ok(())
}

/// The document `fetched` answered a handler's own navigation of `run`,
/// read on the CPU pool, its formats with `extractor`, by `readers`'
/// readers of every document alone.
async fn opened_on(
    run: &Arc<BrowserRun>,
    fetched: &Fetched,
    (extractor, readers): (Option<BuiltIn>, &Arc<UntouchedReaders>),
) -> Opened {
    let (reading, read, readers) = (Arc::clone(run), fetched.clone(), Arc::clone(readers));
    let identity = &run.identity;
    identity
        .owner()
        .handler_analysis(identity.metrics().counted_work(), move || {
            Opened::navigated(&reading, read, extractor, &readers)
        })
        .await
}

/// The blank document a served page is left on at `url` once the gate
/// refused the document a navigation reached there, as a browser page is
/// left on one (ADR 0093), its formats read with `extractor`.
fn blank(
    run: &Arc<BrowserRun>,
    url: &Url,
    (extractor, readers): (Option<BuiltIn>, &UntouchedReaders),
) -> Opened {
    let empty = Fetched {
        url: url.clone(),
        status: 200,
        headers: [("content-type", "text/html; charset=utf-8")]
            .into_iter()
            .collect(),
        body: Bytes::new(),
        unaccepted: None,
        certificate_exception: None,
        origin: None,
        observed_at: None,
        forwarded: false,
        text: None,
        pass: None,
    };
    Opened::navigated(run, empty, extractor, readers)
}

/// The gate of a served page's navigation, the call `operation`: the
/// navigation gate of the attempt the page belongs to for each hop, the
/// first included, each sent only while that attempt's lease holds.
struct Navigating {
    hand_over: Arc<HandOver>,
    operation: &'static str,
}

impl HopGate for Navigating {
    fn admit<'a>(&'a self, hop: &'a Hop) -> Gating<'a, Result<Permit, Stop>> {
        Box::pin(async move {
            leased(&self.hand_over, self.operation).map_err(Stop::failed)?;
            // The Run's egress policy judges the hop before anything is
            // sent for it, robots.txt included (spec #565).
            self.hand_over
                .of_run
                .address_check(&hop.url)
                .await
                .map_err(|refused| Stop::failed(refused.error()))?;
            let permit = {
                let _waiting = self.hand_over.lease.permit_wait(hop.url.as_str());
                Gate::new(Arc::clone(&self.hand_over))
                    .admitted(&hop.url)
                    .await
                    .map_err(|refusal| {
                        Stop::failed(refused(hop.url.as_str(), &gate::refusal(refusal)))
                    })?
            };
            // The wait for the permit may outlast the lease.
            leased(&self.hand_over, self.operation).map_err(Stop::failed)?;
            Ok(permit)
        })
    }

    fn wait_until<'a>(&'a self, hop: &'a Hop, until: SystemTime) -> Gating<'a, ()> {
        Box::pin(self.hand_over.wait_until(hop.url.as_str(), until))
    }

    fn unparsable_retry_after<'a>(
        &'a self,
        hop: &'a Hop,
        status: u16,
        value: &'a str,
    ) -> Gating<'a, ()> {
        Box::pin(
            self.hand_over
                .unparsable_retry_after(hop.url.as_str(), status, value),
        )
    }

    /// A handler's navigation is no crawl request's own send: it takes no
    /// token of its domain's sends, whichever hop it is. Once its sends
    /// are recorded, the hop marks the attempt's declared Effects sent
    /// before it goes out (ADR 0106's window).
    fn sending<'a>(&'a self, hop: &'a Hop, _lead: bool) -> Gating<'a, Result<(), Stop>> {
        Box::pin(async move {
            self.hand_over.sending(hop, false).await?;
            self.hand_over
                .run()
                .send_window
                .sending(Some(self.hand_over.lease.as_ref()), self.operation)
                .await
                .map_err(Stop::failed)
        })
    }

    fn answered<'a>(&'a self, hop: &'a Hop, latency: Duration) -> Gating<'a, ()> {
        Box::pin(self.hand_over.of_run.answered(hop, latency))
    }

    /// A handler's navigation records nothing in the Frontier.
    fn reached<'a>(&'a self, _hop: &'a Hop) -> Gating<'a, Result<(), Stop>> {
        Box::pin(std::future::ready(Ok(())))
    }
}

/// The error a navigation's chain ended with.
fn stopped(stop: Stop) -> CallError {
    match stop {
        Stop::Failed(failure) => failure.into_error(),
        // The navigation's gate refuses with an error, never a skip, and
        // the transport's egress refusal is answered as it is.
        Stop::Skipped(Skip { message, .. }) | Stop::RobotsTxtUnreachable { message, .. } => {
            CallError::new(
                &NAVIGATION_FAILED,
                message,
                &NavigationFailedDetails {
                    url: None,
                    error: None,
                },
            )
        }
        Stop::NotModified { .. } => CallError::new(
            &NAVIGATION_FAILED,
            "unexpected 304 Not Modified on a handler navigation",
            &NavigationFailedDetails {
                url: None,
                error: None,
            },
        ),
    }
}

/// `navigation_failed` for a navigation to `url` that could not start.
fn failed(url: &str, error: &impl std::fmt::Display) -> CallError {
    CallError::new(
        &NAVIGATION_FAILED,
        format!("The navigation to {url} could not start: {error}."),
        &NavigationFailedDetails {
            url: Some(url.to_owned()),
            error: None,
        },
    )
}
