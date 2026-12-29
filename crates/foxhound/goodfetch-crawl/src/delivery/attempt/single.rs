//! Cohesive single-attempt execution entry point for `crawl.run_handler` and
//! `crawl.run_hook` (ADRs 0104, 0105, 0110; Spec #5186, ticket #5194).
//!
//! Reuses `delivery::attempt`'s [`super::tier_driver`] primitives (`found`,
//! `judged_with`), attempt helpers (`status_failure`, `failed`,
//! `run_page_check`), and [`super::hook_call`] dispatch, deadline enforcement,
//! and answer validation so single-attempt test invocations stay in lockstep
//! with live Crawl delivery.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use goodfetch_dataset::Datasets;
use goodfetch_engine::client::ClientRequestError;
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_fetch_tier::{
    FetchTiers, HandOver, HeldPlace, HttpTier, Judged, LabelSettings, PAGE_CHECK_CALL, PageFacts,
    PooledSession, Stop, TierChoice,
};
use goodfetch_frontier::Url;
use goodfetch_protocol::browser_cache::ARTIFACT_UNAVAILABLE_OFFLINE;
use goodfetch_protocol::connection::{CALL_CANCELLED, CLOSED};
use goodfetch_protocol::egress::EGRESS_REFUSED;
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_REQUEST_HANDLE, CrawlRequest, CrawlRequestHandleParams, CrawlRequestHandled,
    HANDLER_FAILED, PushedRecord, RETRY_REQUESTED,
};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::hook::{
    CrawlHookDeclaration, CrawlHookHandleParams, CrawlHookStage, HookPageRef,
};
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::foxhound::provenance::ResponseOrigin;
use goodfetch_protocol::foxhound::run_handler::{AttemptEnd, AttemptEndError};
use goodfetch_protocol::foxhound::run_hook::HookEnd;
use goodfetch_protocol::foxhound::session_pool::ServingSession;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::request::SecretHeader;
use goodfetch_protocol::page::{PageId, PageResponse, SITE_PREFERENCES_REFUSED, SessionId};
use goodfetch_protocol::run::{RECORDING_INVALID, RESPONSE_NOT_RECORDED, RunId};
use serde_json::{Map, Value};

use super::super::failure::{AttemptFailure, reported_block};
pub(crate) use super::hook_call::SingleAskDrain;
use super::hook_call::{
    DirectAskDrain, SingleHookClassifyCtx, SingleHookDispatch, classify_single_hook_answer,
    dispatch_single_hook, single_hook_deadline,
};
use super::tier_driver::{Found, found, judged_with};
use super::{Answer, failed, run_page_check, status_failure};
use crate::crawl_run::CrawlRun;
use crate::invariants::Invariants;
use crate::staging::Staging;

/// Saved document payload passed into a single-attempt page open.
pub(crate) struct SavedDocument {
    pub(crate) parsed_url: Url,
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Bytes,
    pub(crate) origin: Option<ResponseOrigin>,
}

/// Cancel-safe and error-safe guard for the opened served or browser page of
/// a single handler or Hook call.
struct SinglePageGuard {
    tiers: FetchTiers,
    staging: Staging,
    request_id: String,
    lease_epoch: u64,
    run: Arc<CrawlRun>,
    session_id: SessionId,
    page_id: PageId,
    is_browser: bool,
    context: CallContext,
    disarmed: bool,
}

impl SinglePageGuard {
    async fn close(mut self) {
        self.disarmed = true;
        self.staging
            .clear_active_page(&self.request_id, self.lease_epoch);
        if self.is_browser {
            let _ = self
                .tiers
                .retire_browser(self.run.identity().id(), &self.session_id, &self.context)
                .await;
        } else {
            let _ = self.tiers.close(&self.page_id);
        }
    }
}

