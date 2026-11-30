//! The fetch suite's cases (spec #579; ADRs 0020 and 0093), which need a
//! crawl and so run on Foxhound's executable (ADR 0094): a crawl request
//! under `fetch.tier: http` is fetched by the engine over HTTP, its content
//! coding decoded, and its handler, the harness, is handed a page served
//! from the document, which `page.formats` reads; the site sees one
//! request for the page, beside the robots.txt the crawl reads (ADR 0086).
//! The harness names the crawl's operations by their wire names, since
//! only `goodfetch-protocol` names its Foxhound module (ADR 0099).
//! The page is the `content-coding` family's gzip page, over plain HTTP.
//! The fetch edge cases of the `http` tier (ADR 0118) are `edge`'s, those
//! of its redirect chains `chain`'s, and its Response cache cases (ADR
//! 0046) `cached`'s, those of the cache's bounds `bounded`'s and those of
//! its upkeep `upkeep`'s.

use goodfetch_protocol::connection::CLOSED;
use goodfetch_protocol::page::PAGE_FORMATS;
use goodfetch_protocol::run::RUN_FINISH;
use serde_json::{Value, json};

use super::{Checks, Site};
use crate::protocol::connection::{Connection, Gone};
use crate::protocol::foxhound::{CRAWL_REQUEST_HANDLE, CRAWL_START};
use crate::protocol::target::{DEADLINE, EngineTarget};

mod bounded;
pub(super) mod cached;
mod chain;
mod edge;
pub(super) mod recording;
mod upkeep;

/// The task whose page the crawl fetches: labelled `gzip`.
const TASK: &str = "content-coding/8";

/// The text the page holds once decoded.
const TEXT: &str = "Content coding page 8, decoded once and as labelled.";

/// A case of the fetch suite, by its ID in its case list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Case {
    HttpTierHandsTheDocumentOnAPage,
    CutBodiesFailTheirAttempt,
    Http2CutBodyFailsItsAttempt,
    CloseDelimitedBodyIsWhole,
    UnprocessedRequestIsResent,
    RedirectLoopCostsItsCountAndOne,
    RedirectsSendTheFetchMethods,
    AuthorizationDroppedAcrossOrigins,
    OtherRedirectsAreNotOk,
    HopsGoThroughTheGate,
    HopsGoThroughTheFrontier,
    RefusedHopsEndSkipped,
    RedirectRetryAfter,
    HeldPastTheBoundAreRetried,
    RefreshStubs,
    CacheOffReachesTheSite,
    FreshResponseIsServed,
    StaleResponseIsRevalidated,
    VaryCookieIsKeyed,
    RevalidatePostReachesTheSite,
    ReplayServesAJsonPost,
    ReplayServesAFormPost,
    SizeCapEvictsTheLeastRecentlyUsed,
    AgeCeilingServesNothingOlder,
    LowStorageStoresNothingNew,
    CriticalStorageStartsNoRun,
    DiscardDeletesTheRunsEntries,
    VerifyReportsATamperedBody,
    PartitionClearLeavesTheOthersServed,
    DomainClearLeavesTheOthersServed,
    DomainErasureDeletesDomainAndSubdomains,
    ReplaysProvingGroundCrawl,
    PolitenessUnchangedAndRobotsFromFile,
    MissingCrawlRequestNotRecorded,
}

