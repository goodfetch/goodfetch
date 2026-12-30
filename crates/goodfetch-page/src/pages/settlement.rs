//! Unified post-navigation settlement for explicit navigations, unjudged
//! navigations, waited navigations (`wait_for_*`), and post-Human-pause
//! checks (ADRs 0006, 0046, 0047, 0048, 0052, 0092, 0140; #5213).
//!
//! Every main-frame document passes through one pipeline parameterized by
//! [`SettlementMode`]:
//! - [`SettlementMode::Full`] runs composed detection with consent enabled,
//!   replaced-document reclassification, Filter-list blocking-off retry,
//!   Challenge ladder and lost-login recovery, consent and wall-ask verdicts,
//!   Response cache commit or discard, navigation Provenance, and Session
//!   state persistence.
//! - [`SettlementMode::PostPauseNoLadders`] runs composed detection with
//!   consent off, replaced-document reclassification, Response cache commit or
//!   discard (returning any Block or Page check failure directly), navigation
//!   Provenance, and Session state persistence, forbidding ladders, blocking-off
//!   reloads, and wall-ask pauses so Human pauses never recurse or overwrite
//!   human-edited Page state.

use std::time::SystemTime;

use goodfetch_engine::events::Events;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_protocol::connection::Form;
use goodfetch_protocol::page::pause::PAGE_PAUSE;
use goodfetch_protocol::page::{Navigated, PAGE_GOTO, PageId, PageResponse, WaitUntil};
use goodfetch_protocol::plugin::HookStageName;

use super::arrival;
use super::blocked;
use super::blocking_off;
use super::challenge_ladder;
use super::hooks;
use super::{
    ConsentDeadline, ConsentDetection, ConsentObserved, Pages, check_lease,
    record_navigation_observation, record_navigation_timeline, record_scriptlets_for_url,
};
use crate::block_detection::BlockPlan;
use crate::blocks::Block;
use crate::cdp::driver::ArrivedDocument;
use crate::interception::AppliedScriptlets;
use crate::page_events::PageEvents;
use crate::page_navigation::Destination;
use crate::recovery;
use crate::sessions::{OpenPage, PageEvent, PersistContext};
use crate::trace;

/// Controls whether post-navigation settlement runs recovery/Challenge ladders,
/// Filter-list retries, and consent/wall-ask verdicts (`Full`) or evaluates
/// the document once without recursing into ladders or reloading
/// (`PostPauseNoLadders`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettlementMode {
    /// Explicit navigations, unjudged click/script navigations, and `wait_for_*`.
    Full,
    /// Post-Human-pause judgement (`judge_after_pause`).
    PostPauseNoLadders,
}

/// Arrived explicit navigation handed from `Pages::navigate_with_before` into
/// the unified settlement pipeline.
pub(super) struct ExplicitNavigation<'a> {
    pub(super) destination: Destination<'a>,
    pub(super) wait_until: WaitUntil,
    #[expect(
        clippy::option_option,
        reason = "the param's three states as the protocol carries them (ADR 0080): absent, `null` or a duration"
    )]
    pub(super) timeout: Option<Option<u64>>,
    pub(super) consent_deadline: ConsentDeadline,
    pub(super) nav_started: tokio::time::Instant,
    pub(super) arrived: ArrivedDocument,
    pub(super) read_encoding: bool,
    pub(super) blocked_before: u64,
    pub(super) run_hooks: bool,
    pub(super) applied_scriptlets: Option<AppliedScriptlets>,
}

/// Phase input describing the document entering [`Pages::settle_document`].
struct SettlementDocument<'a> {
    destination: Destination<'a>,
    operation: &'static str,
    wait_until: WaitUntil,
    #[expect(
        clippy::option_option,
        reason = "the param's three states as the protocol carries them (ADR 0080): absent, `null` or a duration"
    )]
    timeout: Option<Option<u64>>,
    response: PageResponse,
    received: SystemTime,
    loader: Option<String>,
    read_encoding: bool,
    blocked_before: u64,
    applied_scriptlets: Option<AppliedScriptlets>,
    consent_deadline: ConsentDeadline,
    unsent_requested: Option<&'a str>,
    unsent_waiting: Option<&'static str>,
}

