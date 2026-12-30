//! The handler of `locator.scroll_collect` (#807): it reads a virtualized
//! or infinite list whole, step by step. Each step reads every match of
//! the locator through the program's page function (`collect.js`), keeps
//! each new key's value in first-seen order, scrolls the last match into
//! view through the guard, a gesture like a click's, and waits up to its
//! `step_wait` for an element with a new key. It ends `end_of_list` after
//! `idle_steps` steps in a row without one, or `max_rows` once it kept
//! that many, all under the call's `timeout`, else the Run's `timeout.wait`,
//! whose `deadline_exceeded` says what it kept. No other read scrolls.

use std::time::Duration;

use crate::sync::{AtomicBool, Mutex, Ordering};

use goodfetch_engine::{CallContext, CallError, Contribution, Handler};
use goodfetch_protocol::connection::{Form, WaitedFor};
use goodfetch_protocol::page::Locator;
use goodfetch_protocol::page::functions::{
    Declared, LOCATOR_SCROLL_COLLECT, ListEnded, LocatorScrollCollectParams, ScrollCollected, World,
};
use serde_json::Value;

use super::{GestureCall, Pages, gesture, in_call};
use crate::cdp::{CdpPage, SyncMode};
use crate::guard::{self, Action};
use crate::locator::{self, LocatorRef};
use crate::page_functions::{self, Collected, Injection};
use crate::page_reads::{MainEvalAll, Reads};
use crate::sessions::{OpenPage, PageEvent};

mod kept;

use kept::{Bounds, Kept, declared};

/// How long a step leaves between two reads while it waits for a new key.
const POLL: Duration = Duration::from_millis(100);

/// Adds the handler of `locator.scroll_collect`.
pub(super) fn with_scroll_collect_handler(
    contribution: Contribution,
    pages: &Pages,
) -> Contribution {
    let collecting = pages.clone();
    contribution.with_handler(Handler::new(
        &LOCATOR_SCROLL_COLLECT,
        move |params: LocatorScrollCollectParams, context: CallContext| {
            let arrival_epoch = collecting.locator_handler_epoch(&params.locator.page_id);
            let pages = collecting.clone();
            in_call((LOCATOR_SCROLL_COLLECT.name, context.form()), async move {
                let bounds = Bounds::of(&params)?;
                Box::pin(pages.scroll_collect(params, bounds, arrival_epoch, &context)).await
            })
        },
    ))
}

/// One collection's page and how it reads and scrolls it.
struct Collection<'a> {
    page: &'a OpenPage,
    locator: &'a Locator,
    function: &'a str,
    arg: Option<&'a Value>,
    world: World,
    sync_closed: bool,
    reprobe_closed: AtomicBool,
    prepared: page_functions::Prepared,
    arrival_epoch: u64,
    form: Form,
    for_model: bool,
}