impl Case {
    const CASES: &[(&str, Self)] = &[
        (
            "a-request-fetched-over-http-hands-its-handler-the-document-on-a-page",
            Self::HttpTierHandsTheDocumentOnAPage,
        ),
        (
            "a-cut-body-fails-its-attempt-with-response-truncated-and-never-reaches-the-handler",
            Self::CutBodiesFailTheirAttempt,
        ),
        (
            "an-http2-cut-body-fails-its-attempt-with-response-truncated-and-never-reaches-the-handler",
            Self::Http2CutBodyFailsItsAttempt,
        ),
        (
            "a-body-its-connections-close-delimits-reaches-the-handler-whole",
            Self::CloseDelimitedBodyIsWhole,
        ),
        (
            "a-request-the-site-never-processed-is-sent-once-more-and-counted-nowhere",
            Self::UnprocessedRequestIsResent,
        ),
        (
            "a-redirect-loop-fails-with-too-many-redirects-at-a-cost-of-fetch-redirect-max-and-one-requests",
            Self::RedirectLoopCostsItsCountAndOne,
        ),
        (
            "each-redirect-status-sends-its-next-hop-with-the-method-and-body-fetch-specifies",
            Self::RedirectsSendTheFetchMethods,
        ),
        (
            "an-authorization-header-is-dropped-across-origins-and-kept-on-the-same-origin",
            Self::AuthorizationDroppedAcrossOrigins,
        ),
        (
            "a-3xx-fetch-does-not-follow-fails-with-response-not-ok-unless-crawl-handle-statuses-lists-it",
            Self::OtherRedirectsAreNotOk,
        ),
        (
            "each-redirect-hop-goes-through-the-navigation-gate",
            Self::HopsGoThroughTheGate,
        ),
        (
            "a-redirect-to-an-admitted-key-or-out-of-scope-ends-skipped",
            Self::HopsGoThroughTheFrontier,
        ),
        (
            "a-redirect-the-scope-the-domain-policy-or-the-address-check-refuses-ends-skipped-live",
            Self::RefusedHopsEndSkipped,
        ),
        (
            "a-redirects-retry-after-delays-its-next-hop-or-past-the-bound-fails-with-response-unavailable",
            Self::RedirectRetryAfter,
        ),
        (
            "requests-held-past-politeness-retry-after-max-end-failed-and-retry-failed-re-admits-them",
            Self::HeldPastTheBoundAreRetried,
        ),
        (
            "a-refresh-stub-within-fetch-refresh-max-delay-hands-the-handler-its-target",
            Self::RefreshStubs,
        ),
        (
            "with-cache-mode-off-every-request-reaches-the-site",
            Self::CacheOffReachesTheSite,
        ),
        (
            "a-fresh-response-is-served-from-the-cache-with-no-request",
            Self::FreshResponseIsServed,
        ),
        (
            "a-stale-response-is-revalidated-and-a-304-serves-its-stored-body",
            Self::StaleResponseIsRevalidated,
        ),
        (
            "a-response-varying-on-cookie-is-served-only-for-its-cookie",
            Self::VaryCookieIsKeyed,
        ),
        (
            "under-revalidate-a-post-reaches-the-site-each-time",
            Self::RevalidatePostReachesTheSite,
        ),
        (
            "replay-serves-a-post-again-to-the-same-json-in-another-key-order",
            Self::ReplayServesAJsonPost,
        ),
        (
            "replay-serves-a-form-post-again-to-its-fields-in-another-order-each-names-values-in-theirs",
            Self::ReplayServesAFormPost,
        ),
        (
            "past-cache-max-size-the-least-recently-used-entries-leave-and-the-bodies-kept-stay-within-it",
            Self::SizeCapEvictsTheLeastRecentlyUsed,
        ),
        (
            "an-entry-older-than-cache-max-age-ceiling-is-served-in-no-mode",
            Self::AgeCeilingServesNothingOlder,
        ),
        (
            "at-the-low-storage-level-nothing-new-is-stored-and-what-is-held-is-served",
            Self::LowStorageStoresNothingNew,
        ),
        (
            "at-the-critical-storage-level-no-run-starts-and-nothing-held-is-lost",
            Self::CriticalStorageStartsNoRun,
        ),
        (
            "discarding-a-run-deletes-its-cache-entries-and-no-other-runs",
            Self::DiscardDeletesTheRunsEntries,
        ),
        (
            "cache-verify-reports-an-entry-whose-body-was-tampered-with",
            Self::VerifyReportsATamperedBody,
        ),
        (
            "cache-clear-of-a-partition-leaves-the-other-entries-served",
            Self::PartitionClearLeavesTheOthersServed,
        ),
        (
            "cache-clear-of-a-domain-leaves-the-other-domains-entries-served",
            Self::DomainClearLeavesTheOthersServed,
        ),
        (
            "erasing-a-domain-deletes-its-entries-and-subdomains-and-leaves-no-canary",
            Self::DomainErasureDeletesDomainAndSubdomains,
        ),
        (
            "a-replaying-crawl-visits-the-same-pages-and-commits-the-same-records-with-the-proving-ground-receiving-nothing",
            Self::ReplaysProvingGroundCrawl,
        ),
        (
            "a-replaying-crawl-takes-no-politeness-delay-or-backoff-leaves-shared-politeness-unchanged-and-reads-robots-txt-from-the-file",
            Self::PolitenessUnchangedAndRobotsFromFile,
        ),
        (
            "a-crawl-request-the-recording-lacks-ends-as-response-not-recorded-and-is-listed-in-the-report",
            Self::MissingCrawlRequestNotRecorded,
        ),
    ];