impl Drop for SinglePageGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        self.staging
            .clear_active_page(&self.request_id, self.lease_epoch);
        if self.is_browser {
            let tiers = self.tiers.clone();
            let run_id = self.run.identity().id().clone();
            let session_id = self.session_id.clone();
            let context = self.context.clone();
            self.run.identity().spawn(async move {
                let _ = tiers.retire_browser(&run_id, &session_id, &context).await;
            });
        } else {
            let _ = self.tiers.close(&self.page_id);
        }
    }
}

/// Cancel-safe guard that retires an ephemeral browser session if the future
/// is dropped before [`SinglePageGuard`] takes over or [`Self::close`] runs.
struct SingleBrowserSessionGuard {
    tiers: FetchTiers,
    run: Arc<CrawlRun>,
    session_id: SessionId,
    context: CallContext,
    disarmed: bool,
}

impl SingleBrowserSessionGuard {
    fn new(
        tiers: FetchTiers,
        run: Arc<CrawlRun>,
        session_id: SessionId,
        context: CallContext,
    ) -> Self {
        Self {
            tiers,
            run,
            session_id,
            context,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }

    async fn close(mut self) {
        self.disarmed = true;
        let _ = self
            .tiers
            .retire_browser(self.run.identity().id(), &self.session_id, &self.context)
            .await;
    }
}

impl Drop for SingleBrowserSessionGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        let tiers = self.tiers.clone();
        let run_id = self.run.identity().id().clone();
        let session_id = self.session_id.clone();
        let context = self.context.clone();
        self.run.identity().spawn(async move {
            let _ = tiers.retire_browser(&run_id, &session_id, &context).await;
        });
    }
}

fn pooled_single_session(session_id: &SessionId) -> PooledSession {
    PooledSession {
        id: session_id.clone(),
        source: None,
        source_origin: None,
        address_ordinal: None,
        proxy_kind: None,
        place: HeldPlace::default(),
        local_cdp: None,
    }
}

fn keeps_responses(hand_over: &HandOver) -> bool {
    hand_over
        .kept_config
        .as_ref()
        .is_some_and(|config| !config.is_empty())
}

/// Inputs for executing one single-attempt `crawl.run_handler` call through
/// `delivery::attempt`.
pub(crate) struct SingleHandlerArgs<'a> {
    pub(crate) run: &'a Arc<CrawlRun>,
    pub(crate) context: &'a CallContext,
    pub(crate) tiers: &'a FetchTiers,
    pub(crate) staging: &'a Staging,
    pub(crate) http_tier: &'a HttpTier,
    pub(crate) hand_over: Arc<HandOver>,
    pub(crate) scope: Arc<()>,
    pub(crate) crawl_request: CrawlRequest,
    pub(crate) session: ServingSession,
    pub(crate) effective_tier: FetchTier,
    pub(crate) choice: TierChoice,
    pub(crate) attempt_num: u32,
    pub(crate) lease_epoch: u64,
}

struct OpenedSinglePage {
    page_id: PageId,
    response: Option<PageResponse>,
    facts: Option<PageFacts>,
    is_browser: bool,
}

async fn open_single_browser_page<D: SingleAskDrain>(
    run: &Arc<CrawlRun>,
    tiers: &FetchTiers,
    hand_over: &Arc<HandOver>,
    session_id: &SessionId,
    crawl_request: &CrawlRequest,
    context: &CallContext,
    asks: &mut D,
) -> Result<(PageId, Option<PageResponse>), CallError> {
    let pooled = pooled_single_session(session_id);
    let mut session_guard = SingleBrowserSessionGuard::new(
        tiers.clone(),
        Arc::clone(run),
        session_id.clone(),
        context.clone(),
    );
    match asks
        .drive(tiers.browser(hand_over, &pooled, crawl_request, context))
        .await
    {
        Ok((page_id, navigated)) => {
            session_guard.disarm();
            Ok((page_id, navigated.response))
        }
        Err(error) => {
            session_guard.close().await;
            Err(error)
        }
    }
}

