//! [`DocumentTier`] adapter for [`super::PageTier`]: drives `http`,
//! `browser_fetch`, `discovered_api`, and transport-only in-memory
//! `light_browser` (when no `BrowserPages` adapter is registered) through
//! [`super::run_tier`] and [`super::finish_opened_page`].

use std::sync::Arc;

use goodfetch_engine::CallError;
use goodfetch_fetch_tier::{
    Chosen, FetchTiers, HandOver, HttpTier, Judged, PAGE_CHECK_CALL, PageFacts, RemovedFields,
    ReplayPlan, Request, Requester, Stop, TierChoice, Unfollowed, tier_provenance,
};
use goodfetch_frontier::revisit::RevisitHeaders;
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::crawl::ATTEMPT_ENDED;
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::hook::CrawlHookStage;
use goodfetch_protocol::foxhound::provenance::{ResponseOrigin, TierProvenance};
use goodfetch_protocol::page::{LOGGED_OUT, PageId, PageResponse};
use goodfetch_protocol::site_preferences::ResponseSitePreferences;
use goodfetch_session_pool::escalation::Action;

use super::super::super::document_answer::Document;
use super::super::hook_call::{self, BeforeRequestChanges};
use super::super::site_preferences;
use super::super::{Answer, BLOCKED, PAGE_CHECK_FAILED, PageRead, RevisitMeta, Tiering, Unserved};
use super::super::{failed, fetch_failed, run_page_check};
use super::navigated::{LightRunArgs, on_light};
use super::{
    AttemptCtx, Found, HttpFetch, PageTier, RecordTierArgs, RunSession, Served, TierOutcome,
    TierStep, address_check, after_fetch, before_fetch, escalated_call, escalated_unhandled,
    judged_with, light_browser_unsent_auto, record_block, record_tier, run_tier,
};
use crate::run_state::Asking;

/// Concrete internal [`PageTier`] adapter for document-tier fetches (`http`,
/// `browser_fetch`, `discovered_api`, transport-only in-memory
/// `light_browser`, and `fetch.tier_race` first-request winners).
pub(in super::super) struct DocumentTier<'a> {
    tiering: &'a Tiering,
    http: &'a HttpTier,
    choice: &'a TierChoice,
    plan: Option<&'a ReplayPlan>,
    no_wall_test: bool,
    how: Chosen,
    already_judged: bool,
    run_after_hooks: bool,
    revisit_tier: FetchTier,
}

impl<'a> DocumentTier<'a> {
    /// Adapter for a winning `fetch.tier_race` first request whose page was
    /// already opened, checked by [`found`], and judged by [`super::judged`]
    /// during the race (ADRs 0040, 0129, and 0139).
    pub(in super::super) fn raced(
        tiering: &'a Tiering,
        http: &'a HttpTier,
        sent_on: FetchTier,
    ) -> Self {
        Self {
            tiering,
            http,
            choice: &super::FETCHED,
            plan: None,
            no_wall_test: false,
            how: Chosen::Raced,
            already_judged: true,
            run_after_hooks: false,
            revisit_tier: sent_on,
        }
    }
}

/// An open document-tier page held between [`PageTier::open`] and
/// [`PageTier::close_unhandled`] / [`PageTier::close_after_handle`].
pub(in super::super) struct OpenedDocument<'t> {
    served: Served<'t>,
    facts: PageFacts,
    sent_on: FetchTier,
    calls_sent_on: Option<FetchTier>,
    navigates: bool,
    lesson: Option<goodfetch_frontier::Lesson>,
}

impl<'t> OpenedDocument<'t> {
    /// Wraps an already-opened and judged first-request page from a tier race
    /// for [`super::finish_opened_page`].
    pub(in super::super) fn from_raced(
        served: Served<'t>,
        facts: PageFacts,
        sent_on: FetchTier,
    ) -> Self {
        Self {
            served,
            facts,
            sent_on,
            calls_sent_on: None,
            navigates: false,
            lesson: None,
        }
    }
}

impl<'a> PageTier for DocumentTier<'a> {
    type Page = OpenedDocument<'a>;

