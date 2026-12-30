//! Shared tier-driver helpers: handle-parameter assembly, redirect/content-type
//! checks, Page check helpers, address checks, decoy traps, Lightpanda
//! unsent-request escalation, and Run-trace Provenance recording.

use std::sync::Arc;

use goodfetch_engine::CallError;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_fetch_tier::{
    Chosen, FetchTiers, HandOver, HttpTier, Judged, Redirected, RemovedFields, Unfollowed,
    light_browser_unsent,
};
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::crawl::CrawlRequestHandleParams;
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::hook::CrawlHookStage;
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::foxhound::provenance::{
    CertificateExceptionMark, EncodingProvenance, ResponseOrigin, TierProvenance,
};
use goodfetch_protocol::foxhound::session_pool::ServingSession;
use goodfetch_protocol::page::{PageId, PageResponse};
use goodfetch_protocol::settings::page_check::PageCheck;
use goodfetch_protocol::site_preferences::{Purpose, ResponseSitePreferences};

use super::super::super::failure::AttemptFailure;
use super::super::decoy;
use super::super::site_preferences;
use super::super::{Answer, Tiering, Unserved, failed, run_page_check};
use super::document::unfollowed_to_unserved;
use super::{AttemptCtx, RunSession, TierOutcome, TierStep};
use crate::crawl_run::CrawlRun;
use crate::lease::WorkItemLease;
use crate::work_items::{Fetched, Leased};

/// Builds `crawl_request.handle` parameters for an attempt on `tier` and
/// `page_id` with its document `response`.
pub(super) fn build_handle_params(
    run: &CrawlRun,
    leased: &Leased,
    session: &ServingSession,
    tier: FetchTier,
    page_id: PageId,
    response: Option<PageResponse>,
) -> CrawlRequestHandleParams {
    CrawlRequestHandleParams {
        run_id: run.identity().id().clone(),
        crawl_request: leased.crawl_request.clone(),
        attempt: leased.attempt,
        lease_epoch: leased.lease_epoch,
        session: session.clone(),
        tier,
        page_id,
        response,
    }
}

/// Checks whether a redirected browser or `light_browser` navigation reached an
/// already-visited final URL via [`HopChecks::reached`] (ADR 0120); closes
/// `page_id` and returns the followed redirects when duplicate.
pub(super) async fn check_browser_reached_page(
    tiers: &FetchTiers,
    hand_over: &Arc<HandOver>,
    page_id: &PageId,
    response: Option<&PageResponse>,
) -> Option<Arc<[Redirected]>> {
    let redirects = hand_over.browser_redirects();
    if redirects.is_empty() {
        return None;
    }
    if let Some(response) = response
        && let Some(hop) = hand_over.browser_final_hop(&response.url)
        && let Ok(goodfetch_frontier::Hop::Duplicate) = hand_over.of_run.hops.reached(hop).await
    {
        tiers.close_browser(page_id).await;
        return Some(redirects);
    }
    None
}

/// The skip of the attempt whose browser page `page_id` the interception
/// stopped at its crawl request's own document, of a type its Label's
/// `crawl.content_types` does not take, before anything read its body
/// (ADR 0119): the page is closed and the request ends `skipped` with
/// `content_type`, as on the document tiers. `None` for any other page.
pub(super) async fn refused_type(
    tiers: &FetchTiers,
    page_id: &PageId,
    run: &RunIdentity,
    leased: &Leased,
) -> Option<Answer> {
    let refused = tiers.browser_refused(page_id)?;
    tracing::debug!(
        run_id = %run.id(),
        work_item = %leased.crawl_request.id,
        content_type = refused,
        "the browser's interception stopped a document of a type its Label does not take"
    );
    tiers.close_browser(page_id).await;
    Some(Answer::Refused(SkipReason::ContentType))
}

/// The encoding the browser read the request's own document of its page
/// `page_id` in, as its navigation's `response` names it,
/// `document.characterSet`, and where ADR 0119's order found it at the
/// interception.
pub(super) fn read_by_browser(
    tiers: &FetchTiers,
    page_id: &PageId,
    response: Option<&PageResponse>,
) -> Option<EncodingProvenance> {
    tiers.browser_encoding(
        page_id,
        response.and_then(|response| response.encoding.as_deref()),
    )
}