/// Call-scoped context shared across settlement phases.
struct SettlementContext<'a> {
    page_id: &'a PageId,
    page: &'a OpenPage,
    mode: SettlementMode,
    events: Option<&'a Events>,
    context: Option<&'a CallContext>,
}

/// Settled document handed to [`Pages::complete_settled`].
struct SettledDocument {
    operation: &'static str,
    navigated: Navigated,
    consent_observed: ConsentObserved,
    consent_deadline: ConsentDeadline,
    wait_until: WaitUntil,
    blocked_before: u64,
    applied_scriptlets: Option<AppliedScriptlets>,
    check_lease_before_commit: bool,
}

impl Pages {
    /// Settles a document reached by an explicit navigation (`page.goto`,
    /// `page.reload`, `page.go_back`, `page.go_forward`), wrapping unified
    /// settlement in `after_navigation` and `page_ready` Hooks when enabled.
    pub(super) async fn finish_explicit_navigation(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        explicit: ExplicitNavigation<'_>,
        events: &Events,
        context: &CallContext,
    ) -> Result<Navigated, CallError> {
        let ExplicitNavigation {
            destination,
            wait_until,
            timeout,
            consent_deadline,
            nav_started,
            arrived,
            read_encoding,
            blocked_before,
            run_hooks,
            applied_scriptlets,
        } = explicit;
        let operation = destination.operation();
        let response = arrived.response;
        dispatch_nav_hook(
            run_hooks,
            page_id,
            page,
            HookStageName::AFTER_NAVIGATION,
            Some(response.url.as_str()),
        )
        .await?;
        page.owner.mark_document_judged(&response.request_id);
        let received = page
            .owner
            .response_answered_at(&response.request_id)
            .unwrap_or_else(|| page.clock.wall());
        let doc = SettlementDocument {
            destination,
            operation: destination.operation(),
            wait_until,
            timeout,
            response,
            received,
            loader: arrived.loader,
            read_encoding,
            blocked_before,
            applied_scriptlets,
            consent_deadline,
            unsent_requested: None,
            unsent_waiting: None,
        };
        let ctx = SettlementContext {
            page_id,
            page,
            mode: SettlementMode::Full,
            events: Some(events),
            context: Some(context),
        };
        let navigated = self.settle_document(ctx, doc).await?;
        dispatch_nav_hook(
            run_hooks,
            page_id,
            page,
            HookStageName::PAGE_READY,
            navigated.response.as_ref().map(|resp| resp.url.as_str()),
        )
        .await?;
        record_navigation_timeline(page_id, page, operation, nav_started, &navigated).await;
        Ok(navigated)
    }

    /// Judges the document the main frame of `page` committed last, unless a
    /// call judged it already, under [`SettlementMode::Full`] (ADRs 0006 and
    /// 0092). Returns `Ok(true)` when an unjudged document was pending and
    /// settled (including its consent and wall-ask verdicts), or `Ok(false)`
    /// when no unjudged document was pending.
    pub(super) fn judge_unjudged<'a>(
        &'a self,
        page: &'a OpenPage,
        page_id: &'a PageId,
        waiting: Option<&'static str>,
        context: Option<&'a CallContext>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, CallError>> + Send + 'a>>
    {
        Box::pin(async move {
            self.settle_unjudged(page, page_id, waiting, SettlementMode::Full, context)
                .await
        })
    }

    /// Judges, for an armed wait (`page.wait_for_request`, `wait_for_response`,
    /// `wait_for_url`, `wait_for_load_state`), any unjudged document its
    /// navigation reached under [`SettlementMode::Full`] (ADRs 0006 and 0092).
    pub(super) async fn judge_waited(
        &self,
        page_id: &PageId,
        operation: &'static str,
        context: &CallContext,
    ) -> Result<(), CallError> {
        let page = self.sessions.page(page_id).await?;
        let _ = self
            .judge_unjudged(&page, page_id, Some(operation), Some(context))
            .await?;
        Ok(())
    }