async fn open_single_handler_page<D: SingleAskDrain>(
    args: &SingleHandlerArgs<'_>,
    document: SavedDocument,
    asks: &mut D,
) -> Result<Result<OpenedSinglePage, AttemptEnd>, CallError> {
    if args.effective_tier == FetchTier::Browser {
        return match open_single_browser_page(
            args.run,
            args.tiers,
            &args.hand_over,
            &args.session.id,
            &args.crawl_request,
            args.context,
            asks,
        )
        .await
        {
            Ok((page_id, response)) => Ok(Ok(OpenedSinglePage {
                page_id,
                response,
                facts: None,
                is_browser: true,
            })),
            Err(error) => {
                single_browser_error_end(args.hand_over.take_browser_stop(), error).map(Err)
            }
        };
    }
    let page_id = match args
        .run
        .serve_saved(
            args.tiers,
            args.http_tier,
            &args.choice,
            &args.hand_over,
            document.parsed_url,
            document.status,
            document.headers,
            document.body,
            document.origin,
        )
        .await
    {
        Ok(page_id) => page_id,
        Err(stop) => return Ok(Err(single_stop_end(stop))),
    };
    let facts = args.tiers.facts(&page_id);
    let response = facts.as_ref().and_then(|f| f.response.clone());
    Ok(Ok(OpenedSinglePage {
        page_id,
        response,
        facts,
        is_browser: false,
    }))
}

/// Executes one single-attempt `crawl.run_handler` invocation on `browser` or
/// saved-document tier, applying canonical pre-handler block, status, and
/// `session.page_check` rules from `delivery::attempt`.
pub(crate) async fn execute_single_handler<D: SingleAskDrain>(
    args: SingleHandlerArgs<'_>,
    document: SavedDocument,
    asks: &mut D,
) -> Result<AttemptEnd, CallError> {
    let run_id = args.run.identity().id().clone();
    let request_id = args.crawl_request.id.clone();
    let label = args.crawl_request.label.clone();
    let _attempt_pages = args.tiers.attempt_pages(Arc::clone(&args.hand_over));

    let OpenedSinglePage {
        page_id,
        response,
        facts,
        is_browser,
    } = match open_single_handler_page(&args, document, asks).await? {
        Ok(opened) => opened,
        Err(early_end) => return Ok(early_end),
    };

    args.staging.set_active_page(
        &request_id,
        args.lease_epoch,
        page_id.clone(),
        args.effective_tier.clone(),
        label,
        keeps_responses(&args.hand_over),
    );
    let page_guard = SinglePageGuard {
        tiers: args.tiers.clone(),
        staging: args.staging.clone(),
        request_id,
        lease_epoch: args.lease_epoch,
        run: Arc::clone(args.run),
        session_id: args.session.id.clone(),
        page_id: page_id.clone(),
        is_browser,
        context: args.context.clone(),
        disarmed: false,
    };

    let early_end = check_page_before_handler(
        args.run,
        args.tiers,
        &args.hand_over,
        &page_id,
        response.as_ref(),
        facts.as_ref(),
        is_browser,
    )
    .await;

    let ended_result: Result<AttemptEnd, CallError> = if let Some(early) = early_end {
        Ok(early)
    } else {
        let handle_params = CrawlRequestHandleParams {
            run_id,
            crawl_request: args.crawl_request,
            attempt: args.attempt_num,
            lease_epoch: args.lease_epoch,
            session: args.session,
            tier: args.effective_tier,
            page_id: page_id.clone(),
            response,
        };
        match args
            .context
            .client()
            .send_noted::<CrawlRequestHandled>(&CRAWL_REQUEST_HANDLE, &handle_params, |_| {})
            .await
        {
            Ok(mut sent) => {
                let answer = asks.drive(sent.answer()).await;
                let escalated = (!is_browser)
                    .then(|| args.tiers.facts(&page_id).and_then(|f| f.escalated))
                    .flatten();
                Ok(classify_handler_answer(answer, escalated))
            }
            Err(error) => Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!("crawl.run_handler failed to send crawl_request.handle: {error}"),
            )),
        }
    };

    drop(args.scope);
    page_guard.close().await;
    ended_result
}

