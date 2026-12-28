//! Document-tier attempt execution (`http`, `browser_fetch`,
//! `discovered_api`, and transport-only in-memory `light_browser`).

use std::sync::Arc;

use goodfetch_engine::CallError;
use goodfetch_fetch_tier::{
    Chosen, FetchTiers, HandOver, HttpTier, Judged, PAGE_CHECK_CALL, PageFacts, RemovedFields,
    Request, Requester, Stop, TierChoice, Unfollowed, tier_provenance,
};
use goodfetch_frontier::revisit::RevisitHeaders;
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::crawl::ATTEMPT_ENDED;
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::progress::InFlightPhase;
use goodfetch_protocol::foxhound::provenance::TierProvenance;
use goodfetch_protocol::page::{LOGGED_OUT, PageId};
use goodfetch_session_pool::escalation::Action;

use super::super::super::document_answer::Document;
use super::super::hook_call::{self, BeforeRequestChanges};
use super::super::site_preferences;
use super::super::{Answer, BLOCKED, PAGE_CHECK_FAILED, PageRead, RevisitMeta, Tiering, Unserved};
use super::super::{failed, fetch_failed, run_page_check};
use super::{
    AttemptCtx, Found, HttpFetch, RecordTierArgs, RunSession, Served, TierOutcome, TierStep,
    address_check, after_fetch, before_fetch, escalated_call, escalated_unhandled, judged_with,
    light_browser_unsent_auto, on_light, record_block, record_tier,
};
use crate::run_state::Asking;

struct EndedUnhandledArgs<'a> {
    tiering: &'a Tiering,
    page_id: &'a PageId,
    facts: &'a PageFacts,
    choice: &'a TierChoice,
    how: Chosen,
    recorded: &'a TierProvenance,
    no_wall_test: bool,
}