    /// Judges any unjudged document left after a Human pause ends under
    /// [`SettlementMode::PostPauseNoLadders`], forbidding Challenge ladder,
    /// lost-login recovery, wall-ask pauses, and Filter-list reloads (ADR 0092).
    pub(super) fn judge_unjudged_after_pause<'a>(
        &'a self,
        page: &'a OpenPage,
        page_id: &'a PageId,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), CallError>> + Send + 'a>>
    {
        Box::pin(async move {
            let _ = self
                .settle_unjudged(
                    page,
                    page_id,
                    Some(PAGE_PAUSE.name),
                    SettlementMode::PostPauseNoLadders,
                    None,
                )
                .await?;
            Ok(())
        })
    }

    async fn settle_unjudged(
        &self,
        page: &OpenPage,
        page_id: &PageId,
        waiting: Option<&'static str>,
        mode: SettlementMode,
        context: Option<&CallContext>,
    ) -> Result<bool, CallError> {
        let Some((response, received, requested)) = page.owner.take_unjudged_document() else {
            return Ok(false);
        };
        let loader = PageEvents::loader_of(&response.request_id).to_owned();
        record_navigation_observation(page, Some(&loader));
        let blocked_before = page.owner.filter_lists_blocked_watermark();
        let operation = waiting.unwrap_or(PAGE_GOTO.name);
        let doc = SettlementDocument {
            destination: Destination::Url(&requested),
            operation,
            wait_until: WaitUntil::Load,
            timeout: None,
            response,
            received,
            loader: Some(loader),
            read_encoding: false,
            blocked_before,
            applied_scriptlets: None,
            consent_deadline: ConsentDeadline::start_action(page),
            unsent_requested: Some(&requested),
            unsent_waiting: waiting,
        };
        let ctx = SettlementContext {
            page_id,
            page,
            mode,
            events: context.map(CallContext::events),
            context,
        };
        let _ = self.settle_document(ctx, doc).await?;
        Ok(true)
    }

    /// Single post-navigation settlement pipeline shared by explicit
    /// navigations, unjudged navigations, `wait_for_*`, and `judge_after_pause`.
    fn settle_document<'a>(
        &'a self,
        ctx: SettlementContext<'a>,
        mut doc: SettlementDocument<'a>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Navigated, CallError>> + Send + 'a>,
    > {
        Box::pin(async move {
            let judging = match doc.unsent_requested {
                Some(requested) => arrival::judging_unsent(
                    ctx.page,
                    ctx.page_id,
                    requested,
                    doc.unsent_waiting,
                    self.blocks.as_ref(),
                ),
                None => {
                    arrival::judging(ctx.page, ctx.page_id, doc.destination, self.blocks.as_ref())
                }
            };
            let consent_detection = match ctx.mode {
                SettlementMode::Full => ConsentDetection::Enabled,
                SettlementMode::PostPauseNoLadders => ConsentDetection::Off,
            };
            let blocked_since = doc.unsent_requested.is_none().then_some(doc.blocked_before);
            let (mut block, mut consent_observed, mut read) = self
                .detect_navigation_with(
                    ctx.page,
                    &judging,
                    &mut doc.response,
                    doc.loader.as_deref(),
                    doc.read_encoding,
                    consent_detection,
                    blocked_since,
                    &doc.consent_deadline,
                )
                .await?;
            if block.is_none() {
                block = self
                    .reclassify_replaced_navigation(
                        ctx.page,
                        &mut doc.response,
                        &mut doc.received,
                        &mut read,
                        &mut consent_observed,
                    )
                    .await;
            }
            let blocked_requests =
                navigation_list_blocks(ctx.page, &mut read, block.is_some(), blocked_since);
            let touched = !blocked_requests.is_empty();

            if let Some(block) = block {
                return self
                    .settle_blocked_document(ctx, doc, block, blocked_requests)
                    .await;
            }

            let judged = recovery::judge_with_read(&judging, &doc.response, read).await;
            self.settle_unblocked_document(ctx, doc, judged, consent_observed, touched)
                .await
        })
    }

