//! RPC handlers for `crawl_request.kept_response` and
//! `crawl_request.kept_responses` (ADRs 0110 and 0121).

use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::{CallContext, CallError, Handler};
use goodfetch_fetch_tier::{FetchTiers, compile_kept_matcher, describe_kept_matcher};
use goodfetch_protocol::foxhound::crawl::{
    ATTEMPT_ENDED, CRAWL_REQUEST_KEPT_RESPONSE, CRAWL_REQUEST_KEPT_RESPONSES,
    CrawlRequestKeptResponseParams, CrawlRequestKeptResponses, CrawlRequestKeptResponsesParams,
    RESPONSES_NOT_KEPT, ResponsesNotKeptDetails,
};
use goodfetch_protocol::foxhound::fetch::{FETCH_KEPT_RESPONSES_URLS, FetchTier};
use goodfetch_protocol::page::PageResponse;
use goodfetch_protocol::settings::TIMEOUT_WAIT;

use crate::serving::Crawls;

/// The handlers of `crawl_request.kept_response` and
/// `crawl_request.kept_responses` on the live crawls of `crawls`, whose pages
/// `tiers` serve.
pub(crate) fn handlers(crawls: &Crawls, tiers: &FetchTiers) -> [Handler; 2] {
    let (waiting, listing) = (crawls.clone(), crawls.clone());
    let (wait_on, list_on) = (tiers.clone(), tiers.clone());
    [
        Handler::new(&CRAWL_REQUEST_KEPT_RESPONSE, move |params, context| {
            kept_response(params, context, waiting.clone(), wait_on.clone())
        }),
        Handler::new(&CRAWL_REQUEST_KEPT_RESPONSES, move |params, context| {
            kept_responses(params, context, listing.clone(), list_on.clone())
        }),
    ]
}

enum KeptTarget {
    Browser(goodfetch_fetch_tier::KeptResponses),
    DiscoveredApi,
}

struct ResolvedKept {
    live: crate::serving::LiveCrawl,
    active: crate::staging::ActivePage,
    target: KeptTarget,
}

async fn resolve_kept(
    crawls: &Crawls,
    tiers: &FetchTiers,
    run_id: &goodfetch_protocol::run::RunId,
    crawl_request_id: &str,
    lease_epoch: u64,
    operation: &'static str,
) -> Result<ResolvedKept, CallError> {
    let live = crawls
        .live(run_id)
        .await
        .ok_or_else(|| attempt_ended(run_id, crawl_request_id, lease_epoch, "run_closed"))?;
    let ended = || {
        attempt_ended(
            run_id,
            crawl_request_id,
            lease_epoch,
            live.staging.ended_reason(crawl_request_id, lease_epoch),
        )
    };
    let active = live
        .staging
        .active_page(crawl_request_id, lease_epoch)
        .ok_or_else(ended)?;
    if !active.keeps_responses {
        return Err(responses_not_kept(&active.label));
    }
    let target = match active.tier {
        FetchTier::DiscoveredApi => KeptTarget::DiscoveredApi,
        FetchTier::Browser | FetchTier::LightBrowser => KeptTarget::Browser(
            tiers
                .browser_kept_responses(&active.page_id)
                .ok_or_else(ended)?,
        ),
        FetchTier::Http | FetchTier::BrowserFetch | _ => {
            return Err(tiers.unserved_call(&active.page_id, operation));
        }
    };
    Ok(ResolvedKept {
        live,
        active,
        target,
    })
}