/// Inputs for executing one single-attempt `crawl.run_hook` call through
/// `delivery::attempt`.
pub(crate) struct SingleHookArgs<'a> {
    pub(crate) run: &'a Arc<CrawlRun>,
    pub(crate) context: &'a CallContext,
    pub(crate) tiers: &'a FetchTiers,
    pub(crate) staging: &'a Staging,
    pub(crate) egress: &'a Arc<goodfetch_engine::egress::Policy>,
    pub(crate) invariants: &'a Invariants,
    pub(crate) resolved: &'a Resolved,
    pub(crate) label_settings: &'a LabelSettings,
    pub(crate) datasets: &'a Datasets,
    pub(crate) hook_decl: &'a CrawlHookDeclaration,
    pub(crate) crawl_request: CrawlRequest,
    pub(crate) session_id: SessionId,
    pub(crate) effective_tier: FetchTier,
    pub(crate) choice: TierChoice,
    pub(crate) secret_headers: &'a BTreeMap<String, SecretHeader>,
    pub(crate) previous_error: Option<goodfetch_protocol::foxhound::outcomes::AttemptError>,
    pub(crate) pushed_record: Option<PushedRecord>,
    pub(crate) attempt_num: u32,
    pub(crate) lease_epoch: u64,
    pub(crate) page_context: Option<SingleHookPageContext>,
}

/// Optional page-opening inputs for `after_response` and browser/document page
/// Hook stages.
pub(crate) struct SingleHookPageContext {
    pub(crate) http_tier: HttpTier,
    pub(crate) hand_over: Arc<HandOver>,
    pub(crate) scope: Arc<()>,
    pub(crate) document: Option<SavedDocument>,
}

struct OpenedHookPage {
    _attempt_pages_hold: goodfetch_fetch_tier::AttemptPages,
    attempt_scope: Arc<()>,
    page_guard: SinglePageGuard,
    response_for_hook: Option<PageResponse>,
    page_for_hook: HookPageRef,
}

async fn open_single_hook_page<D: SingleAskDrain>(
    args: &SingleHookArgs<'_>,
    page_ctx: SingleHookPageContext,
    use_browser: bool,
    asks: &mut D,
) -> Result<Option<OpenedHookPage>, CallError> {
    let SingleHookPageContext {
        http_tier,
        hand_over,
        scope,
        document: Some(doc),
    } = page_ctx
    else {
        return Ok(None);
    };
    let request_id = args.crawl_request.id.clone();
    let attempt_pages_hold = args.tiers.attempt_pages(Arc::clone(&hand_over));
    let (page_id, response, is_browser) = if use_browser {
        let (page_id, response) = open_single_browser_page(
            args.run,
            args.tiers,
            &hand_over,
            &args.session_id,
            &args.crawl_request,
            args.context,
            asks,
        )
        .await?;
        (page_id, response, true)
    } else {
        let page_id = args
            .run
            .serve_saved(
                args.tiers,
                &http_tier,
                &args.choice,
                &hand_over,
                doc.parsed_url,
                doc.status,
                doc.headers,
                doc.body,
                doc.origin,
            )
            .await
            .map_err(|stop| {
                CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("crawl.run_hook failed to serve saved document: {stop:?}"),
                )
            })?;
        let response = args.tiers.facts(&page_id).and_then(|facts| facts.response);
        (page_id, response, false)
    };

    args.staging.set_active_page(
        &request_id,
        args.lease_epoch,
        page_id.clone(),
        args.effective_tier.clone(),
        args.crawl_request.label.clone(),
        keeps_responses(&hand_over),
    );
    let response_for_hook = (args.hook_decl.stage == CrawlHookStage::AfterResponse)
        .then_some(response)
        .flatten();
    let page_for_hook = HookPageRef {
        page_id: page_id.clone(),
        session_id: args.session_id.clone(),
    };
    let page_guard = SinglePageGuard {
        tiers: args.tiers.clone(),
        staging: args.staging.clone(),
        request_id,
        lease_epoch: args.lease_epoch,
        run: Arc::clone(args.run),
        session_id: args.session_id.clone(),
        page_id,
        is_browser,
        context: args.context.clone(),
        disarmed: false,
    };
    Ok(Some(OpenedHookPage {
        _attempt_pages_hold: attempt_pages_hold,
        attempt_scope: scope,
        page_guard,
        response_for_hook,
        page_for_hook,
    }))
}