    /// Resolves a document whose initial detection or replacement
    /// reclassification produced a [`Block`].
    async fn settle_blocked_document(
        &self,
        ctx: SettlementContext<'_>,
        doc: SettlementDocument<'_>,
        block: Block,
        blocked_requests: Vec<crate::interception::ListBlockedRequest>,
    ) -> Result<Navigated, CallError> {
        let check_lease_before_commit = doc.unsent_requested.is_some();
        stop_wall_refetch_on_block(ctx.page, ctx.page_id, &doc.response, block.cause.as_str())
            .await;
        if ctx.mode == SettlementMode::PostPauseNoLadders || !block.checks_the_browser() {
            ctx.page.owner.discard_cached_navigation();
            ctx.page.owner.advance_lists_blocked_watermark();
            return Err(blocked::blocked(block, &doc.response, doc.received));
        }
        let initial = challenge_ladder::ChallengeInitial {
            response: doc.response,
            block,
            blocked_requests,
        };
        let form = ctx.context.map_or(Form::Catalog, CallContext::form);
        let (navigated, consent_observed) = Box::pin(self.run_challenge_ladder(
            ctx.page_id,
            ctx.page,
            doc.destination,
            doc.wait_until,
            initial,
            ctx.events,
            form,
        ))
        .await
        .inspect_err(|_| ctx.page.owner.advance_lists_blocked_watermark())?;
        self.complete_settled(
            ctx.page_id,
            ctx.page,
            ctx.mode,
            SettledDocument {
                operation: doc.operation,
                navigated,
                consent_observed,
                consent_deadline: ConsentDeadline::start_action(ctx.page),
                wait_until: doc.wait_until,
                blocked_before: doc.blocked_before,
                applied_scriptlets: doc.applied_scriptlets,
                check_lease_before_commit,
            },
            ctx.context,
        )
        .await
    }

    /// Resolves a document without a [`Block`] through Filter-list blocking-off
    /// retry and lost-login recovery (in [`SettlementMode::Full`]) before
    /// finalization.
    async fn settle_unblocked_document(
        &self,
        ctx: SettlementContext<'_>,
        doc: SettlementDocument<'_>,
        judged: Result<(), CallError>,
        consent_observed: ConsentObserved,
        touched: bool,
    ) -> Result<Navigated, CallError> {
        let check_lease_before_commit = doc.unsent_requested.is_some();
        let (navigated, consent_observed, consent_deadline) = match ctx.mode {
            SettlementMode::PostPauseNoLadders => {
                if let Err(error) = judged {
                    ctx.page.owner.discard_cached_navigation();
                    ctx.page.owner.advance_lists_blocked_watermark();
                    return Err(error);
                }
                (
                    Navigated {
                        response: Some(doc.response),
                    },
                    ConsentObserved::None,
                    doc.consent_deadline,
                )
            }
            SettlementMode::Full => {
                let first = blocking_off::FirstLoad {
                    destination: doc.destination,
                    wait_until: doc.wait_until,
                    timeout: doc.timeout,
                    response: doc.response,
                    judged,
                    block: None,
                    touched,
                    consent_observed,
                };
                match Box::pin(self.unless_blocking_broke_it(
                    ctx.page_id,
                    ctx.page,
                    first,
                    &doc.consent_deadline,
                    ctx.events,
                ))
                .await
                {
                    Ok((navigated, consent_observed)) => {
                        (navigated, consent_observed, doc.consent_deadline)
                    }
                    Err(error) => {
                        ctx.page.owner.discard_cached_navigation();
                        let recovered = Box::pin(self.recover_logged_out(
                            ctx.page_id,
                            ctx.page,
                            doc.destination,
                            doc.wait_until,
                            ctx.page.driver.navigation_deadline(doc.timeout)?,
                            error,
                            ctx.events,
                            ctx.context,
                        ))
                        .await
                        .inspect_err(|_| ctx.page.owner.advance_lists_blocked_watermark())?;
                        (
                            recovered,
                            ConsentObserved::None,
                            ConsentDeadline::start_action(ctx.page),
                        )
                    }
                }
            }
        };

        self.complete_settled(
            ctx.page_id,
            ctx.page,
            ctx.mode,
            SettledDocument {
                operation: doc.operation,
                navigated,
                consent_observed,
                consent_deadline,
                wait_until: doc.wait_until,
                blocked_before: doc.blocked_before,
                applied_scriptlets: doc.applied_scriptlets,
                check_lease_before_commit,
            },
            ctx.context,
        )
        .await
    }