/// One run on the `http` tier (or `light_browser` routed to [`on_light`] when
/// backed by a browser): its origin's robots.txt read and its document
/// fetched under the lease, the tier recorded as `how` says, the page judged
/// by its Label's Page check, else the Run's (ADR 0093), its lesson then
/// noted with the Frontier unless the run is a sample's, and the handler
/// given a page served from it, closed once it answered.
#[expect(
    clippy::too_many_lines,
    reason = "single document-tier attempt lifecycle from before_request Hooks through fetch, after_response, and page_ready"
)]
pub(in super::super) async fn on_http(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    tiering: &Tiering,
    http: &HttpTier,
    fetch: HttpFetch<'_>,
    how: Chosen,
    permit: &mut Option<Asking>,
) -> TierStep {
    let HttpFetch {
        choice,
        plan,
        no_wall_test,
    } = fetch;
    if choice.tier == FetchTier::LightBrowser && tiering.tiers.light_uses_browser() {
        return on_light(
            ctx,
            session,
            super::LightRunArgs {
                tiering,
                http,
                choice,
                no_wall_test,
                how,
            },
            permit,
        )
        .await;
    }
    let mut outcome = TierOutcome::empty();
    let (run, leased) = (ctx.run, ctx.leased);
    let tiers = &tiering.tiers;
    let hand_over = ctx.hand_over;
    let http = &session.client(ctx, tiers, http);
    // Lightpanda navigates to the request's URL; the other tiers fetch
    // it (ADR 0104).
    let navigates = choice.tier == FetchTier::LightBrowser;
    let before_request = match Box::pin(ctx.ended_in(
        before_fetch(navigates),
        hook_call::StageContext::before_tier(&choice.tier),
        permit,
        None,
    ))
    .await
    {
        Ok(before) => {
            outcome.rewritten_url = before.as_ref().and_then(|c| c.url.clone());
            before
        }
        Err((ended, rewritten_url)) => {
            outcome.answer = ended;
            outcome.rewritten_url = rewritten_url;
            return TierStep::Ended(outcome);
        }
    };
    // Lightpanda cannot send headers or before_request Hook secret headers;
    // under `auto` escalate to the browser (or skip a light sample) before
    // fetching.
    if choice.tier == FetchTier::LightBrowser && choice.forced.is_none() {
        let (effective, _, effective_hand_over) =
            ctx.effective_request(hand_over, before_request.as_ref());
        if let Some(step) =
            light_browser_unsent_auto(&effective, &effective_hand_over, how, &mut outcome)
        {
            return step;
        }
    }
    let (served, mut facts) = match document(
        ctx,
        session,
        tiering,
        http,
        choice,
        hand_over,
        before_request.as_ref(),
    )
    .await
    {
        Ok(opened) => opened,
        Err(Unserved {
            answer,
            redirects,
            sent_at,
            revisit_meta,
        }) => {
            // A sample's runs and revisits teach nothing (ADR 0005, ADR 0139).
            if !matches!(how, Chosen::Sample(_)) && !ctx.leased.is_revisit {
                ctx.lessons.skipped(&redirects);
            }
            outcome.answer = answer;
            if sent_at.is_some() {
                outcome.sent_at = sent_at;
            }
            if revisit_meta.is_some() {
                outcome.revisit_meta = revisit_meta;
            }
            return TierStep::Ended(outcome);
        }
    };
    let page_id = served.page_id().clone();
    outcome.document = facts.response.clone().map(|response| {
        Box::new(Document {
            response,
            forwarded: facts.forwarded,
        })
    });
    outcome.response_origin = facts.origin.clone();
    outcome.discovered_feeds = facts
        .discovered_feeds
        .iter()
        .map(ToString::to_string)
        .collect();
    // Its after-response Hooks see the response before anything judges
    // it; an attempt they end closes its page as `served` drops.
    let after = after_fetch(facts.response.is_some(), navigates);
    let after_ctx = hook_call::StageContext::after_fetch(
        &choice.tier,
        facts.response.as_ref(),
        hook_call::CallingPage::new(&page_id, &session.session.id),
        false,
    );
    match Box::pin(ctx.ended_in_after(tiers, after, after_ctx, before_request.as_ref())).await {
        Ok(Some(updated)) => {
            outcome.document = updated.response.clone().map(|response| {
                Box::new(Document {
                    response,
                    forwarded: updated.forwarded,
                })
            });
            if !updated.discovered_feeds.is_empty() {
                outcome.discovered_feeds = updated
                    .discovered_feeds
                    .iter()
                    .map(ToString::to_string)
                    .collect();
            }
            facts = updated;
        }
        Ok(None) => {}
        Err(ended) => {
            outcome.answer = ended;
            return TierStep::Ended(outcome);
        }
    }
    // A `discovered_api` page replays its Label's calls (ADR 0020).
    if let Some(plan) = plan {
        tiers.replay_on(&page_id, plan.clone());
    }
    // Provenance names the tier that sent the document, whoever chose
    // it (ADR 0023), and the one a replay's calls are sent on (#2420).
    let recorded = TierProvenance {
        calls_sent_on: plan.map(|_| http.sent_on(FetchTier::Http)),
        ..tier_provenance(
            &TierChoice {
                tier: http.sent_on(choice.tier.clone()),
                ..choice.clone()
            },
            how,
        )
    };
    if let Some(step) = ended_unhandled(
        ctx,
        session,
        EndedUnhandledArgs {
            tiering,
            page_id: &page_id,
            facts: &facts,
            choice,
            how,
            recorded: &recorded,
            no_wall_test,
        },
        &mut outcome,
    )
    .await
    {
        return step;
    }
    if let Some(ended) = ctx.http_revisit_ending(&facts, choice.tier.clone(), how, &mut outcome) {
        let _ = served.close();
        outcome.answer = ended;
        return TierStep::Ended(outcome);
    }
    tiers.commit_cached(&page_id).await;
    let lesson = read_lesson(ctx, tiers, &page_id, how).await;
    ctx.in_flight
        .lock()
        .await
        .went_on(run, &leased.crawl_request.id, InFlightPhase::Handling);
    let PageFacts {
        response,
        not_document,
        encoding,
        ..
    } = facts;
    let url = response.as_ref().map(|response| response.url.clone());
    if let Some(ref final_url) = url {
        ctx.lease.set_final_url(final_url);
    }
    let params = ctx.params(
        session.session,
        choice.tier.clone(),
        page_id.clone(),
        response,
    );
    let answer = ctx
        .page_ready(&params, before_request.as_ref(), &mut outcome)
        .await;
    let closed = served.close();
    let removed_fields = closed
        .as_ref()
        .map_or(RemovedFields::EMPTY, |facts| facts.removed_fields);
    let escalated = escalated_call(&mut outcome, closed);
    outcome.answer = answer;
    outcome.escalated = escalated;
    outcome.has_document = not_document.is_none();
    outcome.encoding = encoding.map(|encoding| encoding.encoding);
    outcome.url = url;
    outcome.removed_fields = removed_fields;
    outcome.lesson = lesson.map(Box::new);
    TierStep::Completed(outcome)
}