async fn finish_single_hook_dispatch(
    args: &SingleHookArgs<'_>,
    pushed_record: Option<&PushedRecord>,
    dispatched: SingleHookDispatch,
) -> Result<HookEnd, CallError> {
    match dispatched {
        SingleHookDispatch::Answered(answer) => {
            classify_single_hook_answer(
                SingleHookClassifyCtx {
                    run: args.run,
                    egress: args.egress,
                    invariants: args.invariants,
                    datasets: args.datasets,
                    hook_decl: args.hook_decl,
                    crawl_request: &args.crawl_request,
                    initial_secret_headers: args.secret_headers,
                    pushed_record,
                },
                answer,
            )
            .await
        }
        SingleHookDispatch::TimedOut(error) => Ok(HookEnd::Failed { error }),
        SingleHookDispatch::SendFailed(error) => Err(error),
    }
}

/// Executes one single-attempt `crawl.run_hook` invocation across all six Hook
/// stages, reusing `delivery::attempt::hook_call` dispatch, deadline
/// enforcement, URL rewrite/header/Record validation, and browser page opening
/// with canonical `HandOver` (`secret_headers` and `keeps_responses`).
pub(crate) async fn execute_single_hook<D: SingleAskDrain>(
    mut args: SingleHookArgs<'_>,
    asks: &mut D,
) -> Result<HookEnd, CallError> {
    let hook_deadline = single_hook_deadline(
        args.crawl_request.label.as_str(),
        args.label_settings,
        args.resolved,
    );
    let is_page_stage = matches!(
        args.hook_decl.stage,
        CrawlHookStage::BeforeNavigation
            | CrawlHookStage::AfterNavigation
            | CrawlHookStage::PageReady
    );
    let use_browser = is_page_stage && args.effective_tier == FetchTier::Browser;

    if use_browser && args.hook_decl.stage == CrawlHookStage::BeforeNavigation {
        return execute_before_navigation_browser_hook(args, hook_deadline, asks).await;
    }

    let opened_page = match args.page_context.take() {
        Some(page_ctx) => open_single_hook_page(&args, page_ctx, use_browser, asks).await?,
        None => None,
    };

    let handle_params = CrawlHookHandleParams {
        run_id: args.run.identity().id().clone(),
        hook: args.hook_decl.name.clone(),
        stage: args.hook_decl.stage.clone(),
        crawl_request: args.crawl_request.clone(),
        attempt: args.attempt_num,
        lease_epoch: args.lease_epoch,
        record: args.pushed_record.clone(),
        secret_headers: args.secret_headers.clone(),
        tier: Some(args.effective_tier.clone()),
        previous_error: (args.hook_decl.stage == CrawlHookStage::BeforeRequest)
            .then(|| args.previous_error.take())
            .flatten(),
        response: opened_page
            .as_ref()
            .and_then(|opened| opened.response_for_hook.clone()),
        page: opened_page
            .as_ref()
            .map(|opened| opened.page_for_hook.clone()),
    };

    let dispatched = dispatch_single_hook(
        args.run,
        args.context,
        &handle_params,
        hook_deadline.as_ref(),
        asks,
    )
    .await;
    let result = finish_single_hook_dispatch(&args, args.pushed_record.as_ref(), dispatched).await;

    if let Some(opened) = opened_page {
        drop(opened.attempt_scope);
        opened.page_guard.close().await;
    }
    result
}