    /// Runs post-settlement finalization: lease check (for unsent navigations),
    /// consent and wall-ask verdicts (in [`SettlementMode::Full`] only),
    /// Response cache commit or discard, navigation Provenance, watermark
    /// advancement, and Session state persistence.
    async fn complete_settled(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        mode: SettlementMode,
        settled: SettledDocument,
        context: Option<&CallContext>,
    ) -> Result<Navigated, CallError> {
        let SettledDocument {
            operation,
            navigated,
            consent_observed,
            consent_deadline,
            wait_until,
            blocked_before,
            applied_scriptlets,
            check_lease_before_commit,
        } = settled;
        if check_lease_before_commit {
            page.life
                .call(PageEvent::Read, async { check_lease(page, operation) })
                .await?;
        }
        if mode == SettlementMode::Full {
            // A consent wall the runner found on the navigation's document is
            // the navigation's, once the runner judged it (ADR 0048).
            if let Err(error) = self
                .consent_verdict(page_id, page, consent_observed, consent_deadline, context)
                .await
            {
                page.owner.discard_cached_navigation();
                page.owner.advance_lists_blocked_watermark();
                return Err(error);
            }
            if let Err(error) = self.wall_ask_verdict(page_id, page, context).await {
                page.owner.discard_cached_navigation();
                page.owner.advance_lists_blocked_watermark();
                return Err(error);
            }
        }
        if wait_until == WaitUntil::Commit {
            // `WaitUntil::Commit` returns before the document body finishes
            // transferring; discard any held cache entry so an unfinished or
            // cut document cannot enter the Response cache (ADR 0118, #4912).
            page.owner.discard_cached_navigation();
        } else {
            page.owner.commit_cached_navigation().await;
        }
        record_navigation_provenance(
            page_id,
            page,
            &navigated,
            blocked_before,
            applied_scriptlets,
        )
        .await;
        page.owner.advance_lists_blocked_watermark();
        self.sessions
            .persist_page_state(page, PersistContext::after_input(operation))
            .await?;
        Ok(navigated)
    }

    /// Reclassifies a replaced document and updates `read` / `consent_observed`
    /// loaders when `response` advanced to a replacement document.
    async fn reclassify_replaced_navigation(
        &self,
        page: &OpenPage,
        response: &mut PageResponse,
        received: &mut SystemTime,
        read: &mut recovery::NavigationRead,
        consent_observed: &mut ConsentObserved,
    ) -> Option<Block> {
        let initial_request_id = response.request_id.clone();
        let block = self
            .reclassify_replaced_document(page, response, received, read.markers())
            .await;
        if response.request_id != initial_request_id {
            let replacement_loader = PageEvents::loader_of(&response.request_id).to_owned();
            record_navigation_observation(page, Some(&replacement_loader));
            read.set_loader(replacement_loader.clone());
            if let ConsentObserved::Detected { loader } = consent_observed {
                *loader = Some(replacement_loader);
            }
        }
        block
    }

    /// When a fast inline JS redirect or challenge clearance script commits a
    /// replacement document before `detect_navigation` reads the initial DOM,
    /// fetches the initial response body via CDP and classifies it through the
    /// `BlockClassifier` seam instead of hardcoding rules in `goodfetch-page`.
    /// If the initial document was not a block, advances `response`/`received`
    /// to the replacement document and classifies it instead.
    async fn reclassify_replaced_document(
        &self,
        page: &OpenPage,
        response: &mut PageResponse,
        received: &mut SystemTime,
        markers: &[String],
    ) -> Option<Block> {
        if !crate::blocks::enabled(&page.run.identity)
            || self.blocks.markers(response.status).is_empty()
        {
            return None;
        }
        let (current_loader, current_response, current_received) = page.owner.current_document()?;
        if current_loader == PageEvents::loader_of(&response.request_id) {
            return None;
        }
        let block_plan = BlockPlan::new(&page.run, &page.driver, self.blocks.as_ref(), response);
        if !block_plan.markers.is_empty() {
            if let Some(body) = page.owner.response_body_text(&response.request_id).await {
                if let Some(found) = self.blocks.classify(response, block_plan.party, &body) {
                    return Some(found);
                }
            } else if current_response.url == response.url
                && current_response.status < 400
                && let Some(found) = self
                    .blocks
                    .classify_self_reloaded(response, block_plan.party)
            {
                return Some(found);
            }
        }
        page.owner
            .mark_document_judged(&current_response.request_id);
        *response = current_response;
        *received = current_received;
        let current_plan = BlockPlan::new(&page.run, &page.driver, self.blocks.as_ref(), response);
        current_plan.classify(response, markers)
    }
}

