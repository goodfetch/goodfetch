//! [`NavigatedTier`] adapter for [`super::PageTier`]: drives `browser` and
//! browser-backed `light_browser` (live Lightpanda and scripted in-memory
//! `BrowserPages`) through [`super::run_tier`] and [`super::finish_opened_page`]
//! with full ADR 0104 Hook and ADR 0139 Continuous crawl Revisit parity.

use std::sync::Arc;

use goodfetch_engine::CallError;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_fetch_tier::{
    Capture, Chosen, FetchTiers, HandOver, HandOverScope, HttpTier, Redirected, Request,
    TierChoice, Unfollowed, tier_provenance,
};
use goodfetch_protocol::browser_cache::PinnedBy;
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::hook::CrawlHookStage;
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::foxhound::provenance::EncodingProvenance;
use goodfetch_protocol::page::{PageId, PageResponse};

use super::super::super::document_answer::Document;
use super::super::hook_call::{self, BeforeRequestChanges};
use super::super::site_preferences;
use super::super::{Answer, Tiering, Unserved, failed};
use super::document::unfollowed_to_unserved;
use super::{
    AttemptCtx, PageTier, RecordTierArgs, RunSession, TierOutcome, TierStep, address_check,
    after_fetch, check_browser_reached_page, light_browser_unsent_auto, reached_through_trap,
    read_by_browser, record_tier, refused_type, run_tier,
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

    fn mark_closed(&mut self) {
        self.page_id = None;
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

/// Handle for an open navigated page (`browser` or browser-backed
/// `light_browser`), retaining synchronous drop cleanup for `light_browser`.
enum NavigatedPage<'t> {
    Light(ServedLight<'t>),
    Browser {
        tiers: &'t FetchTiers,
        page_id: Option<PageId>,
    },
}

impl NavigatedPage<'_> {
    fn id(&self) -> &PageId {
        match self {
            Self::Light(served) => served.id(),
            Self::Browser { page_id, .. } => page_id
                .as_ref()
                .expect("invariant: a browser page is held until it is closed or released"),
        }
    }

    fn mark_closed(&mut self) {
        match self {
            Self::Light(served) => served.mark_closed(),
            Self::Browser { page_id, .. } => {
                *page_id = None;
            }
        }
    }

    async fn close(self) {
        match self {
            Self::Light(served) => served.close().await,
            Self::Browser { tiers, mut page_id } => {
                if let Some(id) = page_id.take() {
                    tiers.close_browser(&id).await;
                }
            }
        }
    }

    async fn release(self, run: &RunIdentity, healthy: bool) {
        match self {
            Self::Light(served) => served.close().await,
            Self::Browser { tiers, mut page_id } => {
                if let Some(id) = page_id.take() {
                    tiers.release_browser(run, &id, healthy).await;
                }
            }
        }
    }
}

enum NavigatedKind<'a> {
    Light {
        http: &'a HttpTier,
        no_wall_test: bool,
    },
    Browser {
        capture: Option<&'a Capture>,
        filter_lists_off: bool,
    },
}

/// Concrete internal [`PageTier`] adapter for navigated browser tiers
/// (`browser` and browser-backed `light_browser`).
pub(super) struct NavigatedTier<'a> {
    tiers: &'a FetchTiers,
    choice: &'a TierChoice,
    how: Chosen,
    kind: NavigatedKind<'a>,
}

/// An open navigated page held between [`PageTier::open`] and
/// [`PageTier::close_unhandled`] / [`PageTier::close_after_handle`].
pub(super) struct OpenedNavigated<'t> {
    handle: NavigatedPage<'t>,
    response: Option<PageResponse>,
    hand_over: Arc<HandOver>,
    _capture_scope: Option<HandOverScope>,
    encoding: Option<EncodingProvenance>,
    forwarded: bool,
}

impl<'a> PageTier for NavigatedTier<'a> {
    type Page = OpenedNavigated<'a>;