async fn read_lesson(
    ctx: &AttemptCtx<'_>,
    tiers: &FetchTiers,
    page_id: &PageId,
    how: Chosen,
) -> Option<goodfetch_frontier::Lesson> {
    if matches!(how, Chosen::Sample(_)) || ctx.leased.is_revisit {
        return None;
    }
    ctx.lessons
        .read(tiers, page_id, &ctx.leased.crawl_request)
        .await
}

async fn ended_unhandled(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    args: EndedUnhandledArgs<'_>,
    outcome: &mut TierOutcome,
) -> Option<TierStep> {
    let EndedUnhandledArgs {
        tiering,
        page_id,
        facts,
        choice,
        how,
        recorded,
        no_wall_test,
    } = args;
    let (run, leased, lease) = (ctx.run, ctx.leased, ctx.lease);
    let tiers = &tiering.tiers;
    match found(tiering, page_id, facts).await {
        Found::Unreadable(call) => {
            return Some(handle_unreadable(ctx, &args, call, outcome).await);
        }
        Found::Blocked(cause, error) => {
            return Some(handle_found_block(ctx, session, &args, cause, error, outcome).await);
        }
        Found::Readable => {}
    }
    record_tier(RecordTierArgs {
        trace: run.trace(),
        leased,
        lease,
        tier: recorded.clone(),
        no_wall_test,
        encoding: facts.encoding.clone(),
        certificate_exception: facts.certificate_exception.clone(),
        origin: facts.origin.clone(),
    })
    .await;
    if matches!(
        facts.origin,
        Some(goodfetch_protocol::foxhound::provenance::ResponseOrigin::ResponseCache { .. })
    ) {
        let _ = ctx.run.charging().reclassify_request_as_cache_hit().await;
    }
    if let Some(ended) = reject_readable_page(ctx, facts, choice.tier.clone(), how, outcome) {
        tiers.close(page_id);
        outcome.answer = ended;
        return Some(TierStep::Ended(std::mem::replace(
            outcome,
            TierOutcome::empty(),
        )));
    }
    judge_unhandled(
        ctx,
        session,
        JudgeArgs {
            tiering,
            page_id,
            facts,
            choice,
            how,
        },
        outcome,
    )
    .await
}

async fn handle_unreadable(
    ctx: &AttemptCtx<'_>,
    args: &EndedUnhandledArgs<'_>,
    call: &'static str,
    outcome: &mut TierOutcome,
) -> TierStep {
    args.tiering.tiers.close(args.page_id);
    record_tier(RecordTierArgs {
        trace: ctx.run.trace(),
        leased: ctx.leased,
        lease: ctx.lease,
        tier: args.recorded.clone(),
        no_wall_test: args.no_wall_test,
        encoding: None,
        certificate_exception: None,
        origin: args.facts.origin.clone(),
    })
    .await;
    let message = "The document declares no encoding and is not UTF-8: only the browser reads it.";
    TierStep::Completed(escalated_unhandled(
        std::mem::replace(outcome, TierOutcome::empty()),
        ATTEMPT_ENDED.name,
        message,
        call,
    ))
}