    fn pre_open_stages(&self) -> &'static [CrawlHookStage] {
        // Lightpanda navigates to the request's URL; the other document tiers
        // fetch it (ADR 0104).
        before_fetch(self.choice.tier == FetchTier::LightBrowser)
    }

    fn before_tier(&self) -> &FetchTier {
        &self.choice.tier
    }

    fn how(&self) -> Chosen {
        self.how
    }

    fn revisit_tier(&self) -> FetchTier {
        self.revisit_tier.clone()
    }

    fn handle_tier(&self) -> FetchTier {
        self.choice.tier.clone()
    }

    fn pre_open_check(
        &self,
        ctx: &AttemptCtx<'_>,
        _session: RunSession<'_>,
        before_request: Option<&BeforeRequestChanges>,
        outcome: &mut TierOutcome,
    ) -> impl Future<Output = Option<TierStep>> {
        if self.choice.tier == FetchTier::LightBrowser && self.choice.forced.is_none() {
            let (effective, _, effective_hand_over) =
                ctx.effective_request(ctx.hand_over, before_request);
            return std::future::ready(light_browser_unsent_auto(
                &effective,
                &effective_hand_over,
                self.how,
                outcome,
            ));
        }
        std::future::ready(None)
    }

    async fn open(
        &self,
        ctx: &AttemptCtx<'_>,
        session: RunSession<'_>,
        before_request: Option<&BeforeRequestChanges>,
    ) -> Result<Self::Page, Unserved> {
        let client = session.client(ctx, &self.tiering.tiers, self.http);
        let sent_on = client.sent_on(self.choice.tier.clone());
        let calls_sent_on = self.plan.map(|_| client.sent_on(FetchTier::Http));
        let (served, facts) = document(
            ctx,
            session,
            self.tiering,
            &client,
            self.choice,
            ctx.hand_over,
            before_request,
        )
        .await?;
        Ok(OpenedDocument {
            served,
            facts,
            sent_on,
            calls_sent_on,
            navigates: self.choice.tier == FetchTier::LightBrowser,
            lesson: None,
        })
    }

    fn pre_hook_check(
        &self,
        _ctx: &AttemptCtx<'_>,
        page: Self::Page,
    ) -> impl Future<Output = Result<Self::Page, Answer>> {
        std::future::ready(Ok(page))
    }

    async fn apply_after_hooks(
        &self,
        ctx: &AttemptCtx<'_>,
        session: RunSession<'_>,
        mut page: Self::Page,
        before_request: Option<&BeforeRequestChanges>,
        outcome: &mut TierOutcome,
    ) -> Result<Self::Page, Answer> {
        outcome.document = page.facts.response.clone().map(|response| {
            Box::new(Document {
                response,
                forwarded: page.facts.forwarded,
            })
        });
        outcome.response_origin.clone_from(&page.facts.origin);
        outcome.discovered_feeds = page
            .facts
            .discovered_feeds
            .iter()
            .map(ToString::to_string)
            .collect();
        if !self.run_after_hooks {
            return Ok(page);
        }
        // Its after-response Hooks see the response before anything judges
        // it; an attempt they end closes its page as `page.served` drops.
        let page_id = page.served.page_id().clone();
        let after = after_fetch(page.facts.response.is_some(), page.navigates);
        let after_ctx = hook_call::StageContext::after_fetch(
            &self.choice.tier,
            page.facts.response.as_ref(),
            hook_call::CallingPage::new(&page_id, &session.session.id),
            false,
        );
        match Box::pin(ctx.ended_in_after(&self.tiering.tiers, after, after_ctx, before_request))
            .await
        {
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
                page.facts = updated;
                Ok(page)
            }
            Ok(None) => Ok(page),
            Err(ended) => Err(ended),
        }
    }

    async fn inspect_and_record_tier(
        &self,
        ctx: &AttemptCtx<'_>,
        session: RunSession<'_>,
        page: Self::Page,
        outcome: &mut TierOutcome,
    ) -> Result<Self::Page, TierStep> {
        let page_id = page.served.page_id().clone();
        // A `discovered_api` page replays its Label's calls (ADR 0020).
        if let Some(plan) = self.plan {
            self.tiering.tiers.replay_on(&page_id, plan.clone());
        }
        // Provenance names the tier that sent the document, whoever chose
        // it (ADR 0023), and the one a replay's calls are sent on (#2420).
        let recorded = TierProvenance {
            calls_sent_on: page.calls_sent_on.clone(),
            ..tier_provenance(
                &TierChoice {
                    tier: page.sent_on.clone(),
                    ..self.choice.clone()
                },
                self.how,
            )
        };
        if !self.already_judged {
            let args = InspectArgs {
                choice: self.choice,
                how: self.how,
                recorded: &recorded,
                no_wall_test: self.no_wall_test,
            };
            match found(&self.tiering.tiers, &page_id, &page.facts).await {
                Found::Unreadable(call) => {
                    let response = ResponseProvenance {
                        origin: page.facts.origin.clone(),
                        site_preferences: page.facts.use_signals.response_site_preferences(),
                    };
                    let _ = page.served.close();
                    return Err(handle_unreadable(ctx, &args, response, call, outcome).await);
                }
                Found::Blocked(cause, error) => {
                    let response = ResponseProvenance {
                        origin: page.facts.origin.clone(),
                        site_preferences: page.facts.use_signals.response_site_preferences(),
                    };
                    let _ = page.served.close();
                    return Err(handle_found_block(
                        ctx,
                        session,
                        &args,
                        response,
                        FoundBlock { cause, error },
                        outcome,
                    )
                    .await);
                }
                Found::Readable => {}
            }
        }
        record_tier(RecordTierArgs {
            trace: ctx.run.trace(),
            leased: ctx.leased,
            lease: ctx.lease,
            tier: recorded,
            no_wall_test: self.no_wall_test,
            encoding: page.facts.encoding.clone(),
            certificate_exception: page.facts.certificate_exception.clone(),
            origin: page.facts.origin.clone(),
            purpose: ctx.hand_over.of_run.site_preferences.declared_purpose(),
            site_preferences: page.facts.use_signals.response_site_preferences(),
        })
        .await;
        if matches!(
            page.facts.origin,
            Some(ResponseOrigin::ResponseCache { .. })
        ) {
            let _ = ctx.run.charging().reclassify_request_as_cache_hit().await;
        }
        Ok(page)
    }

    fn response_and_forwarded<'p>(&self, page: &'p Self::Page) -> (Option<&'p PageResponse>, bool) {
        (page.facts.response.as_ref(), page.facts.forwarded)
    }

    async fn judge_page(
        &self,
        ctx: &AttemptCtx<'_>,
        session: RunSession<'_>,
        page: Self::Page,
        outcome: &mut TierOutcome,
    ) -> Result<Self::Page, TierStep> {
        if self.already_judged {
            return Ok(page);
        }
        let page_id = page.served.page_id().clone();
        if let Some(step) = judge_unhandled(
            ctx,
            session,
            JudgeArgs {
                tiering: self.tiering,
                page_id: &page_id,
                facts: &page.facts,
                choice: self.choice,
                how: self.how,
            },
            outcome,
        )
        .await
        {
            let _ = page.served.close();
            return Err(step);
        }
        Ok(page)
    }

    fn check_revisit(
        &self,
        ctx: &AttemptCtx<'_>,
        page: &Self::Page,
        outcome: &mut TierOutcome,
    ) -> impl Future<Output = Option<Answer>> {
        std::future::ready(ctx.http_revisit_ending(
            &page.facts,
            self.revisit_tier(),
            self.how,
            outcome,
        ))
    }

    async fn prepare_for_handle(&self, ctx: &AttemptCtx<'_>, page: &mut Self::Page) {
        let page_id = page.served.page_id().clone();
        self.tiering.tiers.commit_cached(&page_id).await;
        page.lesson = read_lesson(ctx, &self.tiering.tiers, &page_id, self.how).await;
        if let Some(ref response) = page.facts.response {
            ctx.lease.set_final_url(&response.url);
        }
    }

    fn handle_target(&self, page: &mut Self::Page) -> (PageId, Option<PageResponse>) {
        (page.served.page_id().clone(), page.facts.response.take())
    }

    fn close_unhandled(
        &self,
        _ctx: &AttemptCtx<'_>,
        page: Self::Page,
        _outcome: &mut TierOutcome,
    ) -> impl Future<Output = ()> {
        let _ = page.served.close();
        std::future::ready(())
    }

    fn close_after_handle(
        &self,
        _ctx: &AttemptCtx<'_>,
        page: Self::Page,
        answer: Answer,
        outcome: &mut TierOutcome,
    ) -> impl Future<Output = ()> {
        let closed = page.served.close();
        let removed_fields = closed
            .as_ref()
            .map_or(RemovedFields::EMPTY, |facts| facts.removed_fields);
        let escalated = escalated_call(outcome, closed);
        outcome.answer = answer;
        outcome.escalated = escalated;
        outcome.has_document = page.facts.not_document.is_none();
        outcome.encoding = page.facts.encoding.map(|encoding| encoding.encoding);
        outcome.url = outcome
            .document
            .as_ref()
            .map(|doc| doc.response.url.clone());
        outcome.removed_fields = removed_fields;
        outcome.lesson = page.lesson.map(Box::new);
        std::future::ready(())
    }
}