    fn pre_open_stages(&self) -> &'static [CrawlHookStage] {
        &[CrawlHookStage::BeforeRequest]
    }

    fn before_tier(&self) -> &FetchTier {
        match self.kind {
            NavigatedKind::Light { .. } => &self.choice.tier,
            NavigatedKind::Browser { .. } => &FetchTier::Browser,
        }
    }

    fn how(&self) -> Chosen {
        self.how
    }

    fn revisit_tier(&self) -> FetchTier {
        match self.kind {
            NavigatedKind::Light { .. } => FetchTier::LightBrowser,
            NavigatedKind::Browser { .. } => FetchTier::Browser,
        }
    }

    fn handle_tier(&self) -> FetchTier {
        self.revisit_tier()
    }

    async fn pre_open_check(
        &self,
        ctx: &AttemptCtx<'_>,
        session: RunSession<'_>,
        before_request: Option<&BeforeRequestChanges>,
        outcome: &mut TierOutcome,
    ) -> Option<TierStep> {
        match self.kind {
            NavigatedKind::Light { .. } => {
                if self.choice.forced.is_none() {
                    let (request, _, hand_over) =
                        ctx.effective_request(ctx.hand_over, before_request);
                    return light_browser_unsent_auto(&request, &hand_over, self.how, outcome);
                }
                None
            }
            NavigatedKind::Browser { .. } => {
                if let Err(answer) =
                    check_browser_start(ctx, session, outcome.rewritten_url.as_ref()).await
                {
                    outcome.answer = answer;
                    return Some(TierStep::Ended(std::mem::replace(
                        outcome,
                        TierOutcome::empty(),
                    )));
                }
                if !matches!(self.how, Chosen::Sample(_))
                    && let Some(decoy) = reached_through_trap(ctx.leased)
                {
                    tracing::debug!(
                        run_id = %ctx.run.identity().id(),
                        work_item = %ctx.leased.crawl_request.id,
                        "a page reached through a suspected trap link is a decoy on the browser tier"
                    );
                    outcome.answer = decoy;
                    return Some(TierStep::Ended(std::mem::replace(
                        outcome,
                        TierOutcome::empty(),
                    )));
                }
                None
            }
        }
    }

    async fn open(
        &self,
        ctx: &AttemptCtx<'_>,
        session: RunSession<'_>,
        before_request: Option<&BeforeRequestChanges>,
    ) -> Result<Self::Page, Unserved> {
        match self.kind {
            NavigatedKind::Light { http, .. } => {
                let client = session.client(ctx, self.tiers, http);
                let (request, parsed_url, hand_over) =
                    ctx.effective_request(ctx.hand_over, before_request);
                let opened = open_light_page(
                    ctx,
                    session,
                    OpenLightArgs {
                        tiers: self.tiers,
                        http: &client,
                        serve_request: goodfetch_fetch_tier::ServeRequest {
                            request: &request,
                            parsed_url: parsed_url.as_ref(),
                        },
                        choice: self.choice,
                        hand_over: &hand_over,
                        before_request,
                    },
                )
                .await;
                hand_over.fetch_admission.give_back();
                let (page_id, navigated) = opened?;
                Ok(OpenedNavigated {
                    handle: NavigatedPage::Light(ServedLight::new(self.tiers, page_id)),
                    response: navigated.response,
                    hand_over,
                    _capture_scope: None,
                    encoding: None,
                    forwarded: false,
                })
            }
            NavigatedKind::Browser {
                capture,
                filter_lists_off,
            } => {
                let (request, _, base_hand_over) =
                    ctx.effective_request(ctx.hand_over, before_request);
                let (hand_over, capture_scope) = match capture {
                    Some(capture) => {
                        let updated = Arc::new(base_hand_over.capturing(capture.clone()));
                        let scope = ctx.attempt_pages.scoped_hand_over(Arc::clone(&updated));
                        (updated, Some(scope))
                    }
                    None => (base_hand_over, None),
                };
                let opened = open_browser_page(
                    ctx,
                    session,
                    self.tiers,
                    &hand_over,
                    &request,
                    filter_lists_off,
                    before_request,
                )
                .await;
                hand_over.fetch_admission.give_back();
                let (page_id, navigated) = opened?;
                Ok(OpenedNavigated {
                    handle: NavigatedPage::Browser {
                        tiers: self.tiers,
                        page_id: Some(page_id),
                    },
                    response: navigated.response,
                    hand_over,
                    _capture_scope: capture_scope,
                    encoding: None,
                    forwarded: false,
                })
            }
        }
    }

    async fn pre_hook_check(
        &self,
        ctx: &AttemptCtx<'_>,
        mut page: Self::Page,
    ) -> Result<Self::Page, Answer> {
        let page_id = page.handle.id().clone();
        if let Some(redirects) = check_browser_reached_page(
            self.tiers,
            &page.hand_over,
            &page_id,
            page.response.as_ref(),
        )
        .await
        {
            page.handle.mark_closed();
            note_redirects(ctx, &redirects, self.how);
            return Err(Answer::Refused(SkipReason::Duplicate));
        }
        if let Some(refused) =
            refused_type(self.tiers, &page_id, ctx.run.identity(), ctx.leased).await
        {
            page.handle.mark_closed();
            return Err(refused);
        }
        Ok(page)
    }

    async fn apply_after_hooks(
        &self,
        ctx: &AttemptCtx<'_>,
        session: RunSession<'_>,
        page: Self::Page,
        before_request: Option<&BeforeRequestChanges>,
        _outcome: &mut TierOutcome,
    ) -> Result<Self::Page, Answer> {
        let after = after_fetch(page.response.is_some(), true);
        let after_ctx = hook_call::StageContext::after_fetch(
            self.before_tier(),
            page.response.as_ref(),
            hook_call::CallingPage::new(page.handle.id(), &session.session.id),
            true,
        );
        if let Err(ended) = ctx
            .ended_in_after(self.tiers, after, after_ctx, before_request)
            .await
        {
            page.handle.close().await;
            return Err(ended);
        }
        Ok(page)
    }

    async fn inspect_and_record_tier(
        &self,
        ctx: &AttemptCtx<'_>,
        _session: RunSession<'_>,
        mut page: Self::Page,
        outcome: &mut TierOutcome,
    ) -> Result<Self::Page, TierStep> {
        let page_id = page.handle.id().clone();
        let encoding = read_by_browser(self.tiers, &page_id, page.response.as_ref());
        let (forwarded, certificate_exception, recorded, no_wall_test) = match self.kind {
            NavigatedKind::Light { no_wall_test, .. } => (
                false,
                page.response
                    .as_ref()
                    .and_then(|response| self.tiers.light_exception(&page_id, &response.url)),
                tier_provenance(self.choice, self.how),
                no_wall_test,
            ),
            NavigatedKind::Browser { .. } => {
                let forwarded = match &page.response {
                    Some(response) => self.tiers.browser_forwarded(&page_id, response).await,
                    None => false,
                };
                let certificate_exception = match &page.response {
                    Some(response) => self.tiers.browser_exception(&page_id, &response.url).await,
                    None => None,
                };
                let browser_choice = TierChoice {
                    tier: FetchTier::Browser,
                    forced: self
                        .choice
                        .forced
                        .clone()
                        .filter(|_| self.how == Chosen::AsChosen),
                };
                (
                    forwarded,
                    certificate_exception,
                    tier_provenance(&browser_choice, self.how),
                    false,
                )
            }
        };
        page.encoding = encoding.clone();
        page.forwarded = forwarded;
        outcome.document = page.response.clone().map(|response| {
            Box::new(Document {
                response,
                forwarded,
            })
        });
        record_tier(RecordTierArgs {
            trace: ctx.run.trace(),
            leased: ctx.leased,
            lease: ctx.lease,
            tier: recorded,
            no_wall_test,
            encoding,
            certificate_exception,
            origin: None,
        })
        .await;
        Ok(page)
    }

    fn response_and_forwarded<'p>(&self, page: &'p Self::Page) -> (Option<&'p PageResponse>, bool) {
        (page.response.as_ref(), page.forwarded)
    }

    fn judge_page(
        &self,
        _ctx: &AttemptCtx<'_>,
        _session: RunSession<'_>,
        page: Self::Page,
        _outcome: &mut TierOutcome,
    ) -> impl Future<Output = Result<Self::Page, TierStep>> {
        std::future::ready(Ok(page))
    }

    async fn check_revisit(
        &self,
        ctx: &AttemptCtx<'_>,
        page: &Self::Page,
        outcome: &mut TierOutcome,
    ) -> Option<Answer> {
        match ctx
            .browser_revisit_unchanged(
                self.tiers,
                page.handle.id(),
                page.response.as_ref(),
                self.revisit_tier(),
                self.how,
                outcome,
            )
            .await
        {
            Ok(true) => Some(Answer::Unchanged),
            Ok(false) => None,
            Err(ended) => Some(ended),
        }
    }

    fn prepare_for_handle(
        &self,
        _ctx: &AttemptCtx<'_>,
        _page: &mut Self::Page,
    ) -> impl Future<Output = ()> {
        std::future::ready(())
    }

    fn handle_target(&self, page: &mut Self::Page) -> (PageId, Option<PageResponse>) {
        (page.handle.id().clone(), page.response.take())
    }

    async fn close_unhandled(
        &self,
        ctx: &AttemptCtx<'_>,
        page: Self::Page,
        outcome: &mut TierOutcome,
    ) {
        let page_id = page.handle.id().clone();
        let ended_at = self.tiers.browser_ended_at(&page_id);
        if let Some(final_url) = ended_at
            .as_deref()
            .or_else(|| outcome.document.as_ref().map(|d| d.response.url.as_str()))
        {
            ctx.lease.set_final_url(final_url);
        }
        if matches!(self.kind, NavigatedKind::Browser { .. }) {
            let sample_facts = self.tiers.browser_sample_facts(&page_id).await;
            outcome.has_document = true;
            outcome.encoding = page.encoding.map(|encoding| encoding.encoding);
            outcome.url = ended_at;
            outcome.removed_fields = sample_facts.removed_fields;
            outcome.sample_facts = sample_facts;
        }
        page.handle.release(ctx.run.identity(), false).await;
    }

    async fn close_after_handle(
        &self,
        ctx: &AttemptCtx<'_>,
        page: Self::Page,
        answer: Answer,
        outcome: &mut TierOutcome,
    ) {
        let page_id = page.handle.id().clone();
        let ended_at = self.tiers.browser_ended_at(&page_id);
        let sample_facts = self.tiers.browser_sample_facts(&page_id).await;
        match self.kind {
            NavigatedKind::Light { .. } => {
                let escalated = self.tiers.light_escalated(&page_id);
                let lesson = light_redirects_lesson(ctx, &answer, &page.hand_over, self.how);
                page.handle.close().await;
                let doc_url = outcome.document.as_ref().map(|d| d.response.url.clone());
                let final_url = ended_at.or(doc_url);
                if let Some(ref final_url) = final_url {
                    ctx.lease.set_final_url(final_url);
                }
                outcome.answer = answer;
                outcome.escalated = escalated;
                outcome.has_document = true;
                outcome.encoding = page.encoding.map(|encoding| encoding.encoding);
                outcome.url = final_url;
                outcome.removed_fields = sample_facts.removed_fields;
                outcome.sample_facts = sample_facts;
                outcome.lesson = lesson.map(Box::new);
            }
            NavigatedKind::Browser { .. } => {
                if matches!(answer, Answer::Handled(_)) {
                    note_redirects(ctx, &page.hand_over.browser_chain.redirects(), self.how);
                }
                if let Some(final_url) = ended_at
                    .as_deref()
                    .or_else(|| outcome.document.as_ref().map(|d| d.response.url.as_str()))
                {
                    ctx.lease.set_final_url(final_url);
                }
                let healthy = matches!(answer, Answer::Handled(_));
                page.handle.release(ctx.run.identity(), healthy).await;
                outcome.answer = answer;
                outcome.has_document = true;
                outcome.encoding = page.encoding.map(|encoding| encoding.encoding);
                outcome.url = ended_at;
                outcome.removed_fields = sample_facts.removed_fields;
                outcome.sample_facts = sample_facts;
            }
        }
    }
}

