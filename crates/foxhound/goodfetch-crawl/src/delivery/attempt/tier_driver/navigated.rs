//! Navigated-tier attempt execution (`browser` and browser-backed
//! `light_browser`).

use std::sync::Arc;

use goodfetch_engine::CallError;
use goodfetch_fetch_tier::{
    Capture, Chosen, FetchTiers, HandOver, HttpTier, Redirected, Request, TierChoice, Unfollowed,
    tier_provenance,
};
use goodfetch_protocol::browser_cache::PinnedBy;
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::hook::CrawlHookStage;
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::foxhound::progress::InFlightPhase;
use goodfetch_protocol::page::{PageId, PageResponse};

use super::super::super::document_answer::Document;
use super::super::hook_call::{self, BeforeRequestChanges};
use super::super::site_preferences;
use super::super::{Answer, Tiering, Unserved, failed};
use super::document::unfollowed_to_unserved;
use super::{
    AttemptCtx, RecordTierArgs, RunSession, TierOutcome, TierStep, address_check, after_fetch,
    check_browser_reached_page, light_browser_unsent_auto, reached_through_trap, read_by_browser,
    record_tier, refused_type,
};
use crate::run_state::Asking;
use crate::sync::AsyncMutex as Mutex;

/// A live `light_browser` page held until its attempt closes it
/// ([`ServedLight::close`]): dropped before, as the future that holds it is
/// when its attempt is cancelled or aborted, it detaches synchronously from
/// `light_pages` so Lightpanda's single open-page slot never leaks (issue 1653).
struct ServedLight<'t> {
    tiers: &'t FetchTiers,
    page_id: Option<PageId>,
}

impl<'t> ServedLight<'t> {
    fn new(tiers: &'t FetchTiers, page_id: PageId) -> Self {
        Self {
            tiers,
            page_id: Some(page_id),
        }
    }

    fn id(&self) -> &PageId {
        self.page_id
            .as_ref()
            .expect("invariant: a light_browser page is held until it is closed")
    }

    async fn close(mut self) {
        if let Some(page_id) = self.page_id.as_ref() {
            self.tiers.close_light(page_id).await;
        }
        self.page_id = None;
    }
}

impl Drop for ServedLight<'_> {
    fn drop(&mut self) {
        if let Some(page_id) = self.page_id.take() {
            self.tiers.release_light(&page_id);
        }
    }
}

/// Arguments for a browser-backed `light_browser` tier run.
pub(in super::super) struct LightRunArgs<'a> {
    pub(in super::super) tiering: &'a Tiering,
    pub(in super::super) http: &'a HttpTier,
    pub(in super::super) choice: &'a TierChoice,
    pub(in super::super) no_wall_test: bool,
    pub(in super::super) how: Chosen,
}

/// Arguments for a `browser` tier run.
pub(in super::super) struct BrowserRunArgs<'a> {
    pub(in super::super) tiers: &'a FetchTiers,
    pub(in super::super) choice: &'a TierChoice,
    pub(in super::super) how: Chosen,
    pub(in super::super) capture: Option<&'a Capture>,
    pub(in super::super) filter_lists_off: bool,
}

struct OpenLightArgs<'a> {
    tiers: &'a FetchTiers,
    http: &'a HttpTier,
    serve_request: goodfetch_fetch_tier::ServeRequest<'a>,
    choice: &'a TierChoice,
    hand_over: &'a Arc<HandOver>,
    before_request: Option<&'a BeforeRequestChanges>,
}

struct FinishLightArgs<'a> {
    response: Option<PageResponse>,
    hand_over: &'a Arc<HandOver>,
    how: Chosen,
    encoding: Option<String>,
    before_request: Option<&'a BeforeRequestChanges>,
}

struct BrowserHandleArgs<'a> {
    tiers: &'a FetchTiers,
    page_id: &'a PageId,
    response: Option<PageResponse>,
    forwarded: bool,
    how: Chosen,
    before_request: Option<&'a BeforeRequestChanges>,
}