async fn kept_response(
    params: CrawlRequestKeptResponseParams,
    _context: CallContext,
    crawls: Crawls,
    tiers: FetchTiers,
) -> Result<PageResponse, CallError> {
    let resolved = resolve_kept(
        &crawls,
        &tiers,
        &params.run_id,
        &params.crawl_request_id,
        params.lease_epoch,
        CRAWL_REQUEST_KEPT_RESPONSE.name,
    )
    .await?;
    let pattern = compile_kept_matcher(&params.url)?;
    let run_settings = resolved.live.run.browser.identity.settings();
    let scope_wait = Deadline::of_resolved(
        run_settings.map(goodfetch_engine::settings::RunSettings::resolved),
        &TIMEOUT_WAIT,
    );
    let deadline = Deadline::of_call(&scope_wait, &TIMEOUT_WAIT, params.timeout)?;
    let clock = resolved.live.run.browser.identity.clock();
    let matcher_text = describe_kept_matcher(&params.url);
    let mut ended = resolved.active.ended;
    match resolved.target {
        KeptTarget::Browser(kept) => {
            kept.wait(
                &pattern,
                &matcher_text,
                deadline.as_ref(),
                &clock,
                async move {
                    let _ = ended.wait_for(|done| *done).await;
                },
            )
            .await
        }
        KeptTarget::DiscoveredApi => {
            let page_id = &resolved.active.page_id;
            let replayed = tiers.replayed_kept_response(page_id, &pattern);
            if let Some(limit) = deadline {
                tokio::select! {
                    biased;
                    _ = ended.wait_for(|done| *done) => Err(attempt_ended(
                        &params.run_id,
                        &params.crawl_request_id,
                        params.lease_epoch,
                        resolved.live.staging.ended_reason(&params.crawl_request_id, params.lease_epoch),
                    )),
                    answered = replayed => answered,
                    () = clock.sleep(limit.duration()) => Err(tiers.unserved_wait(
                        page_id,
                        CRAWL_REQUEST_KEPT_RESPONSE.name,
                    )),
                }
            } else {
                tokio::select! {
                    biased;
                    _ = ended.wait_for(|done| *done) => Err(attempt_ended(
                        &params.run_id,
                        &params.crawl_request_id,
                        params.lease_epoch,
                        resolved.live.staging.ended_reason(&params.crawl_request_id, params.lease_epoch),
                    )),
                    answered = replayed => answered,
                }
            }
        }
    }
}

async fn kept_responses(
    params: CrawlRequestKeptResponsesParams,
    _context: CallContext,
    crawls: Crawls,
    tiers: FetchTiers,
) -> Result<CrawlRequestKeptResponses, CallError> {
    let resolved = resolve_kept(
        &crawls,
        &tiers,
        &params.run_id,
        &params.crawl_request_id,
        params.lease_epoch,
        CRAWL_REQUEST_KEPT_RESPONSES.name,
    )
    .await?;
    let filter = params.url.as_ref().map(compile_kept_matcher).transpose()?;
    let responses = match resolved.target {
        KeptTarget::Browser(kept) => kept.list(filter.as_ref()),
        KeptTarget::DiscoveredApi => {
            let mut ended = resolved.active.ended;
            tokio::select! {
                biased;
                _ = ended.wait_for(|done| *done) => return Err(attempt_ended(
                    &params.run_id,
                    &params.crawl_request_id,
                    params.lease_epoch,
                    resolved.live.staging.ended_reason(&params.crawl_request_id, params.lease_epoch),
                )),
                answered = tiers.replayed_kept_responses(&resolved.active.page_id, filter.as_ref()) => answered?,
            }
        }
    };
    Ok(CrawlRequestKeptResponses { responses })
}

fn attempt_ended(
    run_id: &goodfetch_protocol::run::RunId,
    crawl_request_id: &str,
    lease_epoch: u64,
    reason: &'static str,
) -> CallError {
    CallError::new(
        &ATTEMPT_ENDED,
        format!(
            "Attempt {lease_epoch} of crawl request `{crawl_request_id}` of the crawl `{run_id}` already ended ({reason}), so no kept response can be read."
        ),
        &serde_json::json!({
            "crawl_request_id": crawl_request_id,
            "reason": reason,
        }),
    )
}

fn responses_not_kept(label: &str) -> CallError {
    let setting = FETCH_KEPT_RESPONSES_URLS.name;
    let fix = format!("set `{setting}` on the Label `{label}` or on the Run");
    CallError::new(
        &RESPONSES_NOT_KEPT,
        format!("The Label `{label}` keeps no responses (`{setting}` is empty): {fix}."),
        &ResponsesNotKeptDetails {
            label: label.to_owned(),
            fix,
        },
    )
}