    /// The case `id` names, if it is one of the fetch suite's.
    pub(super) fn from_id(id: &str) -> Option<Self> {
        Self::CASES
            .iter()
            .find_map(|&(name, case)| (name == id).then_some(case))
    }

    /// Runs the case on `connection` against `site`, the target's
    /// Goodfetch home `home`, if known, holding the user configuration the
    /// bounds cases set and the body file the verify case changes.
    pub(super) fn run(
        self,
        connection: &mut Connection,
        target: &EngineTarget,
        site: &Site,
        checks: &mut Checks,
    ) -> Result<(), Gone> {
        let home = target.environment.get("GOODFETCH_HOME").map(String::as_str);
        match self {
            Self::HttpTierHandsTheDocumentOnAPage => http_tier(connection, site, checks),
            Self::CutBodiesFailTheirAttempt => edge::cut_bodies(connection, site, checks),
            Self::Http2CutBodyFailsItsAttempt => {
                edge::cut_body_http2(connection, home, site, checks)
            }
            Self::CloseDelimitedBodyIsWhole => edge::close_delimited(connection, site, checks),
            Self::UnprocessedRequestIsResent => edge::resent(connection, site, checks),
            Self::RedirectLoopCostsItsCountAndOne => chain::redirect_loop(connection, site, checks),
            Self::RedirectsSendTheFetchMethods => chain::redirect_methods(connection, site, checks),
            Self::AuthorizationDroppedAcrossOrigins => {
                chain::redirect_authorization(connection, home, site, checks)
            }
            Self::OtherRedirectsAreNotOk => chain::not_followed(connection, site, checks),
            Self::HopsGoThroughTheGate => chain::gated_hops(connection, site, checks),
            Self::HopsGoThroughTheFrontier => chain::frontier_hops(connection, site, checks),
            Self::RefusedHopsEndSkipped => chain::refused_hops(connection, site, checks),
            Self::RedirectRetryAfter => chain::redirect_retry_after(connection, site, checks),
            Self::HeldPastTheBoundAreRetried => edge::held_past_the_bound(connection, site, checks),
            Self::RefreshStubs => chain::refresh_stubs(connection, site, checks),
            Self::CacheOffReachesTheSite => cached::off(connection, site, checks),
            Self::FreshResponseIsServed => cached::fresh(connection, site, checks),
            Self::StaleResponseIsRevalidated => cached::stale(connection, site, checks),
            Self::VaryCookieIsKeyed => cached::vary_cookie(connection, site, checks),
            Self::RevalidatePostReachesTheSite => cached::revalidate_post(connection, site, checks),
            Self::ReplayServesAJsonPost => cached::replay_json(connection, site, checks),
            Self::ReplayServesAFormPost => cached::replay_form(connection, site, checks),
            Self::SizeCapEvictsTheLeastRecentlyUsed => {
                bounded::size_cap(connection, home, site, checks)
            }
            Self::AgeCeilingServesNothingOlder => {
                bounded::age_ceiling(connection, home, site, checks)
            }
            Self::LowStorageStoresNothingNew => {
                bounded::low_storage(connection, home, site, checks)
            }
            Self::CriticalStorageStartsNoRun => {
                bounded::critical_storage(connection, home, site, checks)
            }
            Self::DiscardDeletesTheRunsEntries => upkeep::discard(connection, site, checks),
            Self::VerifyReportsATamperedBody => upkeep::verify(connection, home, site, checks),
            Self::PartitionClearLeavesTheOthersServed => {
                upkeep::partition_clear(connection, site, checks)
            }
            Self::DomainClearLeavesTheOthersServed => {
                upkeep::domain_clear(connection, site, checks)
            }
            Self::DomainErasureDeletesDomainAndSubdomains => {
                upkeep::domain_erasure(connection, target, site, checks)
            }
            Self::ReplaysProvingGroundCrawl => {
                recording::replays_proving_ground_crawl(connection, home, site, checks)
            }
            Self::PolitenessUnchangedAndRobotsFromFile => {
                recording::politeness_unchanged_and_robots_from_file(connection, home, site, checks)
            }
            Self::MissingCrawlRequestNotRecorded => {
                recording::missing_request_fails_not_recorded_and_reports(
                    connection, home, site, checks,
                )
            }
        }
    }
}