fn build_before_navigation_params(
    args: &SingleHookArgs<'_>,
    run_id: RunId,
    page_id: PageId,
) -> CrawlHookHandleParams {
    CrawlHookHandleParams {
        run_id,
        hook: args.hook_decl.name.clone(),
        stage: args.hook_decl.stage.clone(),
        crawl_request: args.crawl_request.clone(),
        attempt: args.attempt_num,
        lease_epoch: args.lease_epoch,
        record: None,
        secret_headers: args.secret_headers.clone(),
        tier: Some(FetchTier::Browser),
        previous_error: None,
        response: None,
        page: Some(HookPageRef {
            page_id,
            session_id: args.session_id.clone(),
        }),
    }
}

async fn execute_before_navigation_browser_hook<D: SingleAskDrain>(
    mut args: SingleHookArgs<'_>,
    hook_deadline: Option<goodfetch_engine::deadline::Deadline>,
    asks: &mut D,
) -> Result<HookEnd, CallError> {
    let Some(SingleHookPageContext {
        hand_over, scope, ..
    }) = args.page_context.take()
    else {
        return Err(CallError::protocol(
            ProtocolFailure::InternalError,
            "crawl.run_hook missing page context for browser before_navigation stage",
        ));
    };
    let run_id = args.run.identity().id().clone();
    let _attempt_pages_hold = args.tiers.attempt_pages(Arc::clone(&hand_over));
    let session_guard = SingleBrowserSessionGuard::new(
        args.tiers.clone(),
        Arc::clone(args.run),
        args.session_id.clone(),
        args.context.clone(),
    );
    let pooled = pooled_single_session(&args.session_id);
    let outcome_slot: Arc<crate::sync::Mutex<Option<SingleHookDispatch>>> =
        Arc::new(crate::sync::Mutex::new(None));
    let keeps = keeps_responses(&hand_over);
    let args_ref = &args;
    let before_nav_cb = |page_id: PageId| {
        let outcome_slot = Arc::clone(&outcome_slot);
        let staging = args_ref.staging.clone();
        let deadline = hook_deadline.clone();
        let handle_params =
            build_before_navigation_params(args_ref, run_id.clone(), page_id.clone());
        let request_id = args_ref.crawl_request.id.clone();
        let label = args_ref.crawl_request.label.clone();
        let lease_epoch = args_ref.lease_epoch;
        let run = args_ref.run;
        let context = args_ref.context;
        Box::pin(async move {
            staging.set_active_page(
                &request_id,
                lease_epoch,
                page_id,
                FetchTier::Browser,
                label,
                keeps,
            );
            let outcome = dispatch_single_hook(
                run,
                context,
                &handle_params,
                deadline.as_ref(),
                &mut DirectAskDrain,
            )
            .await;
            staging.clear_active_page(&request_id, lease_epoch);
            *outcome_slot.lock() = Some(outcome);
            Err(CallError::protocol(
                ProtocolFailure::InternalError,
                "crawl.run_hook stopped browser before navigation after before_navigation Hook",
            ))
        }) as goodfetch_fetch_tier::Opening<'_, Result<(), CallError>>
    };
    let before_nav_arg: Option<goodfetch_fetch_tier::BeforeNavigate<'_>> =
        Some(&before_nav_cb as goodfetch_fetch_tier::BeforeNavigate<'_>);

    let open_result = asks
        .drive(args.tiers.browser_with_before_navigation(
            &hand_over,
            &pooled,
            &args.crawl_request,
            false,
            before_nav_arg,
            args.context,
        ))
        .await;
    drop(scope);
    session_guard.close().await;

    let taken = outcome_slot.lock().take();
    match taken {
        Some(dispatched) => finish_single_hook_dispatch(&args, None, dispatched).await,
        None => Err(open_result.err().unwrap_or_else(|| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                "crawl.run_hook before_navigation callback did not run",
            )
        })),
    }
}