impl Collection<'_> {
    async fn read_main_world_with_closed_roots(
        &self,
        cdp: &CdpPage,
        reads: &crate::page_reads::Reads,
        operation: &'static str,
    ) -> Result<page_functions::Returned, CallError> {
        let was_reprobe = self.reprobe_closed.load(Ordering::Acquire);
        let eval_all = || async {
            let Some(captured) = Box::pin(guard::collect_for_evaluate_all(
                &self.page.driver,
                reads,
                operation,
                LocatorRef::of(self.locator),
                &self.page.test_id_attribute,
            ))
            .await?
            else {
                return reads.evaluate(&self.prepared, operation).await;
            };
            Box::pin(reads.evaluate_captured_all_main(
                &captured,
                MainEvalAll {
                    get_item_call: guard::CALL_GET_EVAL_ITEM,
                    drop_call: guard::CALL_DROP_EVAL_TARGET,
                    function: self.function,
                    arg: self.arg,
                    operation,
                    scroll_collect: true,
                },
            ))
            .await
        };
        let fail_sync = || {
            CallError::protocol(
                goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
                format!("closed shadow-root synchronization failed during `{operation}`"),
            )
        };
        let probe = cdp
            .probe_main_closed_shadow_roots(SyncMode::from_probed(was_reprobe))
            .await;
        if probe.failed_sync() {
            return Err(fail_sync());
        }
        if probe.present() {
            return eval_all().await;
        }
        let returned = reads.evaluate(&self.prepared, operation).await?;
        if returned.is_empty_scroll_collect() {
            self.reprobe_closed.store(true, Ordering::Release);
            if !was_reprobe && !probe.probed() {
                let reprobed = cdp
                    .probe_main_closed_shadow_roots(SyncMode::AfterMiss)
                    .await;
                if reprobed.failed_sync() {
                    return Err(fail_sync());
                }
                if reprobed.present() {
                    return eval_all().await;
                }
            }
        }
        Ok(returned)
    }

    /// Reads every match once through the program's page function.
    async fn read(&self) -> Result<Collected, CallError> {
        let operation = LOCATOR_SCROLL_COLLECT.name;
        if self.locator.frames.is_empty() {
            let returns = self
                .page
                .life
                .call(PageEvent::read(self.for_model), async {
                    let cdp = CdpPage::of(&self.page.driver);
                    let reads = self.page.owner.reads().await?;
                    if self.world == World::Main && self.sync_closed {
                        return self
                            .read_main_world_with_closed_roots(&cdp, &reads, operation)
                            .await;
                    }
                    if self.world == World::Isolated && self.sync_closed {
                        // Spec #4662: keep unprobed normal documents at zero
                        // closed-shadow sync overhead (`examples/counts.rs`
                        // `(0, 0, 0)`), syncing eagerly once closed roots are
                        // known/dirtied and on empty-match fallback.
                        let returned = reads
                            .evaluate_lazy_closed_roots(&self.prepared, operation)
                            .await?;
                        if returned.is_empty_scroll_collect() {
                            let was_reprobe = self.reprobe_closed.swap(true, Ordering::AcqRel);
                            return reads
                                .evaluate_with_closed_roots(
                                    &self.prepared,
                                    operation,
                                    Some(SyncMode::from_probed(was_reprobe)),
                                )
                                .await;
                        }
                        return Ok(returned);
                    }
                    reads.evaluate(&self.prepared, operation).await
                })
                .await?;
            return page_functions::collected(page_functions::answered(
                returns,
                (self.form, operation),
            )?);
        }
        let returns = self
            .page
            .life
            .call(
                PageEvent::read(self.for_model),
                Box::pin(self.read_in_frames(operation)),
            )
            .await?;
        let Some(returns) = returns else {
            return Ok(Collected {
                rows: Vec::new(),
                matched: 0,
                declared: None,
            });
        };
        page_functions::collected(page_functions::answered(returns, (self.form, operation))?)
    }

    async fn read_in_single_frame(
        &self,
        reads: &Reads,
        frame: &crate::cdp::ChildFrameTarget,
        locator_ref: crate::locator::LocatorRef<'_>,
        operation: &'static str,
    ) -> Result<Option<page_functions::Returned>, CallError> {
        if self.world == World::Main && self.sync_closed {
            match Box::pin(guard::frames::collect_for_evaluate_all_in_frame(
                &self.page.driver,
                reads,
                crate::guard::frames::FrameEvalAllRequest {
                    session: &frame.session,
                    frame_id: &frame.frame_id,
                    operation,
                    locator: locator_ref,
                    test_id_attribute: &self.page.test_id_attribute,
                    sync_mode: SyncMode::Cached,
                },
            ))
            .await?
            {
                guard::frames::FrameEvalAllCapture::Captured(captured) => {
                    return Box::pin(reads.evaluate_captured_all_main(
                        &captured,
                        MainEvalAll {
                            get_item_call: guard::CALL_GET_EVAL_ITEM,
                            drop_call: guard::CALL_DROP_EVAL_TARGET,
                            function: self.function,
                            arg: self.arg,
                            operation,
                            scroll_collect: true,
                        },
                    ))
                    .await
                    .map(Some);
                }
                guard::frames::FrameEvalAllCapture::FrameGone => return Ok(None),
                guard::frames::FrameEvalAllCapture::NoClosedRoots => {}
            }
        }
        let closed_sync = self.sync_closed.then_some(SyncMode::Cached);
        reads
            .evaluate_in_frame_with_closed_roots(
                (&frame.session, &frame.frame_id),
                &self.prepared,
                operation,
                closed_sync,
            )
            .await
            .map(Some)
    }

    async fn read_in_frames(
        &self,
        operation: &'static str,
    ) -> Result<Option<page_functions::Returned>, CallError> {
        let locator_ref = crate::locator::LocatorRef::of(self.locator);
        let cdp = CdpPage::of(&self.page.driver);
        let reads = self.page.owner.reads().await?;
        let frames = match crate::guard::frames::resolve(
            &cdp,
            &reads,
            locator_ref.frames,
            &self.page.test_id_attribute,
            operation,
            true,
            crate::cdp::SyncMode::Cached,
        )
        .await?
        {
            crate::guard::frames::FrameTargets::Invalid { selector, message } => {
                return Err(crate::locator::unparsed(selector.as_deref(), &message));
            }
            crate::guard::frames::FrameTargets::Ambiguous(matches) => {
                return Err(crate::guard::target_not_unique_now(
                    self.form,
                    locator_ref,
                    matches,
                ));
            }
            crate::guard::frames::FrameTargets::Empty(_) => {
                return Ok(None);
            }
            crate::guard::frames::FrameTargets::Frames(frames) => frames,
        };
        if frames.len() == 1 {
            return self
                .read_in_single_frame(&reads, &frames[0], locator_ref, operation)
                .await;
        }
        let matched = crate::guard::frames::matching_frames(
            &cdp,
            &reads,
            &frames,
            locator_ref,
            &self.page.test_id_attribute,
            operation,
            SyncMode::Cached,
        )
        .await?;
        match matched.len() {
            0 => Ok(None),
            1 => {
                self.read_in_single_frame(&reads, &matched[0].0, locator_ref, operation)
                    .await
            }
            _ => {
                let matching_list: Vec<_> = matched.into_iter().map(|(frame, _)| frame).collect();
                Err(crate::guard::frames::target_not_unique_across(
                    &reads,
                    &matching_list,
                    locator_ref,
                    &self.page.test_id_attribute,
                    operation,
                    self.form,
                )
                .await?)
            }
        }
    }

    /// Scrolls the last match into view through the guard, a gesture under
    /// the Run's `timeout.action`.
    async fn scroll(&self) -> Result<(), CallError> {
        gesture(GestureCall {
            page: self.page,
            operation: LOCATOR_SCROLL_COLLECT.name,
            locator: self.locator,
            action: Action::Scroll,
            force: false,
            spent: Duration::ZERO,
            arrival_epoch: self.arrival_epoch,
            form: self.form,
        })
        .await
        .map(|_| ())
    }

    /// Reads and scrolls until the list ends, keeping its rows in `kept`.
    async fn run(&self, bounds: Bounds, kept: &Mutex<Kept>) -> Result<ScrollCollected, CallError> {
        let keep = |collected: Collected| {
            let mut kept = kept.lock();
            let added = kept.keep(collected, bounds.max_rows);
            (added, kept.full(bounds.max_rows))
        };
        let answer =
            |ended: ListEnded, declared: Option<Declared>| kept.lock().finish(ended, declared);
        let clock = &self.page.clock;
        let mut collected = self.read().await?;
        let mut matched = collected.matched;
        let mut list = declared(collected.declared);
        if keep(collected).1 {
            return Ok(answer(ListEnded::MaxRows, list));
        }
        let mut idle = 0;
        loop {
            if matched > 0 {
                self.scroll().await?;
            }
            let until = clock.now() + bounds.step_wait;
            let grew = loop {
                collected = self.read().await?;
                matched = collected.matched;
                if matched > 0 {
                    list = declared(collected.declared);
                }
                let (added, full) = keep(collected);
                if full {
                    return Ok(answer(ListEnded::MaxRows, list));
                }
                if added > 0 {
                    break true;
                }
                let now = clock.now();
                if now >= until {
                    break false;
                }
                clock.sleep(POLL.min(until - now)).await;
            };
            idle = if grew { 0 } else { idle + 1 };
            if idle >= bounds.idle_steps {
                return Ok(answer(ListEnded::EndOfList, list));
            }
        }
    }
}