/// The page's plain HTTP URL.
fn page_url(site: &Site) -> Option<String> {
    site.start_url(TASK)
        .map(|url| url.replacen("https://", "http://", 1))
}

/// The request target `url` names: its path and query.
fn target_of(url: &str) -> Option<&str> {
    let (_, rest) = url.split_once("://")?;
    rest.find('/').map(|slash| &rest[slash..])
}

/// A crawl of the page under `fetch.tier: http`: the handler request names
/// the tier and a page whose Markdown holds the page's decoded text; the
/// Proving ground saw one request for it. The site's robots.txt, which the
/// crawl also reads (ADR 0086), is not a request for the page.
fn http_tier(connection: &mut Connection, site: &Site, checks: &mut Checks) -> Result<(), Gone> {
    let run_id = "conformance-fetch-tier-http";
    let url = page_url(site);
    checks.check(
        format!("the Proving ground serves task `{TASK}`"),
        url.is_some(),
    );
    let Some(url) = url else {
        return Ok(());
    };
    let settings = site.mapped(&json!({ "fetch": { "tier": "http" } }), connection);
    let id = connection.request(
        CRAWL_START,
        &json!({
            "run_id": run_id,
            "seeds": [{ "url": url, "label": "page" }],
            "labels": { "page": {} },
            "settings": settings,
        }),
    )?;
    let answer = connection.answer(id)?;
    checks.check(
        "`crawl.start` starts a new Run",
        answer.message["result"]["started_as"] == json!("new"),
    );
    let mut queued = answer.others.into_iter();
    let handle = match queued.next() {
        Some(message) => message,
        None => connection.next_within(DEADLINE)?,
    };
    let params = &handle["params"];
    checks.check(
        "the handler is asked to handle the request",
        handle["method"] == json!(CRAWL_REQUEST_HANDLE)
            && params["crawl_request"]["url"] == json!(url),
    );
    checks.check(
        "the handler request names the `http` tier",
        params["tier"] == json!("http"),
    );
    let page_id = params["page_id"].clone();
    checks.check(
        "the handler request names the page served from the document",
        page_id.is_string(),
    );
    let read = connection.request(
        PAGE_FORMATS.name,
        &json!({ "page_id": page_id, "formats": { "markdown": true } }),
    )?;
    let formats = connection.answer(read)?.message;
    let markdown = formats["result"]["markdown"].as_str().unwrap_or_default();
    checks.check(
        "`page.formats` reads the page's decoded document",
        formats["result"]["url"] == json!(url) && markdown.contains(TEXT),
    );
    connection.reply(&handle["id"], &json!({}))?;
    let finish = connection.request(RUN_FINISH.name, &json!({ "run_id": run_id }))?;
    let finished = connection.answer(finish)?.message;
    checks.check(
        "the Run finishes",
        finished["result"]["lifecycle"] == json!("finished"),
    );
    let requests = site.received_requests();
    let target = target_of(&url);
    let seen = requests
        .of_the_case()
        .filter(|request| {
            request.task.as_deref() == Some(TASK) && Some(request.target.as_str()) == target
        })
        .count();
    checks.check("the site saw one request for the page", seen == 1);
    let closed = connection.request(
        PAGE_FORMATS.name,
        &json!({ "page_id": page_id, "formats": { "markdown": true } }),
    )?;
    let closed: Value = connection.answer(closed)?.message;
    checks.check(
        "the page is closed once its attempt ended",
        closed["error"]["data"]["code"] == CLOSED.name,
    );
    Ok(())
}