struct InspectArgs<'a> {
    choice: &'a TierChoice,
    how: Chosen,
    recorded: &'a TierProvenance,
    no_wall_test: bool,
}

struct ResponseProvenance {
    origin: Option<ResponseOrigin>,
    site_preferences: Option<ResponseSitePreferences>,
}

struct FoundBlock {
    cause: BlockCause,
    error: CallError,
}

/// One run on a document tier (`http`, `browser_fetch`, `discovered_api`, or
/// transport-only in-memory `light_browser`), or routed through
/// [`super::navigated::NavigatedTier`] when `light_browser` is browser-backed.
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
            LightRunArgs {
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
    let tier = DocumentTier {
        tiering,
        http,
        choice,
        plan,
        no_wall_test,
        how,
        already_judged: false,
        run_after_hooks: true,
        revisit_tier: choice.tier.clone(),
    };
    run_tier(&tier, ctx, session, permit).await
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

async fn handle_unreadable(
    ctx: &AttemptCtx<'_>,
    args: &InspectArgs<'_>,
    response: ResponseProvenance,
    call: &'static str,
    outcome: &mut TierOutcome,
) -> TierStep {
    record_tier(RecordTierArgs {
        trace: ctx.run.trace(),
        leased: ctx.leased,
        lease: ctx.lease,
        tier: args.recorded.clone(),
        no_wall_test: args.no_wall_test,
        encoding: None,
        certificate_exception: None,
        origin: response.origin,
        purpose: ctx.hand_over.of_run.site_preferences.declared_purpose(),
        site_preferences: response.site_preferences,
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
    args: &InspectArgs<'_>,
    response: ResponseProvenance,
    block: FoundBlock,
    outcome: &mut TierOutcome,
) -> TierStep {
    let (run, leased, lease) = (ctx.run, ctx.leased, ctx.lease);
    let FoundBlock { cause, error } = block;
    outcome.sent_at = Some(run.identity().clock().wall());
    record_tier(RecordTierArgs {
        trace: run.trace(),
        leased,
        lease,
        tier: args.recorded.clone(),
        no_wall_test: args.no_wall_test,
        encoding: None,
        certificate_exception: None,
        origin: response.origin,
        purpose: ctx.hand_over.of_run.site_preferences.declared_purpose(),
        site_preferences: response.site_preferences,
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
    match judged_with(tiers, page_id, page_check.as_ref()).await {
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
            let message = "The resumed Session reached a login page on a tier short of the browser and escalates to the recovery ladder.";
            Some(TierStep::Completed(escalated_unhandled(
                std::mem::replace(outcome, TierOutcome::empty()),
                LOGGED_OUT.name,
                message,
                PAGE_CHECK_CALL,
            )))
        }
        Some(Judged::Failed(error)) => {
            outcome.answer = failed(&error);
            Some(TierStep::Ended(std::mem::replace(
                outcome,
                TierOutcome::empty(),
            )))
        }
        Some(Judged::Escalated) => {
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
    tiers: &FetchTiers,
    page_id: &PageId,
    facts: &PageFacts,
) -> Found {
    if let Some(call) = facts.escalated {
        return Found::Unreadable(call);
    }
    if let Some((block, error)) = tiers.block(page_id).await {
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