/// One run of the attempt on a browser-backed `light_browser` page.
pub(in super::super) async fn on_light(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    args: LightRunArgs<'_>,
    permit: &mut Option<Asking>,
) -> TierStep {
    let LightRunArgs {
        tiering,
        http,
        choice,
        no_wall_test,
        how,
    } = args;
    let mut outcome = TierOutcome::empty();
    let tiers = &tiering.tiers;
    let http = &session.client(ctx, tiers, http);
    let before_ctx = hook_call::StageContext::before_tier(&choice.tier);
    let before_request = match ctx
        .ended_in(&[CrawlHookStage::BeforeRequest], before_ctx, permit, None)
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
    let (request, parsed_url, hand_over) =
        ctx.effective_request(ctx.hand_over, before_request.as_ref());
    if choice.forced.is_none()
        && let Some(step) = light_browser_unsent_auto(&request, &hand_over, how, &mut outcome)
    {
        return step;
    }
    let (page_id, navigated) = match open_light_page(
        ctx,
        session,
        OpenLightArgs {
            tiers,
            http,
            serve_request: goodfetch_fetch_tier::ServeRequest {
                request: &request,
                parsed_url: parsed_url.as_ref(),
            },
            choice,
            hand_over: &hand_over,
            before_request: before_request.as_ref(),
        },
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
            hand_over.fetch_admission.give_back();
            note_redirects(ctx, &redirects, how);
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
    hand_over.fetch_admission.give_back();
    let served = ServedLight::new(tiers, page_id);
    after_light_open(
        ctx,
        session,
        served,
        AfterLightArgs {
            navigated,
            hand_over: &hand_over,
            choice,
            no_wall_test,
            how,
            before_request: before_request.as_ref(),
        },
        outcome,
    )
    .await
}

struct AfterLightArgs<'a> {
    navigated: goodfetch_protocol::page::Navigated,
    hand_over: &'a Arc<HandOver>,
    choice: &'a TierChoice,
    no_wall_test: bool,
    how: Chosen,
    before_request: Option<&'a BeforeRequestChanges>,
}

async fn after_light_open(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    served: ServedLight<'_>,
    args: AfterLightArgs<'_>,
    mut outcome: TierOutcome,
) -> TierStep {
    let AfterLightArgs {
        navigated,
        hand_over,
        choice,
        no_wall_test,
        how,
        before_request,
    } = args;
    let (run, leased, lease) = (ctx.run, ctx.leased, ctx.lease);
    let tiers = served.tiers;
    let light_page_id = served.id().clone();
    if let Some(redirects) =
        check_browser_reached_page(tiers, hand_over, &light_page_id, &navigated).await
    {
        note_redirects(ctx, &redirects, how);
        outcome.answer = Answer::Refused(SkipReason::Duplicate);
        return TierStep::Ended(outcome);
    }
    if let Some(refused) = refused_type(tiers, &light_page_id, run.identity(), leased).await {
        outcome.answer = refused;
        return TierStep::Ended(outcome);
    }
    let after = after_fetch(navigated.response.is_some(), true);
    let after_ctx = hook_call::StageContext::after_fetch(
        &choice.tier,
        navigated.response.as_ref(),
        hook_call::CallingPage::new(&light_page_id, &session.session.id),
        true,
    );
    if let Err(ended) = ctx
        .ended_in_after(tiers, after, after_ctx, before_request)
        .await
    {
        served.close().await;
        outcome.answer = ended;
        return TierStep::Ended(outcome);
    }
    let encoding = read_by_browser(tiers, &light_page_id, navigated.response.as_ref());
    outcome.document = navigated.response.clone().map(|response| {
        Box::new(Document {
            response,
            forwarded: false,
        })
    });
    let certificate_exception = navigated
        .response
        .as_ref()
        .and_then(|response| tiers.light_exception(&light_page_id, &response.url));
    record_tier(RecordTierArgs {
        trace: run.trace(),
        leased,
        lease,
        tier: tier_provenance(choice, how),
        no_wall_test,
        encoding: encoding.clone(),
        certificate_exception,
        origin: None,
    })
    .await;
    if let Some(ended) = ctx.status_rejected(navigated.response.as_ref(), false, &mut outcome) {
        served.close().await;
        outcome.answer = ended;
        return TierStep::Ended(outcome);
    }
    finish_light_page(
        ctx,
        session,
        served,
        FinishLightArgs {
            response: navigated.response,
            hand_over,
            how,
            encoding: encoding.map(|encoding| encoding.encoding),
            before_request,
        },
        outcome,
    )
    .await
}