/// Arguments for a browser-backed `light_browser` tier run.
pub(super) struct LightRunArgs<'a> {
    pub(super) tiering: &'a Tiering,
    pub(super) http: &'a HttpTier,
    pub(super) choice: &'a TierChoice,
    pub(super) no_wall_test: bool,
    pub(super) how: Chosen,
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

/// One run of the attempt on a browser-backed `light_browser` page, driven
/// through [`run_tier`] over [`NavigatedTier`].
pub(super) async fn on_light(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    args: LightRunArgs<'_>,
    permit: &mut Option<Asking>,
) -> TierStep {
    let tier = NavigatedTier {
        tiers: &args.tiering.tiers,
        choice: args.choice,
        how: args.how,
        kind: NavigatedKind::Light {
            http: args.http,
            no_wall_test: args.no_wall_test,
        },
    };
    run_tier(&tier, ctx, session, permit).await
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

/// Runs one browser attempt through [`run_tier`] over [`NavigatedTier`],
/// returning an explicit [`TierOutcome`].
pub(in super::super) async fn browser_run(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    args: BrowserRunArgs<'_>,
    permit: &mut Option<Asking>,
) -> TierOutcome {
    let tier = NavigatedTier {
        tiers: args.tiers,
        choice: args.choice,
        how: args.how,
        kind: NavigatedKind::Browser {
            capture: args.capture,
            filter_lists_off: args.filter_lists_off,
        },
    };
    run_tier(&tier, ctx, session, permit).await.into_outcome()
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