async fn check_page_before_handler(
    run: &Arc<CrawlRun>,
    tiers: &FetchTiers,
    hand_over: &HandOver,
    page_id: &PageId,
    response: Option<&PageResponse>,
    facts: Option<&PageFacts>,
    is_browser: bool,
) -> Option<AttemptEnd> {
    if is_browser {
        if let Some((block, _error)) = tiers.block(page_id).await {
            return Some(AttemptEnd::Blocked {
                cause: BlockCause::from(block.cause),
            });
        }
    } else if let Some(facts) = facts {
        match found(tiers, page_id, facts).await {
            Found::Unreadable(call) => {
                return Some(AttemptEnd::Escalated {
                    call: short_call_name(call),
                });
            }
            Found::Blocked(cause, _error) => {
                return Some(AttemptEnd::Blocked { cause });
            }
            Found::Readable => {}
        }
    }

    let handle_statuses = &hand_over.handle_statuses;
    if let Some(response) = response {
        if is_browser && !handle_statuses.contains(&response.status) && response.status == 429 {
            return Some(AttemptEnd::Blocked {
                cause: BlockCause::RateLimit,
            });
        }
        let wall = run.identity().clock().wall();
        if let Some(failure) = status_failure(response, false, handle_statuses, wall) {
            return Some(AttemptEnd::Failed {
                error: failure.into(),
            });
        }
    }

    if !is_browser {
        let page_check = hand_over
            .page_check
            .clone()
            .or_else(|| run_page_check(run.identity()));
        match judged_with(tiers, page_id, page_check.as_ref()).await {
            Some(Judged::Passed) | None => {}
            Some(Judged::Escalated) => {
                return Some(AttemptEnd::Escalated {
                    call: short_call_name(PAGE_CHECK_CALL),
                });
            }
            Some(Judged::Failed(error)) => {
                return Some(judged_failure_to_attempt_end(&error));
            }
        }
    }

    None
}

fn judged_failure_to_attempt_end(error: &CallError) -> AttemptEnd {
    match failed(error) {
        Answer::Failed(failure) => classify_attempt_error((*failure).into()),
        Answer::Refused(reason) => AttemptEnd::Skipped {
            reason,
            message: None,
        },
        Answer::HookSkipped(message) => AttemptEnd::Skipped {
            reason: SkipReason::Hook,
            message: Some(message),
        },
        Answer::RobotsTxtUnreachable(message) | Answer::HopsRobotsTxtUnreachable(message) => {
            AttemptEnd::Skipped {
                reason: SkipReason::RobotsTxt,
                message: Some(message),
            }
        }
        Answer::Handled(_)
        | Answer::SourceRead(_)
        | Answer::Unchanged
        | Answer::Gone
        | Answer::LeaseEnded
        | Answer::ClientGone
        | Answer::Released => classify_attempt_error(call_error_to_attempt_end_error(error)),
    }
}

fn classify_attempt_error(error: AttemptEndError) -> AttemptEnd {
    if let Some(block) = reported_block(&error.code, &error.details) {
        return AttemptEnd::Blocked {
            cause: block.cause.unwrap_or(BlockCause::Challenge),
        };
    }
    if error.code == SITE_PREFERENCES_REFUSED.name {
        let reason = match error.details.get("by").and_then(Value::as_str) {
            Some("robots_txt") => SkipReason::RobotsTxt,
            _ => SkipReason::UseSignals,
        };
        return AttemptEnd::Skipped {
            reason,
            message: Some(error.message),
        };
    }
    AttemptEnd::Failed { error }
}