async fn finish_light_page(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    served: ServedLight<'_>,
    args: FinishLightArgs<'_>,
    mut outcome: TierOutcome,
) -> TierStep {
    let FinishLightArgs {
        response,
        hand_over,
        how,
        encoding,
        before_request,
    } = args;
    let (run, leased) = (ctx.run, ctx.leased);
    let tiers = served.tiers;
    let page_id = served.id().clone();
    ctx.in_flight
        .lock()
        .await
        .went_on(run, &leased.crawl_request.id, InFlightPhase::Handling);
    let url = response.as_ref().map(|r| r.url.clone());
    let params = ctx.params(
        session.session,
        FetchTier::LightBrowser,
        page_id.clone(),
        response,
    );
    let answer = ctx.page_ready(&params, before_request, &mut outcome).await;
    let (escalated, ended_at) = (
        tiers.light_escalated(&page_id),
        tiers.browser_ended_at(&page_id),
    );
    let sample_facts = tiers.browser_sample_facts(&page_id).await;
    let lesson = light_redirects_lesson(ctx, &answer, hand_over, how);
    served.close().await;
    let final_url = ended_at.or(url);
    if let Some(ref final_url) = final_url {
        ctx.lease.set_final_url(final_url);
    }
    outcome.answer = answer;
    outcome.escalated = escalated;
    outcome.has_document = true;
    outcome.encoding = encoding;
    outcome.url = final_url;
    outcome.removed_fields = sample_facts.removed_fields;
    outcome.sample_facts = sample_facts;
    outcome.lesson = lesson.map(Box::new);
    TierStep::Completed(outcome)
}

/// The attempt on the `browser` tier.
pub(in super::super) async fn browser(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    tiers: &FetchTiers,
    choice: &TierChoice,
    how: Chosen,
    filter_lists_off: bool,
    permit: &mut Option<Asking>,
) -> TierOutcome {
    browser_run(
        ctx,
        session,
        BrowserRunArgs {
            tiers,
            choice,
            how,
            capture: None,
            filter_lists_off,
        },
        permit,
    )
    .await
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
                Request::CrawlRequest,
                url.as_url(),
            ) => {
                judged?;
            }
            _ = lease.ended() => return Err(Answer::LeaseEnded),
        }
    }
    Ok(())
}

async fn ensure_browser_session_open(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    tiers: &FetchTiers,
    hand_over: &Arc<HandOver>,
) -> Result<(), Answer> {
    if tiers
        .browser_session_open(ctx.run.identity().id(), session.in_browser)
        .await
    {
        return Ok(());
    }
    ctx.in_flight.lock().await.session_open_began(
        ctx.run,
        &ctx.leased.crawl_request.id,
        &ctx.leased.waiting.key,
    );
    let opened = match ctx
        .lease
        .held_while(tiers.open_browser_session(hand_over, session.in_browser, ctx.context))
        .await
    {
        Ok(opened) => opened.map_err(|error| failed(&error)),
        Err(_) => Err(Answer::LeaseEnded),
    };
    ctx.in_flight
        .lock()
        .await
        .session_open_ended(ctx.run, &ctx.leased.crawl_request.id);
    opened
}

async fn run_before_navigation_code_hook(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    tier: &FetchTier,
    page_id: PageId,
    before_request: Option<&BeforeRequestChanges>,
    ended_slot: &Mutex<Option<Answer>>,
) -> Result<(), CallError> {
    let stage_ctx = hook_call::StageContext {
        tier: Some(tier),
        page: Some(hook_call::CallingPage::new(&page_id, &session.session.id)),
        settings_hooks_already_ran: true,
        ..hook_call::StageContext::default()
    };
    if let Some(answer) = hook_call::ended_in_stage(
        ctx.hook_target(),
        before_request.cloned(),
        &CrawlHookStage::BeforeNavigation,
        stage_ctx,
    )
    .await
    {
        *ended_slot.lock().await = Some(answer);
        return Err(CallError::protocol(
            goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
            "before_navigation Hook ended the attempt",
        ));
    }
    Ok(())
}