async fn handle_found_block(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    args: &EndedUnhandledArgs<'_>,
    cause: BlockCause,
    error: CallError,
    outcome: &mut TierOutcome,
) -> TierStep {
    let (run, leased, lease) = (ctx.run, ctx.leased, ctx.lease);
    outcome.sent_at = Some(run.identity().clock().wall());
    args.tiering.tiers.close(args.page_id);
    record_tier(RecordTierArgs {
        trace: run.trace(),
        leased,
        lease,
        tier: args.recorded.clone(),
        no_wall_test: args.no_wall_test,
        encoding: None,
        certificate_exception: None,
        origin: args.facts.origin.clone(),
    })
    .await;
    record_block(run.trace(), leased, session.session, &cause).await;
    if session.exempt
        && (args.choice.forced.is_none() || args.choice.tier == FetchTier::BrowserFetch)
        && !matches!(args.how, Chosen::Sample(_))
        && cause.retires_session()
    {
        return TierStep::Completed(escalated_unhandled(
            std::mem::replace(outcome, TierOutcome::empty()),
            BLOCKED,
            "A retiring block on an exempt pool Session moved to the browser for a Human pause.",
            BLOCKED,
        ));
    }
    match session.on_block(&mut outcome.sticky, &cause, args.choice, args.how) {
        Action::MoveToBrowser => TierStep::Completed(escalated_unhandled(
            std::mem::replace(outcome, TierOutcome::empty()),
            BLOCKED,
            "A Challenge met on a tier short of the browser moved the request there.",
            BLOCKED,
        )),
        Action::Sample | Action::Blocked => {
            outcome.answer = failed(&error);
            TierStep::Ended(std::mem::replace(outcome, TierOutcome::empty()))
        }
    }
}

fn reject_readable_page(
    ctx: &AttemptCtx<'_>,
    facts: &PageFacts,
    tier: FetchTier,
    how: Chosen,
    outcome: &mut TierOutcome,
) -> Option<Answer> {
    if let Some(ended) = ctx.revisit_gone(
        facts.response.as_ref().map(|r| r.status),
        tier,
        how,
        outcome,
    ) {
        return Some(ended);
    }
    ctx.status_rejected(facts.response.as_ref(), facts.forwarded, outcome)
}

struct JudgeArgs<'a> {
    tiering: &'a Tiering,
    page_id: &'a PageId,
    facts: &'a PageFacts,
    choice: &'a TierChoice,
    how: Chosen,
}