/// Address and `mark_robots_txt_ignored` checks run before a browser page
/// opens for the attempt (issue 1649).
pub(in super::super) async fn check_browser_start(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    rewritten_url: Option<&goodfetch_frontier::ParsedUrl>,
) -> Result<(), Answer> {
    let needs_address = session.http.is_some_and(|http| !http.replaying());
    let needs_robots = ctx
        .hand_over
        .of_run
        .site_preferences
        .marks_robots_txt_ignored();
    if !needs_address && !needs_robots {
        return Ok(());
    }
    let (run, leased, lease) = (ctx.run, ctx.leased, ctx.lease);
    let parsed = rewritten_url
        .cloned()
        .or_else(|| leased.parsed_url(run.identity().metrics().counted_work()));
    let Some(url) = parsed.as_ref() else {
        return Ok(());
    };
    if let Some(http) = session.http
        && needs_address
    {
        tokio::select! {
            biased;
            checked = address_check(run.identity(), http, leased, url.as_url()) => checked?,
            _ = lease.ended() => return Err(Answer::LeaseEnded),
        }
    }
    if needs_robots {
        tokio::select! {
            biased;
            judged = site_preferences::site_preferences_judged(
                ctx.site_pref_target(),
                goodfetch_fetch_tier::Request::CrawlRequest,
                url.as_url(),
            ) => {
                judged?;
            }
            _ = lease.ended() => return Err(Answer::LeaseEnded),
        }
    }
    Ok(())
}

pub(super) fn light_redirects_lesson(
    ctx: &AttemptCtx<'_>,
    answer: &Answer,
    hand_over: &HandOver,
    how: Chosen,
) -> Option<goodfetch_frontier::Lesson> {
    if !matches!(answer, Answer::Handled(_))
        || matches!(how, Chosen::Sample(_))
        || ctx.leased.is_revisit
    {
        return None;
    }
    ctx.lessons.redirects(&hand_over.browser_redirects())
}

pub(super) fn note_redirects(ctx: &AttemptCtx<'_>, redirects: &[Redirected], how: Chosen) {
    if matches!(how, Chosen::Sample(_)) || ctx.leased.is_revisit || redirects.is_empty() {
        return;
    }
    ctx.lessons.skipped(redirects);
}

pub(super) fn map_browser_open_error(
    ctx: &AttemptCtx<'_>,
    hand_over: &HandOver,
    error: &CallError,
    tier: FetchTier,
) -> Unserved {
    if let Some(stop) = hand_over.take_browser_stop() {
        return unfollowed_to_unserved(
            ctx,
            Unfollowed {
                stop,
                redirects: hand_over.browser_redirects(),
            },
            tier,
        );
    }
    if error.code() == goodfetch_protocol::egress::EGRESS_REFUSED.name {
        return Unserved {
            answer: Answer::Refused(SkipReason::DomainPolicy),
            redirects: hand_over.browser_redirects(),
            sent_at: None,
            revisit_meta: None,
        };
    }
    Unserved::from(failed(error))
}

/// The request stages before a fetch, the navigation's too when it
/// `navigates` (ADR 0104).
pub(super) fn before_fetch(navigates: bool) -> &'static [CrawlHookStage] {
    if navigates {
        &[
            CrawlHookStage::BeforeRequest,
            CrawlHookStage::BeforeNavigation,
        ]
    } else {
        &[CrawlHookStage::BeforeRequest]
    }
}

/// The stages after a fetch: after response when it `responded`, after
/// navigation when it `navigated` (ADR 0104).
pub(super) fn after_fetch(responded: bool, navigated: bool) -> &'static [CrawlHookStage] {
    match (responded, navigated) {
        (true, true) => &[
            CrawlHookStage::AfterResponse,
            CrawlHookStage::AfterNavigation,
        ],
        (true, false) => &[CrawlHookStage::AfterResponse],
        (false, true) => &[CrawlHookStage::AfterNavigation],
        (false, false) => &[],
    }
}

/// Under `auto`, escalates (or skips a light sample for) a request that
/// Lightpanda cannot send (non-GET method, body, or custom/secret headers).
pub(super) fn light_browser_unsent_auto(
    request: &goodfetch_protocol::foxhound::crawl::CrawlRequest,
    hand_over: &HandOver,
    how: Chosen,
    outcome: &mut TierOutcome,
) -> Option<TierStep> {
    let call = light_browser_unsent(request).or_else(|| {
        hand_over
            .has_secret_headers()
            .then_some("crawl_request.headers")
    })?;
    let message = "Lightpanda cannot send headers added by before_request Hooks.";
    if matches!(how, Chosen::Sample(_)) {
        outcome.answer = Answer::failed(AttemptFailure::named(
            goodfetch_protocol::foxhound::fetch::BROWSER_REQUIRED.name,
            false,
            message.to_owned(),
        ));
        return Some(TierStep::Ended(std::mem::replace(
            outcome,
            TierOutcome::empty(),
        )));
    }
    Some(TierStep::Completed(escalated_unhandled(
        std::mem::replace(outcome, TierOutcome::empty()),
        goodfetch_protocol::foxhound::fetch::BROWSER_REQUIRED.name,
        message,
        call,
    )))
}