async fn open_light_page(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    args: OpenLightArgs<'_>,
) -> Result<(PageId, goodfetch_protocol::page::Navigated), Unserved> {
    let OpenLightArgs {
        tiers,
        http,
        serve_request,
        choice,
        hand_over,
        before_request,
    } = args;
    let goodfetch_fetch_tier::ServeRequest {
        request,
        parsed_url,
    } = serve_request;
    tokio::select! {
        biased;
        checked = async {
            let fallback;
            let parsed = if let Some(url) = parsed_url {
                Some(url)
            } else {
                fallback = goodfetch_frontier::ParsedUrl::parse_counted(
                    ctx.run.identity().metrics().counted_work(),
                    &request.url,
                )
                .ok();
                fallback.as_ref()
            };
            if let Some(url) = parsed {
                address_check(ctx.run.identity(), http, ctx.leased, url.as_url()).await?;
                site_preferences::site_preferences_judged(
                    ctx.site_pref_target(),
                    Request::CrawlRequest,
                    url.as_url(),
                )
                .await?;
            }
            Ok::<(), Unserved>(())
        } => checked?,
        _ = ctx.lease.ended() => return Err(Answer::LeaseEnded.into()),
    }
    let identity = ctx.context.identity();
    let pinned_by = PinnedBy {
        product: identity.product,
        product_version: identity.product_version.clone(),
    };
    let _ = hand_over.browser_stop.take();
    let has_before_nav = ctx.hooks.has_code_hook(
        &CrawlHookStage::BeforeNavigation,
        ctx.leased.crawl_request.label.as_str(),
    );
    let hook_ended: Mutex<Option<Answer>> = Mutex::new(None);
    let before_nav_cb = |page_id: PageId| {
        let ended_slot = &hook_ended;
        Box::pin(async move {
            run_before_navigation_code_hook(
                ctx,
                session,
                &FetchTier::LightBrowser,
                page_id,
                before_request,
                ended_slot,
            )
            .await
        }) as goodfetch_fetch_tier::Opening<'_, Result<(), CallError>>
    };
    let before_nav_arg: Option<goodfetch_fetch_tier::BeforeNavigate<'_>> =
        has_before_nav.then_some(&before_nav_cb as goodfetch_fetch_tier::BeforeNavigate<'_>);
    tokio::select! {
        biased;
        opened = ctx.run.open_light(
            tiers,
            http,
            session.in_browser,
            request,
            choice,
            hand_over,
            (ctx.context.engine().home(), &pinned_by),
            before_nav_arg,
            ctx.context,
        ) => match opened {
            Ok(opened) => Ok(opened),
            Err(error) => {
                if let Some(answer) = hook_ended.lock().await.take() {
                    Err(answer.into())
                } else {
                    Err(map_browser_open_error(ctx, hand_over, &error, FetchTier::LightBrowser))
                }
            }
        },
        _ = ctx.lease.ended() => Err(Answer::LeaseEnded.into()),
    }
}

fn light_redirects_lesson(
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
    ctx.lessons.redirects(&hand_over.browser_chain.redirects())
}

fn note_redirects(ctx: &AttemptCtx<'_>, redirects: &[Redirected], how: Chosen) {
    if matches!(how, Chosen::Sample(_)) || ctx.leased.is_revisit || redirects.is_empty() {
        return;
    }
    ctx.lessons.skipped(redirects);
}

fn map_browser_open_error(
    ctx: &AttemptCtx<'_>,
    hand_over: &HandOver,
    error: &CallError,
    tier: FetchTier,
) -> Unserved {
    if let Some(stop) = hand_over.browser_stop.take() {
        return unfollowed_to_unserved(
            ctx,
            Unfollowed {
                stop,
                redirects: hand_over.browser_chain.redirects(),
            },
            tier,
        );
    }
    if error.code() == goodfetch_protocol::egress::EGRESS_REFUSED.name {
        return Unserved {
            answer: Answer::Refused(SkipReason::DomainPolicy),
            redirects: hand_over.browser_chain.redirects(),
            sent_at: None,
            revisit_meta: None,
        };
    }
    Unserved::from(failed(error))
}

async fn check_browser_reached(
    ctx: &AttemptCtx<'_>,
    tiers: &FetchTiers,
    hand_over: &Arc<HandOver>,
    page_id: &PageId,
    navigated: &goodfetch_protocol::page::Navigated,
    how: Chosen,
) -> Option<Answer> {
    let redirects = check_browser_reached_page(tiers, hand_over, page_id, navigated).await?;
    note_redirects(ctx, &redirects, how);
    Some(Answer::Refused(SkipReason::Duplicate))
}

/// Opens this attempt's browser page under its lease, with Filter-list
/// blocking disabled when `filter_lists_off` (issue 1637).
pub(in super::super) async fn open_browser_page(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    tiers: &FetchTiers,
    hand_over: &Arc<HandOver>,
    request: &goodfetch_protocol::foxhound::crawl::CrawlRequest,
    filter_lists_off: bool,
    before_request: Option<&BeforeRequestChanges>,
) -> Result<(PageId, goodfetch_protocol::page::Navigated), Unserved> {
    ensure_browser_session_open(ctx, session, tiers, hand_over)
        .await
        .map_err(Unserved::from)?;
    let _ = hand_over.browser_stop.take();
    let has_before_nav = ctx.hooks.has_code_hook(
        &CrawlHookStage::BeforeNavigation,
        ctx.leased.crawl_request.label.as_str(),
    );
    let hook_ended: Mutex<Option<Answer>> = Mutex::new(None);
    let before_nav_cb = |page_id: PageId| {
        let ended_slot = &hook_ended;
        Box::pin(async move {
            run_before_navigation_code_hook(
                ctx,
                session,
                &FetchTier::Browser,
                page_id,
                before_request,
                ended_slot,
            )
            .await
        }) as goodfetch_fetch_tier::Opening<'_, Result<(), CallError>>
    };
    let before_nav_arg: Option<goodfetch_fetch_tier::BeforeNavigate<'_>> =
        has_before_nav.then_some(&before_nav_cb as goodfetch_fetch_tier::BeforeNavigate<'_>);
    tokio::select! {
        biased;
        opened = async {
            if before_nav_arg.is_some() {
                tiers
                    .browser_with_before_navigation(
                        hand_over,
                        session.in_browser,
                        request,
                        filter_lists_off,
                        before_nav_arg,
                        ctx.context,
                    )
                    .await
            } else if filter_lists_off {
                tiers
                    .browser_without_blocking(hand_over, session.in_browser, request, ctx.context)
                    .await
            } else {
                tiers
                    .browser(hand_over, session.in_browser, request, ctx.context)
                    .await
            }
        } => match opened {
            Ok(opened) => Ok(opened),
            Err(error) => {
                if let Some(answer) = hook_ended.lock().await.take() {
                    Err(answer.into())
                } else {
                    Err(map_browser_open_error(ctx, hand_over, &error, FetchTier::Browser))
                }
            }
        },
        _ = ctx.lease.ended() => Err(Answer::LeaseEnded.into()),
    }
}

/// Runs one browser attempt through open, tier provenance, revisit/handle,
/// and Spare release, returning an explicit [`TierOutcome`].
#[expect(
    clippy::too_many_lines,
    reason = "runs one browser attempt through open, tier provenance, revisit/handle, and Spare release"
)]
pub(in super::super) async fn browser_run(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    args: BrowserRunArgs<'_>,
    permit: &mut Option<Asking>,
) -> TierOutcome {
    let BrowserRunArgs {
        tiers,
        choice,
        how,
        capture,
        filter_lists_off,
    } = args;
    let mut outcome = TierOutcome::empty();
    let (run, leased, lease) = (ctx.run, ctx.leased, ctx.lease);
    let before_request = match ctx
        .ended_in(
            &[CrawlHookStage::BeforeRequest],
            hook_call::StageContext {
                tier: Some(&FetchTier::Browser),
                ..hook_call::StageContext::default()
            },
            permit,
            None,
        )
        .await
    {
        Ok(before) => {
            outcome.rewritten_url = before.as_ref().and_then(|c| c.url.clone());
            before
        }
        Err((answer, rewritten_url)) => {
            outcome.answer = answer;
            outcome.rewritten_url = rewritten_url;
            return outcome;
        }
    };
    if let Err(answer) = check_browser_start(ctx, session, outcome.rewritten_url.as_ref()).await {
        outcome.answer = answer;
        return outcome;
    }
    if !matches!(how, Chosen::Sample(_))
        && let Some(decoy) = reached_through_trap(leased)
    {
        tracing::debug!(run_id = %run.identity().id(), work_item = %leased.crawl_request.id, "a page reached through a suspected trap link is a decoy on the browser tier");
        outcome.answer = decoy;
        return outcome;
    }
    let (request, _, base_hand_over) =
        ctx.effective_request(ctx.hand_over, before_request.as_ref());
    let (hand_over, _capture_scope) = match capture {
        Some(capture) => {
            let updated = Arc::new(base_hand_over.capturing(capture.clone()));
            let scope = ctx.attempt_pages.scoped_hand_over(Arc::clone(&updated));
            (updated, Some(scope))
        }
        None => (base_hand_over, None),
    };
    let (page_id, navigated) = match open_browser_page(
        ctx,
        session,
        tiers,
        &hand_over,
        &request,
        filter_lists_off,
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
            hand_over.fetch_admission.give_back();
            note_redirects(ctx, &redirects, how);
            outcome.answer = answer;
            if sent_at.is_some() {
                outcome.sent_at = sent_at;
            }
            if revisit_meta.is_some() {
                outcome.revisit_meta = revisit_meta;
            }
            return outcome;
        }
    };
    hand_over.fetch_admission.give_back();
    if let Some(answer) =
        check_browser_reached(ctx, tiers, &hand_over, &page_id, &navigated, how).await
    {
        outcome.answer = answer;
        return outcome;
    }
    if let Some(refused) = refused_type(tiers, &page_id, run.identity(), leased).await {
        outcome.answer = refused;
        return outcome;
    }
    let after = after_fetch(navigated.response.is_some(), true);
    if let Err(answer) = ctx
        .ended_in_after(
            tiers,
            after,
            hook_call::StageContext {
                tier: Some(&FetchTier::Browser),
                response: navigated.response.as_ref(),
                page: Some(hook_call::CallingPage::new(&page_id, &session.session.id)),
                settings_hooks_already_ran: true,
                ..hook_call::StageContext::default()
            },
            before_request.as_ref(),
        )
        .await
    {
        tiers.close_browser(&page_id).await;
        outcome.answer = answer;
        return outcome;
    }
    let browser = TierChoice {
        tier: FetchTier::Browser,
        forced: choice.forced.clone().filter(|_| how == Chosen::AsChosen),
    };
    let encoding = read_by_browser(tiers, &page_id, navigated.response.as_ref());
    let forwarded = match &navigated.response {
        Some(response) => tiers.browser_forwarded(&page_id, response).await,
        None => false,
    };
    let document = navigated.response.clone().map(|response| {
        Box::new(Document {
            response,
            forwarded,
        })
    });
    outcome.document = document;
    let certificate_exception = match &navigated.response {
        Some(response) => tiers.browser_exception(&page_id, &response.url).await,
        None => None,
    };
    record_tier(RecordTierArgs {
        trace: run.trace(),
        leased,
        lease,
        tier: tier_provenance(&browser, how),
        no_wall_test: false,
        encoding: encoding.clone(),
        certificate_exception,
        origin: None,
    })
    .await;
    let answer = browser_revisit_or_handle(
        ctx,
        session,
        BrowserHandleArgs {
            tiers,
            page_id: &page_id,
            response: navigated.response,
            forwarded,
            how,
            before_request: before_request.as_ref(),
        },
        &mut outcome,
    )
    .await;
    if matches!(answer, Answer::Handled(_)) {
        note_redirects(ctx, &hand_over.browser_chain.redirects(), how);
    }
    let ended_at = tiers.browser_ended_at(&page_id);
    if let Some(final_url) = ended_at.as_deref().or_else(|| {
        outcome
            .document
            .as_ref()
            .map(|doc| doc.response.url.as_str())
    }) {
        lease.set_final_url(final_url);
    }
    let sample_facts = tiers.browser_sample_facts(&page_id).await;
    let healthy = matches!(answer, Answer::Handled(_));
    tiers
        .release_browser(run.identity(), &page_id, healthy)
        .await;
    outcome.answer = answer;
    outcome.has_document = true;
    outcome.encoding = encoding.map(|encoding| encoding.encoding);
    outcome.url = ended_at;
    outcome.removed_fields = sample_facts.removed_fields;
    outcome.sample_facts = sample_facts;
    outcome
}

async fn browser_revisit_or_handle(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    args: BrowserHandleArgs<'_>,
    outcome: &mut TierOutcome,
) -> Answer {
    let BrowserHandleArgs {
        tiers,
        page_id,
        response,
        forwarded,
        how,
        before_request,
    } = args;
    if let Some(ended) = ctx.revisit_gone(
        response.as_ref().map(|r| r.status),
        FetchTier::Browser,
        how,
        outcome,
    ) {
        return ended;
    }
    if let Some(ended) = ctx.status_rejected(response.as_ref(), forwarded, outcome) {
        return ended;
    }
    match ctx
        .browser_revisit_unchanged(tiers, page_id, response.as_ref(), how, outcome)
        .await
    {
        Ok(true) => return Answer::Unchanged,
        Ok(false) => {}
        Err(ended) => return ended,
    }
    ctx.in_flight.lock().await.went_on(
        ctx.run,
        &ctx.leased.crawl_request.id,
        InFlightPhase::Handling,
    );
    let params = ctx.params(
        session.session,
        FetchTier::Browser,
        page_id.clone(),
        response,
    );
    ctx.page_ready(&params, before_request, outcome).await
}
