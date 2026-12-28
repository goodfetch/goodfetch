//! Request/page Hook stages, `before_request` effective request assembly,
//! `page_ready`, and feed-row staging helpers on [`AttemptCtx`].

use std::borrow::Cow;
use std::sync::Arc;

use goodfetch_fetch_tier::{FetchTiers, HandOver, PageFacts};
use goodfetch_protocol::foxhound::crawl::CrawlRequestHandleParams;
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::hook::CrawlHookStage;
use goodfetch_protocol::foxhound::progress::InFlightPhase;
use goodfetch_protocol::foxhound::session_pool::ServingSession;
use goodfetch_protocol::page::{PageId, PageResponse};

use super::super::hook_call::{self, BeforeRequestChanges};
use super::super::permit;
use super::super::{Answer, failed, handled};
use super::{AttemptCtx, TierOutcome};
use crate::lease::WorkItemLease;
use crate::run_state::Asking;

impl AttemptCtx<'_> {
    /// The attempt through the Hooks in code of each of `stages` in turn
    /// ([`hook_call::ended_in_stage`]): returns the run-local
    /// [`BeforeRequestChanges`] once every call returned, else how the first
    /// that did not ended the attempt along with any rewritten URL already
    /// produced by `before_request`. Stages before a request then take its
    /// Permit, in a crawl that takes it after them ([`permit::permitted`]).
    pub(in super::super) async fn ended_in(
        &self,
        stages: &[CrawlHookStage],
        stage_ctx: hook_call::StageContext<'_>,
        permit: &mut Option<Asking>,
        initial_before: Option<&BeforeRequestChanges>,
    ) -> Result<Option<BeforeRequestChanges>, (Answer, Option<goodfetch_frontier::ParsedUrl>)> {
        let mut before_request = initial_before.cloned();
        let release_admission = stages.contains(&CrawlHookStage::BeforeRequest)
            && (permit.is_some() || self.hooks.before_request());
        let released = release_admission && self.hand_over.fetch_admission.give_back();
        for stage in stages {
            if *stage == CrawlHookStage::BeforeRequest {
                let previous_error = if self.leased.attempt > 1 && self.hooks.before_request() {
                    let id = self.leased.crawl_request.id.clone();
                    self.run
                        .state()
                        .read(move |connection| {
                            crate::work_items::last_attempt_error(connection, &id)
                        })
                        .await
                        .ok()
                        .flatten()
                } else {
                    None
                };
                let ctx = hook_call::StageContext {
                    previous_error: previous_error.as_ref(),
                    ..stage_ctx
                };
                match Box::pin(hook_call::before_request(self.hook_target(), ctx)).await {
                    Ok(Some(changes)) => before_request = Some(changes),
                    Ok(None) => {}
                    Err(ended) => {
                        return Err((ended, before_request.and_then(|c| c.url)));
                    }
                }
            } else {
                let page_stage_ran = stage_ctx.settings_hooks_already_ran
                    && matches!(
                        stage,
                        CrawlHookStage::BeforeNavigation
                            | CrawlHookStage::AfterNavigation
                            | CrawlHookStage::PageReady
                    );
                let ctx = hook_call::StageContext {
                    settings_hooks_already_ran: page_stage_ran,
                    ..stage_ctx
                };
                if let Some(ended) = Box::pin(hook_call::ended_in_stage(
                    self.hook_target(),
                    before_request.clone(),
                    stage,
                    ctx,
                ))
                .await
                {
                    return Err((ended, before_request.and_then(|c| c.url)));
                }
            }
        }
        if stages.contains(&CrawlHookStage::BeforeRequest) {
            let rewritten_url = before_request.as_ref().and_then(|c| c.url.as_ref());
            if let Some(ended) =
                permit::permitted(self.permit_target(), permit, rewritten_url).await
            {
                return Err((ended, before_request.and_then(|c| c.url)));
            }
            if released
                && let Some(ended) = permit::reacquire_fetch_admission(self.permit_target()).await
            {
                return Err((ended, before_request.and_then(|c| c.url)));
            }
        }
        Ok(before_request)
    }

    /// Runs `after_response` and optional `after_navigation` Hooks after the
    /// fetch completed, applying any `{ body }` replacement returned by
    /// `after_response` to `tiers`' page and returning updated [`PageFacts`]
    /// when a served page's body changed (ADR 0104).
    pub(in super::super) async fn ended_in_after(
        &self,
        tiers: &FetchTiers,
        stages: &[CrawlHookStage],
        stage_ctx: hook_call::StageContext<'_>,
        before_request: Option<&BeforeRequestChanges>,
    ) -> Result<Option<PageFacts>, Answer> {
        let mut updated_facts: Option<PageFacts> = None;
        for stage in stages {
            if *stage == CrawlHookStage::AfterResponse {
                let ctx = hook_call::StageContext {
                    settings_hooks_already_ran: false,
                    ..stage_ctx
                };
                if let Some(facts) = Box::pin(hook_call::after_response(
                    self.hook_target(),
                    before_request.cloned(),
                    ctx,
                    tiers,
                ))
                .await?
                {
                    updated_facts = Some(facts);
                }
            } else {
                let page_stage_ran = stage_ctx.settings_hooks_already_ran
                    && matches!(
                        stage,
                        CrawlHookStage::BeforeNavigation
                            | CrawlHookStage::AfterNavigation
                            | CrawlHookStage::PageReady
                    );
                let ctx = hook_call::StageContext {
                    response: updated_facts
                        .as_ref()
                        .and_then(|facts| facts.response.as_ref())
                        .or(stage_ctx.response),
                    settings_hooks_already_ran: page_stage_ran,
                    ..stage_ctx
                };
                if let Some(ended) = Box::pin(hook_call::ended_in_stage(
                    self.hook_target(),
                    before_request.cloned(),
                    stage,
                    ctx,
                ))
                .await
                {
                    return Err(ended);
                }
            }
        }
        Ok(updated_facts)
    }

    /// The crawl request and hand-over with any `before_request` Hook plain
    /// headers and Secret-placeholder `secret_headers` applied (never
    /// resolved values); borrows the leased request without cloning when no
    /// `before_request` Hook ran.
    pub(in super::super) fn effective_request<'a>(
        &'a self,
        hand_over: &Arc<HandOver>,
        before_request: Option<&BeforeRequestChanges>,
    ) -> (
        Cow<'a, goodfetch_protocol::foxhound::crawl::CrawlRequest>,
        Option<goodfetch_frontier::ParsedUrl>,
        Arc<HandOver>,
    ) {
        let Some(changes) = before_request else {
            let hand_over = if self.leased.secret_headers.is_empty() {
                Arc::clone(hand_over)
            } else {
                let updated =
                    Arc::new(hand_over.with_secret_headers(self.leased.secret_headers.clone()));
                self.attempt_pages.update_hand_over(Arc::clone(&updated));
                updated
            };
            return (
                Cow::Borrowed(&self.leased.crawl_request),
                self.leased.url.clone(),
                hand_over,
            );
        };
        let mut request = self.leased.crawl_request.clone();
        let parsed_url = if let Some(url) = &changes.url {
            url.as_str().clone_into(&mut request.url);
            Some(url.clone())
        } else {
            self.leased.url.clone()
        };
        request.headers = changes.headers.clone();
        let hand_over = if changes.secret_headers.is_empty() {
            Arc::clone(hand_over)
        } else {
            let updated = Arc::new(hand_over.with_secret_headers(changes.secret_headers.clone()));
            self.attempt_pages.update_hand_over(Arc::clone(&updated));
            updated
        };
        (Cow::Owned(request), parsed_url, hand_over)
    }

    /// The attempt's handler request `params`, once its page-ready Hooks
    /// returned ([`handled`]); records `sent_at` and `handler_ran` on
    /// `outcome`.
    pub(in super::super) async fn page_ready(
        &self,
        params: &CrawlRequestHandleParams,
        before_request: Option<&BeforeRequestChanges>,
        outcome: &mut TierOutcome,
    ) -> Answer {
        struct ActiveGuard<'a>(&'a WorkItemLease);
        impl Drop for ActiveGuard<'_> {
            fn drop(&mut self) {
                self.0.clear_active_page();
            }
        }
        let browser_navigated = matches!(params.tier, FetchTier::Browser | FetchTier::LightBrowser);
        let mut no_permit = None;
        if let Err((ended, _)) = self
            .ended_in(
                &[CrawlHookStage::PageReady],
                hook_call::StageContext {
                    tier: Some(&params.tier),
                    page: Some(hook_call::CallingPage::new(
                        &params.page_id,
                        &params.session.id,
                    )),
                    settings_hooks_already_ran: browser_navigated,
                    ..hook_call::StageContext::default()
                },
                &mut no_permit,
                before_request,
            )
            .await
        {
            return ended;
        }
        let keeps_responses = self
            .hand_over
            .kept_config
            .as_ref()
            .is_some_and(|config| !config.is_empty());
        self.lease.set_active_page(
            params.page_id.clone(),
            params.tier.clone(),
            params.crawl_request.label.clone(),
            keeps_responses,
        );
        let _active = ActiveGuard(self.lease);
        outcome.sticky.handler_ran = true;
        let (answer, sent_at) =
            handled(self.run, self.context, self.code_free, params, self.lease).await;
        outcome.sent_at = Some(sent_at);
        if self.feed_staging.is_some() {
            Box::pin(self.maybe_stage_feed_rows(params, answer)).await
        } else {
            answer
        }
    }

    /// Stages feed rows into the configured `crawl.feed_dataset` right after
    /// `handled` succeeds on a feed response, bounded by the attempt's lease.
    async fn maybe_stage_feed_rows(
        &self,
        params: &CrawlRequestHandleParams,
        answer: Answer,
    ) -> Answer {
        let Some(feed_staging) = self.feed_staging else {
            return answer;
        };
        let Answer::Handled(ref handled_answer) = answer else {
            return answer;
        };
        if handled_answer.skipped.is_some() {
            return answer;
        }
        let Some(response) = params.response.as_ref() else {
            return answer;
        };
        let Some(content_type) = response
            .headers
            .get("content-type")
            .or_else(|| {
                response
                    .headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                    .map(|(_, v)| v)
            })
            .map(String::as_str)
        else {
            return answer;
        };
        if !crate::feed_staging::is_feed_content_type(content_type) {
            return answer;
        }
        let parent_url = if response.url.is_empty() {
            params.crawl_request.url.as_str()
        } else {
            response.url.as_str()
        };
        let request = crate::feed_staging::FeedStageRequest {
            run_id: &params.run_id,
            crawl_request_id: &params.crawl_request.id,
            lease_epoch: params.lease_epoch,
            label: &params.crawl_request.label,
            page_id: &params.page_id,
            parent_url,
            content_type,
            encoding: response.encoding.as_deref(),
            target: &feed_staging.target,
        };
        let owner = self.run.identity().owner();
        let work = self.run.identity().metrics().counted_work();
        tokio::select! {
            biased;
            _ = self.lease.ended() => Answer::LeaseEnded,
            staged = crate::feed_staging::stage_feed_rows(
                owner,
                work,
                &feed_staging.source,
                &request,
                |dataset, records| async {
                    crate::push::stage(
                        &params.run_id,
                        &params.crawl_request.id,
                        params.lease_epoch,
                        dataset,
                        records,
                        &feed_staging.crawls,
                    )
                    .await
                },
            ) => match staged {
                Ok(_) => answer,
                Err(error) => failed(&error),
            },
        }
    }

    /// The handler request of the attempt on `tier`, given the page
    /// `page_id`, whose request's own document answered `response`,
    /// bounded by its lease, once the attempt went through its page-ready
    /// Hooks. It serves a race's winner (`race`), whose Label no
    /// navigation or after-response Hook reaches ([`Hooks::lets_race`]).
    pub(in super::super) async fn handle(
        &self,
        session: &ServingSession,
        page_id: &PageId,
        tier: FetchTier,
        response: Option<PageResponse>,
        before_request: Option<&BeforeRequestChanges>,
        outcome: &mut TierOutcome,
    ) -> Answer {
        self.in_flight.lock().await.went_on(
            self.run,
            &self.leased.crawl_request.id,
            InFlightPhase::Handling,
        );
        let params = self.params(session, tier, page_id.clone(), response);
        self.page_ready(&params, before_request, outcome).await
    }
}