pub(super) fn escalated_unhandled(
    mut outcome: TierOutcome,
    code: &str,
    message: &str,
    call: &'static str,
) -> TierOutcome {
    outcome.answer = Answer::failed(AttemptFailure::named(code, false, message.to_owned()));
    outcome.escalated = Some(call);
    outcome.has_document = true;
    outcome.encoding = None;
    outcome.url = None;
    outcome.removed_fields = RemovedFields::EMPTY;
    outcome.lesson = None;
    outcome
}

/// How the served page `page_id` fares against the Page check of its
/// request's Label, else the Run's (ADR 0093).
pub(in super::super) async fn judged(
    run: &RunIdentity,
    tiering: &Tiering,
    page_id: &PageId,
) -> Option<Judged> {
    let check = tiering.page_check.clone().or_else(|| run_page_check(run));
    judged_with(&tiering.tiers, page_id, check.as_ref()).await
}

/// How the served page `page_id` fares against the already-resolved Page check
/// `check` of its request's Label, else the Run's (ADR 0093).
pub(in super::super) async fn judged_with(
    tiers: &FetchTiers,
    page_id: &PageId,
    check: Option<&PageCheck>,
) -> Option<Judged> {
    match check {
        Some(check) if !check.off => tiers.judge(page_id, check).await,
        _ => Some(Judged::Passed),
    }
}

/// Judges `leased`'s URL by the address check of `http`'s connections
/// before anything is sent for it, its robots.txt included (ADR 0017).
pub(in super::super) async fn address_check(
    run: &RunIdentity,
    http: &HttpTier,
    leased: &Leased,
    url: &url::Url,
) -> Result<(), Answer> {
    if http.replaying() {
        return Ok(());
    }
    http.address_check().check(url).await.map_err(|refused| {
        tracing::debug!(
            run_id = %run.id(),
            work_item = %leased.crawl_request.id,
            %refused,
            "the address check refused a crawl request before anything was sent"
        );
        Answer::Refused(SkipReason::DomainPolicy)
    })
}

/// The ending of `leased`'s request on a browser tier when it was added
/// through a link its served document's markup hides (ADR 0035).
pub(in super::super) fn reached_through_trap(leased: &Leased) -> Option<Answer> {
    leased
        .trap_link_suspected
        .then(|| decoy::reached_through_trap(&leased.crawl_request.url))
}

/// Records a Block cause classified on a crawl request in the Run's
/// Provenance log (ADRs 0021, 0023 and 0035; spec #600).
pub(in super::super) async fn record_block(
    trace: &RunTrace,
    leased: &Leased,
    session: &ServingSession,
    cause: &BlockCause,
) {
    if !trace.logs_provenance() {
        return;
    }
    let entry = serde_json::json!({
        "action": "block",
        "crawl_request_id": leased.crawl_request.id,
        "url": leased.crawl_request.url,
        "cause": cause.as_str(),
        "session": session.id.0,
        "proxy_tier": session.proxy_tier.as_str(),
    });
    if let Err(error) = trace.provenance(entry).await {
        tracing::warn!(%error, "a block entry of the Run trace cannot be written");
    }
}

pub(super) struct RecordTierArgs<'a> {
    pub(super) trace: &'a RunTrace,
    pub(super) leased: &'a Leased,
    pub(super) lease: &'a WorkItemLease,
    pub(super) tier: TierProvenance,
    pub(super) no_wall_test: bool,
    pub(super) encoding: Option<EncodingProvenance>,
    pub(super) certificate_exception: Option<CertificateExceptionMark>,
    pub(super) origin: Option<ResponseOrigin>,
    pub(super) purpose: Purpose,
    pub(super) site_preferences: Option<ResponseSitePreferences>,
}

/// Records in the Run's Provenance the `tier` of `leased`'s attempt and
/// how it came there, and notes it on `lease` for Record Provenance.
pub(super) async fn record_tier(args: RecordTierArgs<'_>) {
    let RecordTierArgs {
        trace,
        leased,
        lease,
        tier,
        no_wall_test,
        encoding,
        certificate_exception,
        origin,
        purpose,
        site_preferences,
    } = args;
    let site_preferences = site_preferences.filter(|prefs| !prefs.is_empty());
    let encoding = goodfetch_fetch_tier::record_tier(
        trace,
        goodfetch_fetch_tier::TierRecord {
            request_id: &leased.crawl_request.id,
            label: &leased.crawl_request.label,
            tier: &tier,
            no_wall_test,
            encoding,
            origin: origin.as_ref(),
            purpose,
            site_preferences: site_preferences.as_ref(),
        },
    )
    .await;
    lease.fetched(Fetched {
        tier: Some(tier),
        encoding,
        certificate_exception,
        origin,
        robots_txt: None,
        purpose: Some(purpose),
        site_preferences,
        final_url: None,
    });
}