async fn judge_unhandled(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    args: JudgeArgs<'_>,
    outcome: &mut TierOutcome,
) -> Option<TierStep> {
    let JudgeArgs {
        tiering,
        page_id,
        facts,
        choice,
        how,
    } = args;
    let tiers = &tiering.tiers;
    let page_check = tiering
        .page_check
        .clone()
        .or_else(|| run_page_check(ctx.run.identity()));
    match judged_with(tiering, page_id, page_check.as_ref()).await {
        Some(Judged::Passed) | None => {
            if session.session.revalidate
                && (choice.forced.is_none() || choice.tier == FetchTier::BrowserFetch)
                && !matches!(how, Chosen::Sample(_))
                && page_check.is_none()
                && session.holds_login
                && (facts.response.as_ref().is_some_and(|response| {
                    goodfetch_fetch_tier::is_login_redirect(
                        &ctx.leased.crawl_request.url,
                        &response.url,
                    )
                }) || tiers.has_login_password_input(page_id).await)
            {
                tiers.close(page_id);
                let message = "The resumed Session reached a login page on a tier short of the browser and escalates to the recovery ladder.";
                return Some(TierStep::Completed(escalated_unhandled(
                    std::mem::replace(outcome, TierOutcome::empty()),
                    LOGGED_OUT.name,
                    message,
                    PAGE_CHECK_CALL,
                )));
            }
            None
        }
        Some(Judged::Failed(error))
            if session.session.revalidate
                && (choice.forced.is_none() || choice.tier == FetchTier::BrowserFetch)
                && !matches!(how, Chosen::Sample(_))
                && error.code() == LOGGED_OUT.name =>
        {
            tiers.close(page_id);
            let message = "The resumed Session reached a login page on a tier short of the browser and escalates to the recovery ladder.";
            Some(TierStep::Completed(escalated_unhandled(
                std::mem::replace(outcome, TierOutcome::empty()),
                LOGGED_OUT.name,
                message,
                PAGE_CHECK_CALL,
            )))
        }
        Some(Judged::Failed(error)) => {
            tiers.close(page_id);
            outcome.answer = failed(&error);
            Some(TierStep::Ended(std::mem::replace(
                outcome,
                TierOutcome::empty(),
            )))
        }
        Some(Judged::Escalated) => {
            tiers.close(page_id);
            let message = "The page failed its expected page on a tier short of the browser.";
            Some(TierStep::Completed(escalated_unhandled(
                std::mem::replace(outcome, TierOutcome::empty()),
                PAGE_CHECK_FAILED,
                message,
                PAGE_CHECK_CALL,
            )))
        }
    }
}

/// What an attempt finds of its served page `page_id`, whose `facts` it
/// read as it was served, before the Frontier learns from it or its
/// handler runs, checked in one order on every document tier, a tier
/// race's first request included ([`Found`]).
pub(in super::super) async fn found(
    tiering: &Tiering,
    page_id: &PageId,
    facts: &PageFacts,
) -> Found {
    if let Some(call) = facts.escalated {
        return Found::Unreadable(call);
    }
    if let Some((block, error)) = tiering.tiers.block(page_id).await {
        let checks_the_browser = block.checks_the_browser();
        let cause = BlockCause::from(block.cause);
        if checks_the_browser
            || matches!(
                cause,
                BlockCause::IpBlock
                    | BlockCause::RateLimit
                    | BlockCause::PaymentRequired
                    | BlockCause::ConsentRequired
                    | BlockCause::Decoy
            )
        {
            return Found::Blocked(cause, error);
        }
    }
    Found::Readable
}

/// The document of the attempt's request fetched on `http` under the
/// lease, served as `choice` says, once its origin's robots.txt was
/// read, and opened as a served page, its pages gated with `hand_over`.
pub(in super::super) async fn document<'t>(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    tiering: &'t Tiering,
    http: &HttpTier,
    choice: &TierChoice,
    hand_over: &Arc<HandOver>,
    before_request: Option<&BeforeRequestChanges>,
) -> Result<(Served<'t>, PageFacts), Unserved> {
    let (run, leased, lease) = (ctx.run, ctx.leased, ctx.lease);
    let requester = Requester {
        request_id: &leased.crawl_request.id,
        session: &session.session.id,
        label: &leased.crawl_request.label,
        domain_key: &leased.waiting.key,
        second_copies: &tiering.second_copies,
        declares_effect: lease.declares_effect(),
        paid: false,
    };
    let tiers = &tiering.tiers;
    if http.needs_session_open() {
        ctx.in_flight.lock().await.session_open_began(
            run,
            &leased.crawl_request.id,
            &leased.waiting.key,
        );
        let opened: Result<(), Unserved> = tokio::select! {
            biased;
            opened = http.open_session() => opened.map_err(|error| failed(&error).into()),
            _ = lease.ended() => Err(Answer::LeaseEnded.into()),
        };
        ctx.in_flight
            .lock()
            .await
            .session_open_ended(run, &leased.crawl_request.id);
        opened?;
    }
    let (request, parsed_url, hand_over) = ctx.effective_request(hand_over, before_request);
    let fetched = match lease
        .held_while(Box::pin(async {
            let parsed = parse_document_url(ctx, &request.url, parsed_url)?;
            address_check(run.identity(), http, leased, parsed.as_url()).await?;
            site_preferences::site_preferences_judged(
                ctx.site_pref_target(),
                Request::CrawlRequest,
                parsed.as_url(),
            )
            .await?;
            let serve_request = goodfetch_fetch_tier::ServeRequest {
                request: &request,
                parsed_url: Some(&parsed),
            };
            let served: Result<PageId, Unfollowed> = if choice.tier == FetchTier::LightBrowser {
                run.light_in_memory(tiers, http, serve_request, &requester, choice, &hand_over)
                    .await
            } else {
                run.serve(tiers, http, serve_request, &requester, choice, &hand_over)
                    .await
            };
            served
                .map_err(|unfollowed| unfollowed_to_unserved(ctx, unfollowed, choice.tier.clone()))
        }))
        .await
    {
        Ok(document) => document,
        Err(_) => Err(Answer::LeaseEnded.into()),
    };
    let served = Served {
        tiers,
        page_id: Some(fetched?),
    };
    let facts = tiers
        .facts(served.page_id())
        .expect("invariant: a served page is open while it is held");
    let document_url = facts
        .response
        .as_ref()
        .map_or(ctx.leased.crawl_request.url.as_str(), |r| r.url.as_str());
    if let Some(refused) =
        site_preferences::document_refusal(ctx.site_pref_target(), document_url, &facts.use_signals)
            .await
    {
        return Err(refused.into());
    }
    Ok((served, facts))
}