fn classify_handler_answer(
    answer: Result<CrawlRequestHandled, ClientRequestError>,
    escalated: Option<&'static str>,
) -> AttemptEnd {
    match answer {
        Ok(CrawlRequestHandled { skipped: None, .. }) => {
            if let Some(call) = escalated {
                AttemptEnd::Escalated {
                    call: short_call_name(call),
                }
            } else {
                AttemptEnd::Returned
            }
        }
        Ok(CrawlRequestHandled {
            skipped: Some(skip),
            ..
        }) => AttemptEnd::Skipped {
            reason: SkipReason::Handler,
            message: Some(skip.message),
        },
        Err(ClientRequestError::Failed {
            code,
            retryable,
            message,
            details,
        }) => {
            if let Some(call) = escalated {
                return AttemptEnd::Escalated {
                    call: short_call_name(call),
                };
            }
            if code == RETRY_REQUESTED.name {
                let handler_message = details
                    .get("message")
                    .and_then(Value::as_str)
                    .map_or(message, str::to_owned);
                return AttemptEnd::RetryRequested {
                    message: Some(handler_message),
                };
            }
            classify_attempt_error(AttemptEndError {
                code,
                message,
                retryable,
                details,
            })
        }
        Err(error) => {
            let message = match error {
                ClientRequestError::Malformed(message) => message,
                other => other.to_string(),
            };
            AttemptEnd::Failed {
                error: AttemptEndError {
                    code: HANDLER_FAILED.name.to_owned(),
                    message,
                    retryable: false,
                    details: Map::new(),
                },
            }
        }
    }
}

/// Renders an internal operation name like `"page.screenshot"` as `"screenshot"`
/// (ADR 0079 / ADR 0105).
fn short_call_name(operation: &str) -> String {
    operation
        .split_once('.')
        .map_or_else(|| operation.to_owned(), |(_, member)| member.to_owned())
}

fn call_error_to_attempt_end_error(error: &CallError) -> AttemptEndError {
    AttemptEndError {
        code: error.code().to_owned(),
        message: error.message().to_owned(),
        retryable: error.retryable(),
        details: error.details().cloned().unwrap_or_default(),
    }
}

fn single_stop_end(stop: Stop) -> AttemptEnd {
    match stop {
        Stop::Failed(failure) => AttemptEnd::Failed {
            error: call_error_to_attempt_end_error(&failure.into_error()),
        },
        Stop::Skipped(skip) => AttemptEnd::Skipped {
            reason: skip.reason,
            message: None,
        },
        Stop::RobotsTxtUnreachable { message, .. } => AttemptEnd::Skipped {
            reason: SkipReason::RobotsTxt,
            message: Some(message),
        },
        Stop::NotModified { .. } => AttemptEnd::Returned,
    }
}

impl From<AttemptFailure> for AttemptEndError {
    fn from(failure: AttemptFailure) -> Self {
        Self {
            code: failure.code,
            message: failure.message,
            retryable: failure.retryable,
            details: failure.details,
        }
    }
}

/// Maps a browser-open error on a single-attempt call into [`AttemptEnd`],
/// letting setup and cancellation errors propagate as [`CallError`] (ADR 0105).
fn single_browser_error_end(
    recorded: Option<Stop>,
    error: CallError,
) -> Result<AttemptEnd, CallError> {
    if let Some(stop) = recorded {
        return Ok(single_stop_end(stop));
    }

    let code = error.code();
    if code == EGRESS_REFUSED.name {
        return Ok(AttemptEnd::Skipped {
            reason: SkipReason::DomainPolicy,
            message: Some(error.message().to_owned()),
        });
    }
    if error.details().is_none()
        || code == RESPONSE_NOT_RECORDED.name
        || code == ARTIFACT_UNAVAILABLE_OFFLINE.name
        || code == RECORDING_INVALID.name
        || code == CALL_CANCELLED.name
        || code == CLOSED.name
    {
        return Err(error);
    }
    Ok(classify_attempt_error(call_error_to_attempt_end_error(
        &error,
    )))
}

#[cfg(test)]
mod tests;
