//! Cohesive single-attempt execution entry point for `crawl.run_handler` and
//! `crawl.run_hook` (ADRs 0104, 0105, 0110; Spec #5186, ticket #5194).
//!
//! Reuses `delivery::attempt`'s [`super::tier_driver`] primitives (`found`,
//! `judged_with`, `status_failure`, `decoy::noindexed`) and [`super::hook_call`]
//! dispatch, deadline enforcement, and answer validation so single-attempt test
//! invocations stay in lockstep with live Crawl delivery.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use bytes::Bytes;
use goodfetch_dataset::Datasets;
use goodfetch_engine::client::ClientRequestError;
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_fetch_tier::{
    BrowserStop, FetchTiers, HandOver, HeldPlace, HttpTier, Judged, LabelSettings, PAGE_CHECK_CALL,
    PageFacts, PooledSession, Stop, TierChoice,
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
    DirectAskDrain, SingleHookDispatch, classify_single_hook_answer, dispatch_single_hook,
    single_hook_deadline,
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
    run_id: RunId,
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
                .retire_browser(&self.run_id, &self.session_id, &self.context)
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
            let run_id = self.run_id.clone();
            let session_id = self.session_id.clone();
            let context = self.context.clone();
            self.context.engine().task_starter().spawn(async move {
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
    run_id: RunId,
    session_id: SessionId,
    context: CallContext,
    disarmed: bool,
}

impl SingleBrowserSessionGuard {
    fn new(tiers: FetchTiers, run_id: RunId, session_id: SessionId, context: CallContext) -> Self {
        Self {
            tiers,
            run_id,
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
            .retire_browser(&self.run_id, &self.session_id, &self.context)
            .await;
    }
}

impl Drop for SingleBrowserSessionGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        let tiers = self.tiers.clone();
        let run_id = self.run_id.clone();
        let session_id = self.session_id.clone();
        let context = self.context.clone();
        self.context.engine().task_starter().spawn(async move {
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
    pub(crate) handle_statuses: &'a BTreeSet<u16>,
    pub(crate) crawl_request: CrawlRequest,
    pub(crate) session: ServingSession,
    pub(crate) effective_tier: FetchTier,
    pub(crate) choice: TierChoice,
    pub(crate) document: SavedDocument,
    pub(crate) attempt_num: u32,
    pub(crate) lease_epoch: u64,
}

/// Executes one single-attempt `crawl.run_handler` invocation on `browser` or
/// saved-document tier, applying canonical pre-handler block, status, and
/// `session.page_check` rules from `delivery::attempt`.
pub(crate) async fn execute_single_handler<D: SingleAskDrain>(
    args: SingleHandlerArgs<'_>,
    asks: &mut D,
) -> Result<AttemptEnd, CallError> {
    let SingleHandlerArgs {
        run,
        context,
        tiers,
        staging,
        http_tier,
        hand_over,
        scope,
        handle_statuses,
        crawl_request,
        session,
        effective_tier,
        choice,
        document,
        attempt_num,
        lease_epoch,
    } = args;
    let run_id = run.identity().id().clone();
    let request_id = crawl_request.id.clone();
    let label = crawl_request.label.clone();
    let _attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));

    let (page_id, response, facts, is_browser) = if effective_tier == FetchTier::Browser {
        let pooled = pooled_single_session(&session.id);
        let (page_id, navigated) = match tiers
            .browser(&hand_over, &pooled, &crawl_request, context)
            .await
        {
            Ok(opened) => opened,
            Err(error) => {
                let _ = tiers.retire_browser(&run_id, &session.id, context).await;
                return single_browser_error_end(&hand_over.browser_stop, error);
            }
        };
        (page_id, navigated.response, None, true)
    } else {
        let page_id = match run
            .serve_saved(
                tiers,
                http_tier,
                &choice,
                &hand_over,
                document.parsed_url,
                document.status,
                document.headers,
                document.body,
                document.origin,
            )
            .await
        {
            Ok(page_id) => page_id,
            Err(stop) => return Ok(single_stop_end(stop)),
        };
        let facts = tiers.facts(&page_id);
        let response = facts.as_ref().and_then(|f| f.response.clone());
        (page_id, response, facts, false)
    };

    staging.set_active_page(
        &request_id,
        lease_epoch,
        page_id.clone(),
        effective_tier.clone(),
        label,
        keeps_responses(&hand_over),
    );
    let page_guard = SinglePageGuard {
        tiers: tiers.clone(),
        staging: staging.clone(),
        request_id,
        lease_epoch,
        run_id: run_id.clone(),
        session_id: session.id.clone(),
        page_id: page_id.clone(),
        is_browser,
        context: context.clone(),
        disarmed: false,
    };

    let early_end = check_page_before_handler(
        run,
        tiers,
        &hand_over,
        &page_id,
        response.as_ref(),
        facts.as_ref(),
        handle_statuses,
        is_browser,
    )
    .await;

    let ended_result: Result<AttemptEnd, CallError> = if let Some(early) = early_end {
        Ok(early)
    } else {
        let handle_params = CrawlRequestHandleParams {
            run_id,
            crawl_request,
            attempt: attempt_num,
            lease_epoch,
            session,
            tier: effective_tier,
            page_id: page_id.clone(),
            response,
        };
        match context
            .client()
            .send_noted::<CrawlRequestHandled>(&CRAWL_REQUEST_HANDLE, &handle_params, |_| {})
            .await
        {
            Ok(mut sent) => {
                let answer = asks.drive(sent.answer()).await;
                let post_facts = if is_browser {
                    None
                } else {
                    tiers.facts(&page_id)
                };
                let escalated = post_facts.and_then(|f| f.escalated);
                Ok(classify_handler_answer(answer, escalated))
            }
            Err(error) => Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!("crawl.run_handler failed to send crawl_request.handle: {error}"),
            )),
        }
    };

    drop(scope);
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

/// Executes one single-attempt `crawl.run_hook` invocation across all six Hook
/// stages, reusing `delivery::attempt::hook_call` dispatch, deadline
/// enforcement, URL rewrite/header/Record validation, and browser page opening
/// with canonical `HandOver` (`secret_headers` and `keeps_responses`).
pub(crate) async fn execute_single_hook<D: SingleAskDrain>(
    args: SingleHookArgs<'_>,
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

    let run_id = args.run.identity().id().clone();
    let request_id = args.crawl_request.id.clone();
    let mut page_guard: Option<SinglePageGuard> = None;
    let mut response_for_hook: Option<PageResponse> = None;
    let mut page_for_hook: Option<HookPageRef> = None;
    let _attempt_pages_hold;
    let mut attempt_scope = None;

    if let Some(SingleHookPageContext {
        http_tier,
        hand_over,
        scope,
        document: Some(doc),
    }) = args.page_context
    {
        _attempt_pages_hold = Some(args.tiers.attempt_pages(Arc::clone(&hand_over)));
        attempt_scope = Some(scope);

        let (page_id, response, is_browser) = if use_browser {
            let pooled = pooled_single_session(&args.session_id);
            let mut session_guard = SingleBrowserSessionGuard::new(
                args.tiers.clone(),
                run_id.clone(),
                args.session_id.clone(),
                args.context.clone(),
            );
            let (page_id, navigated) = match asks
                .drive(
                    args.tiers
                        .browser(&hand_over, &pooled, &args.crawl_request, args.context),
                )
                .await
            {
                Ok(opened_page) => {
                    session_guard.disarm();
                    opened_page
                }
                Err(error) => {
                    session_guard.close().await;
                    return Err(error);
                }
            };
            (page_id, navigated.response, true)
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
        if args.hook_decl.stage == CrawlHookStage::AfterResponse {
            response_for_hook = response;
        }
        page_for_hook = Some(HookPageRef {
            page_id: page_id.clone(),
            session_id: args.session_id.clone(),
        });
        page_guard = Some(SinglePageGuard {
            tiers: args.tiers.clone(),
            staging: args.staging.clone(),
            request_id,
            lease_epoch: args.lease_epoch,
            run_id: run_id.clone(),
            session_id: args.session_id.clone(),
            page_id,
            is_browser,
            context: args.context.clone(),
            disarmed: false,
        });
    }

    let handle_params = CrawlHookHandleParams {
        run_id,
        hook: args.hook_decl.name.clone(),
        stage: args.hook_decl.stage.clone(),
        crawl_request: args.crawl_request.clone(),
        attempt: args.attempt_num,
        lease_epoch: args.lease_epoch,
        record: args.pushed_record.clone(),
        secret_headers: args.secret_headers.clone(),
        tier: Some(args.effective_tier),
        previous_error: if args.hook_decl.stage == CrawlHookStage::BeforeRequest {
            args.previous_error
        } else {
            None
        },
        response: response_for_hook,
        page: page_for_hook,
    };

    let dispatched = dispatch_single_hook(
        args.run,
        args.context,
        &handle_params,
        hook_deadline.as_ref(),
        asks,
    )
    .await;

    let result = match dispatched {
        SingleHookDispatch::Answered(answer) => {
            classify_single_hook_answer(
                args.run,
                args.egress,
                args.invariants,
                args.datasets,
                args.hook_decl,
                &args.crawl_request,
                args.secret_headers,
                args.pushed_record.as_ref(),
                answer,
            )
            .await
        }
        SingleHookDispatch::TimedOut(error) => Ok(HookEnd::Failed { error }),
        SingleHookDispatch::SendFailed(error) => Err(error),
    };

    drop(attempt_scope);
    if let Some(guard) = page_guard {
        guard.close().await;
    }
    result
}

async fn execute_before_navigation_browser_hook<D: SingleAskDrain>(
    args: SingleHookArgs<'_>,
    hook_deadline: Option<goodfetch_engine::deadline::Deadline>,
    asks: &mut D,
) -> Result<HookEnd, CallError> {
    let Some(SingleHookPageContext {
        hand_over, scope, ..
    }) = args.page_context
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
        run_id.clone(),
        args.session_id.clone(),
        args.context.clone(),
    );
    let pooled = pooled_single_session(&args.session_id);
    let outcome_slot: Arc<crate::sync::Mutex<Option<SingleHookDispatch>>> =
        Arc::new(crate::sync::Mutex::new(None));
    let staging = args.staging.clone();
    let keeps = keeps_responses(&hand_over);
    let run = args.run;
    let context = args.context;
    let hook_decl = args.hook_decl;
    let crawl_request = &args.crawl_request;
    let secret_headers = args.secret_headers;
    let session_id = &args.session_id;
    let attempt_num = args.attempt_num;
    let lease_epoch = args.lease_epoch;
    let before_nav_cb = |page_id: PageId| {
        let outcome_slot = Arc::clone(&outcome_slot);
        let staging = staging.clone();
        let deadline = hook_deadline.clone();
        let handle_params = CrawlHookHandleParams {
            run_id: run_id.clone(),
            hook: hook_decl.name.clone(),
            stage: hook_decl.stage.clone(),
            crawl_request: crawl_request.clone(),
            attempt: attempt_num,
            lease_epoch,
            record: None,
            secret_headers: secret_headers.clone(),
            tier: Some(FetchTier::Browser),
            previous_error: None,
            response: None,
            page: Some(HookPageRef {
                page_id: page_id.clone(),
                session_id: session_id.clone(),
            }),
        };
        Box::pin(async move {
            staging.set_active_page(
                &crawl_request.id,
                lease_epoch,
                page_id,
                FetchTier::Browser,
                crawl_request.label.clone(),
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
            staging.clear_active_page(&crawl_request.id, lease_epoch);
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
            crawl_request,
            false,
            before_nav_arg,
            context,
        ))
        .await;
    drop(scope);
    session_guard.close().await;

    let taken = outcome_slot.lock().take();
    match taken {
        Some(SingleHookDispatch::Answered(answer)) => {
            classify_single_hook_answer(
                args.run,
                args.egress,
                args.invariants,
                args.datasets,
                args.hook_decl,
                &args.crawl_request,
                args.secret_headers,
                None,
                answer,
            )
            .await
        }
        Some(SingleHookDispatch::TimedOut(error)) => Ok(HookEnd::Failed { error }),
        Some(SingleHookDispatch::SendFailed(error)) => Err(error),
        None => Err(open_result.err().unwrap_or_else(|| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                "crawl.run_hook before_navigation callback did not run",
            )
        })),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "single pre-handler inspection uniting document found, status rules, and session.page_check"
)]
async fn check_page_before_handler(
    run: &Arc<CrawlRun>,
    tiers: &FetchTiers,
    hand_over: &HandOver,
    page_id: &PageId,
    response: Option<&PageResponse>,
    facts: Option<&PageFacts>,
    handle_statuses: &BTreeSet<u16>,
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
                return Some(answer_to_attempt_end(failed(&error)));
            }
        }
    }

    None
}

fn answer_to_attempt_end(answer: Answer) -> AttemptEnd {
    match answer {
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
        _ => AttemptEnd::Returned,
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
pub(crate) fn single_browser_error_end(
    recorded: &BrowserStop,
    error: CallError,
) -> Result<AttemptEnd, CallError> {
    if let Some(stop) = recorded.take() {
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