fn parse_document_url(
    ctx: &AttemptCtx<'_>,
    url: &str,
    parsed_url: Option<goodfetch_frontier::ParsedUrl>,
) -> Result<goodfetch_frontier::ParsedUrl, Unserved> {
    match parsed_url {
        Some(url) => Ok(url),
        None => goodfetch_frontier::ParsedUrl::parse_counted(
            ctx.run.identity().metrics().counted_work(),
            url,
        )
        .map_err(|error| {
            failed(&CallError::new(
                &goodfetch_protocol::page::NAVIGATION_FAILED,
                format!("The crawl request's URL `{url}` does not parse: {error}."),
                &goodfetch_protocol::page::NavigationFailedDetails {
                    url: Some(url.to_owned()),
                    error: None,
                },
            ))
            .into()
        }),
    }
}

pub(super) fn unfollowed_to_unserved(
    ctx: &AttemptCtx<'_>,
    unfollowed: Unfollowed,
    tier: FetchTier,
) -> Unserved {
    let Unfollowed { stop, redirects } = unfollowed;
    match stop {
        Stop::Failed(failure) => {
            let sent_at = failure
                .cut_head()
                .is_some()
                .then(|| ctx.run.identity().clock().wall());
            Unserved {
                answer: fetch_failed(&failure),
                redirects: Arc::new([]),
                sent_at,
                revisit_meta: None,
            }
        }
        Stop::RobotsTxtUnreachable {
            message,
            on_own_domain: true,
        } => Answer::RobotsTxtUnreachable(message).into(),
        Stop::RobotsTxtUnreachable {
            message,
            on_own_domain: false,
        } => Answer::HopsRobotsTxtUnreachable(message).into(),
        Stop::Skipped(skip) => {
            tracing::debug!(
                run_id = %ctx.run.identity().id(),
                work_item = %ctx.leased.crawl_request.id,
                reason = ?skip.reason,
                message = skip.message,
                "a redirect hop ended its request skipped"
            );
            Unserved {
                answer: Answer::Refused(skip.reason),
                redirects,
                sent_at: None,
                revisit_meta: None,
            }
        }
        Stop::NotModified { headers } => Unserved {
            answer: Answer::Unchanged,
            redirects,
            sent_at: None,
            revisit_meta: Some(Box::new(RevisitMeta {
                headers: RevisitHeaders::from_pairs(&headers),
                tier,
                read: PageRead::NotModified,
            })),
        },
    }
}