async fn dispatch_nav_hook(
    run_hooks: bool,
    page_id: &PageId,
    page: &OpenPage,
    stage: HookStageName,
    url: Option<&str>,
) -> Result<(), CallError> {
    if run_hooks {
        hooks::dispatch(page_id, page, stage, url).await?;
    }
    Ok(())
}

fn navigation_list_blocks(
    page: &OpenPage,
    read: &mut recovery::NavigationRead,
    blocked: bool,
    blocked_since: Option<u64>,
) -> Vec<crate::interception::ListBlockedRequest> {
    let from_read = read.take_list_blocks();
    if from_read.is_empty() && blocked {
        page.owner.document_list_blocks(blocked_since)
    } else {
        from_read
    }
}

/// Ends Wall refetching for any cleared domain across `response.url` and its
/// `response.redirect_chain` hops when this Session previously cleared site
/// data for that domain and later hit any Block cause or Challenge
/// (ADR 0052:91-94; #1071).
pub(super) async fn stop_wall_refetch_on_block(
    page: &OpenPage,
    page_id: &PageId,
    response: &PageResponse,
    cause: &str,
) {
    crate::walls::stop_refetch_if_session_cleared(
        &page.run,
        &page.session,
        page_id,
        response,
        cause,
    )
    .await;
}

/// Records Filter-list blocking and scriptlet Provenance for `navigated`.
async fn record_navigation_provenance(
    page_id: &PageId,
    page: &OpenPage,
    navigated: &Navigated,
    blocked_before: u64,
    applied_scriptlets: Option<AppliedScriptlets>,
) {
    record_page_blocking(page_id, page, navigated, blocked_before).await;
    record_page_scriptlets(page_id, page, navigated, applied_scriptlets).await;
}

/// Records in Provenance whether Filter-list blocking was on for `navigated`'s
/// document, which Clean-up rules version applied, and how many requests the
/// Filter lists blocked during its load (ADR 0047).
async fn record_page_blocking(
    page_id: &PageId,
    page: &OpenPage,
    navigated: &Navigated,
    blocked_before: u64,
) {
    let Some(response) = &navigated.response else {
        return;
    };
    let blocking = page.owner.filter_lists_for(&response.url) == crate::interception::Lists::On;
    let blocked_requests = if blocking {
        page.owner
            .filter_lists_blocked()
            .saturating_sub(blocked_before)
    } else {
        0
    };
    let loader_id = PageEvents::loader_of(&response.request_id);
    trace::provenance_with(&page.run.trace, || {
        serde_json::json!({
            "action": "page_blocking",
            "page_id": page_id,
            "loader_id": loader_id,
            "session_id": &page.session,
            "url": &response.url,
            "actor": crate::navigation_provenance::ProvenanceActor::OrdinaryFiltering,
            "blocking": blocking,
            "clean_up_rules": blocking.then(|| page.owner.filter_lists_version()).flatten(),
            "blocked_requests": blocked_requests,
        })
    })
    .await;
}

/// Records in Provenance (and the Audit log for extra-list scriptlets) the
/// Filter-list scriptlets installed for `navigated`'s document, attributing
/// extra-list scriptlets to the configuration layer that set
/// `filter_lists.extra` (ADR 0047).
async fn record_page_scriptlets(
    page_id: &PageId,
    page: &OpenPage,
    navigated: &Navigated,
    applied: Option<AppliedScriptlets>,
) {
    let Some(response) = &navigated.response else {
        return;
    };
    record_scriptlets_for_url(page_id, page, &response.url, applied).await;
}