impl Pages {
    /// Collects the list `params` names, as the module says.
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %params.locator.page_id.0, operation = LOCATOR_SCROLL_COLLECT.name, run_id = tracing::field::Empty))]
    async fn scroll_collect(
        &self,
        params: LocatorScrollCollectParams,
        bounds: Bounds,
        arrival_epoch: u64,
        context: &CallContext,
    ) -> Result<ScrollCollected, CallError> {
        let form = context.form();
        let page_id = &params.locator.page_id;
        let (page, spent) = self
            .open(
                page_id,
                |page| {
                    let deadline = page.owner.wait_deadline(params.timeout)?;
                    Ok(deadline.deadline().cloned())
                },
                Some(context),
            )
            .await?;
        tracing::Span::current().record("run_id", page.run.identity.id().as_str());
        let deadline = page
            .owner
            .wait_deadline(params.timeout)?
            .having_spent(spent);
        let world = params.world.unwrap_or(World::Isolated);
        if world == World::Main {
            page.injections
                .mark(
                    &page.run.trace,
                    &page.session,
                    page_id,
                    Injection::ScrollCollect,
                )
                .await;
        }
        page.sending(LOCATOR_SCROLL_COLLECT.name).await?;
        let locator_ref = LocatorRef::of(&params.locator);
        let collection = Collection {
            page: &page,
            locator: &params.locator,
            function: &params.function,
            arg: params.arg.as_ref(),
            world,
            sync_closed: !locator::is_pure_xpath(locator_ref),
            reprobe_closed: AtomicBool::new(false),
            prepared: page_functions::prepare_scroll_collect(
                &params.function,
                params.arg.as_ref(),
                locator_ref,
                &page.test_id_attribute,
                world,
            )?,
            arrival_epoch,
            form,
            for_model: context.acts_for_model(),
        };
        let kept = Mutex::new(Kept::default());
        deadline
            .within_seeing(
                WaitedFor::LIST_END,
                Box::pin(collection.run(bounds, &kept)),
                || Some(kept.lock().observed()),
            )
            .await?
    }
}
