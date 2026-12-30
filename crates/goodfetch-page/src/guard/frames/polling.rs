//! Frame-scoped guard action checking and wait polling across same-origin and
//! out-of-process frames (ADR 0085; ticket #3285).

mod capture;

use std::time::Duration;

use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;

pub(in crate::guard) use self::capture::capture_for_evaluate;
pub(crate) use self::capture::{
    FrameEvalAllCapture, FrameEvalAllRequest, collect_for_evaluate_all_in_frame,
};
use self::capture::{FrameWaitRecheck, FrameWaitRecheckOutcome, recheck_frame_wait_closed_roots};
use super::{FrameTargets, describe_across, matching_frames, resolve};
use crate::cdp::driver::PageDriver;
use crate::cdp::{CdpPage, ChildFrameTarget, SyncMode, SyncResult};
use crate::errors::Unanswered;
use crate::guard::check::{
    self, CALL_CHECK, CheckExtras, GUARD_BUNDLE, GuardReply, Seen, Step, Target,
};
use crate::guard::{
    ActionBudget, Awaited, CHECK_GRACE, CheckOutcome, CheckTiming, DispatchTracker, PendingDisarm,
    RECHECK, SLICE, Wait, Waited, is_pre_mutation_seen, mismatched, no_value, run_with_budget,
    sleep_window, timeout_seen, wait_deadline_error, wait_poll_slice,
};
use crate::locator::{self, LocatorRef};
use crate::page_reads::{Reads, Turn};

/// Static parameters for one frame-scoped guard action check.
pub(in crate::guard) struct FrameCheckContext<'a> {
    pub(in crate::guard) locator: LocatorRef<'a>,
    pub(in crate::guard) operation: &'static str,
    pub(in crate::guard) test_id_attribute: &'a str,
    pub(in crate::guard) kind: &'a str,
    pub(in crate::guard) human_scroll: bool,
    pub(in crate::guard) mutates_in_check: bool,
    pub(in crate::guard) extras: CheckExtras<'a>,
    pub(in crate::guard) slice_cap: Duration,
}

/// Mutable per-attempt state threaded across frame-scoped action polls.
pub(in crate::guard) struct FrameCheckState<'a, 'b> {
    pub(in crate::guard) answered: &'a mut bool,
    pub(in crate::guard) isolated_probed: &'a mut bool,
    pub(in crate::guard) tracker: &'a mut DispatchTracker<'b>,
}

/// Outcome of probing one child frame during `frames::wait`.
enum FrameWaitProbe {
    /// Checked and closed-shadow-verified observation.
    Seen(Seen),
    /// Frame document went away or is still loading.
    FrameGone,
    /// Outer wait budget expired (optionally carrying a recheck observation).
    TimedOut(Option<Seen>),
}

/// Synchronizes closed shadow roots, runs `CALL_CHECK`, and verifies
/// post-check mutations for one child frame during `frames::wait`.
async fn probe_frame_wait_once(
    recheck: &FrameWaitRecheck<'_>,
    sync_mode: SyncMode,
    slice: Duration,
    answered: &mut bool,
    budget: &mut Option<ActionBudget>,
) -> Result<FrameWaitProbe, CallError> {
    let Some((pre_ctx, pre_sync)) = pre_sync_frame_for_wait(
        recheck.cdp,
        recheck.checking,
        recheck.frame,
        recheck.wait.operation,
        recheck.sync_closed,
        sync_mode,
        budget,
    )
    .await?
    else {
        return Ok(FrameWaitProbe::TimedOut(None));
    };
    let arg = check::wait_argument(
        check::LocatorQueryRef {
            selector: recheck.wait.locator.selector,
            by: recheck.wait.locator.by,
            steps: recheck.wait.locator.steps,
        },
        recheck.step.as_str(),
        recheck.bounds,
        slice,
        recheck.wait.test_id_attribute,
    );
    let Some(checked) = run_with_budget(
        budget,
        recheck.checking.call_guard_in_frame::<_, GuardReply>(
            (&recheck.frame.session, &recheck.frame.frame_id),
            &GUARD_BUNDLE,
            CALL_CHECK,
            &arg,
            recheck.wait.operation,
        ),
    )
    .await
    else {
        return Ok(FrameWaitProbe::TimedOut(None));
    };
    let Some((ctx, reply)) = checked? else {
        return Ok(FrameWaitProbe::FrameGone);
    };
    *answered = true;
    match recheck_frame_wait_closed_roots(
        recheck,
        ctx,
        pre_ctx.is_some_and(|pre| ctx != pre),
        pre_sync,
        reply,
        budget,
    )
    .await?
    {
        FrameWaitRecheckOutcome::Seen(s) => Ok(FrameWaitProbe::Seen(s)),
        FrameWaitRecheckOutcome::TimedOut(s) => Ok(FrameWaitProbe::TimedOut(Some(s))),
    }
}

/// Runs [`pre_sync_frame_closed_roots`] inside `budget` when `sync_closed` is
/// set, returning `Ok(None)` when `budget` expired before sync completed.
async fn pre_sync_frame_for_wait(
    cdp: &CdpPage,
    reads: &Reads,
    frame: &ChildFrameTarget,
    operation: &'static str,
    sync_closed: bool,
    sync_mode: SyncMode,
    budget: &mut Option<ActionBudget>,
) -> Result<Option<(Option<i64>, SyncResult)>, CallError> {
    if !sync_closed {
        return Ok(Some((
            None,
            SyncResult::unprobed(cdp.closed_shadow_epoch(Some(&frame.session))),
        )));
    }
    let Some(res) = run_with_budget(
        budget,
        pre_sync_frame_closed_roots(cdp, reads, frame, operation, sync_mode),
    )
    .await
    else {
        return Ok(None);
    };
    res.map(Some)
}

/// Ensures `frame`'s guard bundle is installed and synchronizes its closed
/// shadow roots before a check or wait poll.
async fn pre_sync_frame_closed_roots(
    cdp: &CdpPage,
    reads: &Reads,
    frame: &ChildFrameTarget,
    operation: &'static str,
    sync_mode: SyncMode,
) -> Result<(Option<i64>, SyncResult), CallError> {
    let Some((pre_ctx, _)) = reads
        .ensure_frame_guard_bundle((&frame.session, &frame.frame_id), &GUARD_BUNDLE, operation)
        .await?
    else {
        return Ok((
            None,
            SyncResult::failed(cdp.closed_shadow_epoch(Some(&frame.session)), true),
        ));
    };
    Ok((
        Some(pre_ctx),
        cdp.sync_frame_closed_shadow_roots(&frame.session, &frame.frame_id, pre_ctx, sync_mode)
            .await,
    ))
}

/// Unwraps one budgeted frame `CALL_CHECK` result, marking `tracker`
/// irrevocable whenever a mutating check stops without a pre-mutation reply.
fn unwrap_frame_check_reply(
    result: Option<Result<Option<(i64, GuardReply)>, Unanswered>>,
    mutates_in_check: bool,
    tracker: &mut DispatchTracker,
) -> Result<Result<(i64, GuardReply), CheckOutcome>, CallError> {
    let Some(check_result) = result else {
        if mutates_in_check {
            tracker.mark_irrevocable();
        }
        return Ok(Err(CheckOutcome::TimedOut));
    };
    match check_result {
        Ok(Some(pair)) => Ok(Ok(pair)),
        Ok(None) => {
            if mutates_in_check {
                tracker.mark_irrevocable();
            }
            Err(no_value())
        }
        Err(Unanswered::WorldGone) => {
            if mutates_in_check {
                tracker.mark_irrevocable();
            }
            Ok(Err(CheckOutcome::WorldGone))
        }
        Err(Unanswered::Failed(error)) => {
            if mutates_in_check {
                tracker.mark_irrevocable();
            }
            Err(error)
        }
    }
}

/// Runs one check of a frame-scoped action (`!locator.frames.is_empty()`) for
/// `guard::attempt` or `guard::drag`, resolving the frame chain, translating
/// pointer coordinates to main-viewport space, and focusing `turn` onto the
/// target frame.
#[expect(
    clippy::too_many_lines,
    reason = "handles single-frame check, closed-shadow retry, coordinate translation, and multi-frame Any uniqueness"
)]
pub(in crate::guard) async fn check_action(
    page: &PageDriver,
    turn: &mut Turn,
    ctx: FrameCheckContext<'_>,
    budget: &mut ActionBudget,
    timing: CheckTiming<'_>,
    state: FrameCheckState<'_, '_>,
) -> Result<CheckOutcome, CallError> {
    let CheckTiming {
        clock, progress, ..
    } = timing;
    let cdp = CdpPage::of(page);
    let reads = Reads::of(cdp.clone());
    let sync_mode = SyncMode::from_probed(*state.isolated_probed);
    let Some(resolved) = budget
        .run_before_deadline(resolve(
            &cdp,
            &reads,
            ctx.locator.frames,
            ctx.test_id_attribute,
            ctx.operation,
            true,
            sync_mode,
        ))
        .await
    else {
        return Ok(CheckOutcome::TimedOut);
    };
    let target = match resolved? {
        FrameTargets::Invalid { selector, message } => {
            *state.answered = true;
            return Ok(CheckOutcome::Seen(GuardReply::unmutated(Seen::Invalid {
                selector,
                message,
            })));
        }
        FrameTargets::Ambiguous(matches) => {
            *state.answered = true;
            let wait = RECHECK.min(budget.remaining());
            let _ = budget
                .run_before_deadline(sleep_window(clock, progress, wait))
                .await;
            return Ok(CheckOutcome::Seen(GuardReply::unmutated(Seen::Waiting {
                step: Step::Unique,
                observed: format!("{} frames match", matches.len()),
                matches,
            })));
        }
        FrameTargets::Empty(observed) => {
            *state.answered = true;
            *state.isolated_probed = true;
            let wait = RECHECK.min(budget.remaining());
            let _ = budget
                .run_before_deadline(sleep_window(clock, progress, wait))
                .await;
            return Ok(CheckOutcome::Seen(GuardReply::unmutated(Seen::waiting(
                Step::Attached,
                observed,
            ))));
        }
        FrameTargets::Frames(mut frames) if frames.len() == 1 => {
            frames.pop().expect("invariant: checked frames.len() == 1")
        }
        FrameTargets::Frames(frames) => {
            let Some(matched_res) = budget
                .run_before_deadline(matching_frames(
                    &cdp,
                    &reads,
                    &frames,
                    ctx.locator,
                    ctx.test_id_attribute,
                    ctx.operation,
                    sync_mode,
                ))
                .await
            else {
                return Ok(CheckOutcome::TimedOut);
            };
            let matched = matched_res?;
            let total: u64 = matched.iter().map(|(_, count)| *count).sum();
            if total == 0 {
                *state.answered = true;
                *state.isolated_probed = true;
                let wait = RECHECK.min(budget.remaining());
                let _ = budget
                    .run_before_deadline(sleep_window(clock, progress, wait))
                    .await;
                return Ok(CheckOutcome::Seen(GuardReply::unmutated(Seen::waiting(
                    Step::Attached,
                    "no element matches in any frame",
                ))));
            }
            let ambiguous_match = if ctx.kind == "scroll" {
                matched.len() > 1
            } else {
                total > 1
            };
            if ambiguous_match {
                let matching_list: Vec<ChildFrameTarget> =
                    matched.into_iter().map(|(frame, _)| frame).collect();
                let Some(descriptions) = budget
                    .run_before_deadline(describe_across(
                        &reads,
                        &matching_list,
                        ctx.locator,
                        ctx.test_id_attribute,
                        ctx.operation,
                    ))
                    .await
                else {
                    return Ok(CheckOutcome::TimedOut);
                };
                let descriptions = descriptions?;
                *state.answered = true;
                let wait = RECHECK.min(budget.remaining());
                let _ = budget
                    .run_before_deadline(sleep_window(clock, progress, wait))
                    .await;
                return Ok(CheckOutcome::Seen(GuardReply::unmutated(Seen::Waiting {
                    step: Step::Unique,
                    observed: format!("{total} elements match"),
                    matches: descriptions,
                })));
            }
            matched
                .into_iter()
                .next()
                .expect("invariant: total > 0 implies at least one matching frame")
                .0
        }
    };

    let sync_closed = !locator::is_pure_xpath(ctx.locator);
    let (pre_ctx, pre_sync) = if sync_closed {
        let Some(synced) = budget
            .run_before_deadline(pre_sync_frame_closed_roots(
                &cdp,
                &reads,
                &target,
                ctx.operation,
                sync_mode,
            ))
            .await
        else {
            return Ok(CheckOutcome::TimedOut);
        };
        synced?
    } else {
        (
            None,
            SyncResult::unprobed(cdp.closed_shadow_epoch(Some(&target.session))),
        )
    };
    if ctx.mutates_in_check
        && sync_closed
        && (pre_sync.failed_sync()
            || pre_sync.epoch != cdp.closed_shadow_epoch(Some(&target.session)))
    {
        return Ok(CheckOutcome::WorldGone);
    }

    let check_remaining = budget.remaining();
    if check_remaining.is_zero() {
        return Ok(CheckOutcome::TimedOut);
    }
    let argument = check::argument(
        Target::Locator(ctx.locator.selector, ctx.locator.by, ctx.locator.steps),
        ctx.kind,
        check_remaining.min(ctx.slice_cap),
        ctx.human_scroll,
        ctx.test_id_attribute,
        ctx.extras,
    );
    if ctx.mutates_in_check {
        state.tracker.mark_tentative();
    }
    let call = argument.call_stub();
    let check_result = if *state.answered {
        let grace = check_remaining.saturating_add(CHECK_GRACE);
        tokio::select! {
            biased;
            res = budget.track(turn.check_in_frame::<_, GuardReply>(
                (&target.session, &target.frame_id),
                &GUARD_BUNDLE,
                call,
                &argument,
            )) => Some(res),
            () = sleep_window(clock, progress, grace) => None,
        }
    } else {
        Some(
            budget
                .track(turn.check_in_frame::<_, GuardReply>(
                    (&target.session, &target.frame_id),
                    &GUARD_BUNDLE,
                    call,
                    &argument,
                ))
                .await,
        )
    };
    let (mut frame_ctx, reply) =
        match unwrap_frame_check_reply(check_result, ctx.mutates_in_check, state.tracker)? {
            Ok((frame_ctx, reply)) => {
                *state.answered = true;
                if ctx.mutates_in_check && is_pre_mutation_seen(&reply.seen) {
                    state.tracker.clear_tentative();
                }
                (frame_ctx, reply)
            }
            Err(outcome) => return Ok(outcome),
        };
    let ctx_changed = pre_ctx.is_some_and(|pre| frame_ctx != pre);
    let mutated_since = ctx_changed
        || reply.mutated_since_sync(pre_sync, cdp.closed_shadow_epoch(Some(&target.session)));
    let mut seen = reply.seen;

    // Closed shadow root fallback inside this specific target frame only.
    let missing = matches!(
        seen,
        Seen::Waiting {
            step: Step::Attached,
            ..
        }
    );
    let mutated_recheck = mutated_since
        && !matches!(seen, Seen::Invalid { .. })
        && (!ctx.mutates_in_check || is_pre_mutation_seen(&seen));
    if reply.dom_mutated && !(sync_closed && ((missing && !pre_sync.probed()) || mutated_recheck)) {
        cdp.invalidate_closed_shadow_roots(Some(&target.session));
    }
    if sync_closed && ((missing && !pre_sync.probed()) || mutated_recheck) {
        let mut pending_disarm = matches!(seen, Seen::Armed { forced: false, .. }).then(|| {
            PendingDisarm::new(
                page.clone(),
                turn.child_guard_target(&target.session, &target.frame_id, frame_ctx),
            )
        });
        if mutated_since {
            cdp.note_dom_mutation(Some(&target.session));
        }
        if missing {
            *state.isolated_probed = true;
        }
        if budget.remaining().is_zero() {
            return Ok(CheckOutcome::TimedOut);
        }
        let Some(recheck_sync) = budget
            .run_before_deadline(cdp.sync_frame_closed_shadow_roots(
                &target.session,
                &target.frame_id,
                frame_ctx,
                SyncMode::AfterMiss,
            ))
            .await
        else {
            return Ok(CheckOutcome::TimedOut);
        };
        if recheck_sync.failed_sync() && mutated_recheck {
            return Ok(CheckOutcome::WorldGone);
        }
        if recheck_sync.present() {
            let probe_arg = check::argument(
                Target::Locator(ctx.locator.selector, ctx.locator.by, ctx.locator.steps),
                ctx.kind,
                Duration::ZERO,
                ctx.human_scroll,
                ctx.test_id_attribute,
                ctx.extras,
            );
            if ctx.mutates_in_check {
                state.tracker.mark_tentative();
            }
            let retried_res = budget
                .run_before_deadline(turn.check_in_frame::<_, GuardReply>(
                    (&target.session, &target.frame_id),
                    &GUARD_BUNDLE,
                    probe_arg.call_stub(),
                    &probe_arg,
                ))
                .await;
            let (retried_ctx, retried) =
                match unwrap_frame_check_reply(retried_res, ctx.mutates_in_check, state.tracker)? {
                    Ok(pair) => pair,
                    Err(outcome) => return Ok(outcome),
                };
            if ctx.mutates_in_check && is_pre_mutation_seen(&retried.seen) {
                state.tracker.clear_tentative();
            }
            frame_ctx = retried_ctx;
            if let Some(disarm) = pending_disarm.as_mut() {
                disarm.forget();
            }
            if retried
                .mutated_since_sync(recheck_sync, cdp.closed_shadow_epoch(Some(&target.session)))
                && (matches!(retried.seen, Seen::Armed { .. } | Seen::Focused { .. })
                    || (!ctx.mutates_in_check && matches!(retried.seen, Seen::Done)))
            {
                if matches!(retried.seen, Seen::Armed { forced: false, .. }) {
                    let guard =
                        turn.child_guard_target(&target.session, &target.frame_id, frame_ctx);
                    PendingDisarm::new(page.clone(), guard).disarm_now().await;
                }
                cdp.note_dom_mutation(Some(&target.session));
                seen = Seen::waiting(Step::Stable, "DOM mutated during closed-root verification");
            } else {
                seen = retried.seen;
            }
        } else if let Some(disarm) = pending_disarm.as_mut() {
            disarm.forget();
        }
    }

    match seen {
        Seen::Armed {
            ref mut x,
            ref mut y,
            ref mut width,
            ref mut height,
            ..
        } => {
            let disarm = || {
                PendingDisarm::new(
                    page.clone(),
                    turn.child_guard_target(&target.session, &target.frame_id, frame_ctx),
                )
            };
            let Some(offset) = budget
                .run_before_deadline(cdp.child_frame_offset(&target.owner_chain))
                .await
            else {
                disarm().disarm_now().await;
                return Ok(CheckOutcome::TimedOut);
            };
            let Some((ox, oy)) = offset else {
                disarm().disarm_now().await;
                let wait = RECHECK.min(budget.remaining());
                let _ = budget
                    .run_before_deadline(sleep_window(clock, progress, wait))
                    .await;
                return Ok(CheckOutcome::Seen(GuardReply::unmutated(Seen::waiting(
                    Step::Visible,
                    "the frame's owner element is not visible",
                ))));
            };
            *x += ox;
            *y += oy;
            let Some(main_viewport) = budget.run_before_deadline(cdp.main_viewport_size()).await
            else {
                disarm().disarm_now().await;
                return Ok(CheckOutcome::TimedOut);
            };
            if let Some((mw, mh)) = main_viewport {
                *width = mw;
                *height = mh;
            } else {
                *width = (*width + ox).max(*x + 1.0);
                *height = (*height + oy).max(*y + 1.0);
            }
        }
        Seen::Scroll {
            ref mut width,
            ref mut height,
            ref mut anchor,
            ..
        } => {
            let Some(offset) = budget
                .run_before_deadline(cdp.child_frame_offset(&target.owner_chain))
                .await
            else {
                return Ok(CheckOutcome::TimedOut);
            };
            let Some((ox, oy)) = offset else {
                let wait = RECHECK.min(budget.remaining());
                let _ = budget
                    .run_before_deadline(sleep_window(clock, progress, wait))
                    .await;
                return Ok(CheckOutcome::Seen(GuardReply::unmutated(Seen::waiting(
                    Step::Visible,
                    "the frame's owner element is not visible",
                ))));
            };
            let Some(main_viewport) = budget.run_before_deadline(cdp.main_viewport_size()).await
            else {
                return Ok(CheckOutcome::TimedOut);
            };
            *anchor = Some(visible_frame_center(
                (ox, oy),
                (*width, *height),
                main_viewport,
            ));
            if let Some((mw, mh)) = main_viewport {
                *width = mw;
                *height = mh;
            }
        }
        _ => {}
    }

    turn.focus_child_frame(target.session, target.frame_id, frame_ctx);
    Ok(CheckOutcome::Seen(GuardReply::unmutated(seen)))
}

/// Frame-scoped implementation of `guard::wait` (`locator.wait_for` and
/// `locator.wait_for_count`) when `!wait.locator.frames.is_empty()`.
#[expect(
    clippy::too_many_lines,
    reason = "handles Count, Hidden/Detached, and Attached/Visible/Enabled wait loops across resolved frames"
)]
pub(in crate::guard) async fn wait(
    page: &PageDriver,
    wait: &Wait<'_>,
    step: Step,
    bounds: check::WaitBounds,
    clock: &Clock,
) -> Result<Waited, CallError> {
    let mut budget = wait
        .window
        .as_ref()
        .map(|w| ActionBudget::new(*clock, w.left(), w.progress.as_ref()));
    let mut last = Seen::Waiting {
        step,
        observed: "the frame was not checked yet".to_owned(),
        matches: Vec::new(),
    };
    let cdp = CdpPage::of(page);
    let checking = wait.owner.reads().await?.counting(Row::ActionCheckCommands);
    let strict = step != Step::Count;
    let sync_closed = !locator::is_pure_xpath(wait.locator);
    let mut shadow_probed = false;
    let mut answered = false;

    loop {
        if budget.as_mut().is_some_and(|b| b.remaining().is_zero()) {
            return Err(wait_deadline_error(wait, last));
        }
        let sync_mode = SyncMode::from_probed(shadow_probed);
        let Some(resolved) = run_with_budget(
            &mut budget,
            resolve(
                &cdp,
                &checking,
                wait.locator.frames,
                wait.test_id_attribute,
                wait.operation,
                strict,
                sync_mode,
            ),
        )
        .await
        else {
            return Err(wait_deadline_error(wait, last));
        };
        let seen = match resolved? {
            FrameTargets::Invalid { selector, message } => {
                return Err(locator::unparsed(selector.as_deref(), &message));
            }
            FrameTargets::Ambiguous(matches) => Seen::Waiting {
                step: Step::Unique,
                observed: format!("{} frames match", matches.len()),
                matches,
            },
            FrameTargets::Empty(observed) => match step {
                Step::Count => {
                    let in_bounds = bounds.min.is_none_or(|min| min == 0);
                    if in_bounds {
                        Seen::Ready { count: Some(0) }
                    } else {
                        Seen::Waiting {
                            step: Step::Count,
                            observed: "0 elements match".to_owned(),
                            matches: Vec::new(),
                        }
                    }
                }
                Step::Hidden | Step::Detached => Seen::Ready { count: None },
                _ => Seen::waiting(Step::Attached, observed),
            },
            FrameTargets::Frames(frames) if step == Step::Count => {
                let Some(matched) = run_with_budget(
                    &mut budget,
                    matching_frames(
                        &cdp,
                        &checking,
                        &frames,
                        wait.locator,
                        wait.test_id_attribute,
                        wait.operation,
                        sync_mode,
                    ),
                )
                .await
                else {
                    return Err(wait_deadline_error(wait, last));
                };
                let matched = matched?;
                answered = true;
                let total: u64 = matched.iter().map(|(_, count)| *count).sum();
                let in_bounds = bounds.min.is_none_or(|min| total >= min)
                    && bounds.max.is_none_or(|max| total <= max);
                if in_bounds {
                    Seen::Ready { count: Some(total) }
                } else {
                    Seen::Waiting {
                        step: Step::Count,
                        observed: format!("{total} elements match"),
                        matches: Vec::new(),
                    }
                }
            }
            FrameTargets::Frames(frames) if step == Step::Detached => {
                let mut waiting_seen = None;
                for frame in &frames {
                    let recheck = FrameWaitRecheck {
                        cdp: &cdp,
                        checking: &checking,
                        frame,
                        wait,
                        step,
                        bounds,
                        sync_closed,
                    };
                    match probe_frame_wait_once(
                        &recheck,
                        sync_mode,
                        Duration::ZERO,
                        &mut answered,
                        &mut budget,
                    )
                    .await?
                    {
                        FrameWaitProbe::Seen(Seen::Invalid { selector, message }) => {
                            return Err(locator::unparsed(selector.as_deref(), &message));
                        }
                        FrameWaitProbe::Seen(waiting @ Seen::Waiting { .. }) => {
                            waiting_seen = Some(waiting);
                            break;
                        }
                        FrameWaitProbe::Seen(_) | FrameWaitProbe::FrameGone => {}
                        FrameWaitProbe::TimedOut(s) => {
                            let seen = match s {
                                Some(s) => timeout_seen(last, s),
                                None => last,
                            };
                            return Err(wait_deadline_error(wait, seen));
                        }
                    }
                }
                waiting_seen.unwrap_or(Seen::Ready { count: None })
            }
            FrameTargets::Frames(frames) if frames.len() == 1 => {
                let frame = &frames[0];
                let remaining = budget.as_mut().map(ActionBudget::remaining);
                if remaining.is_some_and(|r| r.is_zero()) {
                    return Err(wait_deadline_error(wait, last));
                }
                let slice = if step == Step::Hidden {
                    Duration::ZERO
                } else {
                    wait_poll_slice(remaining, SLICE, answered)
                };
                let recheck = FrameWaitRecheck {
                    cdp: &cdp,
                    checking: &checking,
                    frame,
                    wait,
                    step,
                    bounds,
                    sync_closed,
                };
                match probe_frame_wait_once(&recheck, sync_mode, slice, &mut answered, &mut budget)
                    .await?
                {
                    FrameWaitProbe::Seen(s) => s,
                    FrameWaitProbe::FrameGone if step == Step::Hidden => {
                        Seen::Ready { count: None }
                    }
                    FrameWaitProbe::FrameGone => {
                        Seen::waiting(Step::Attached, "frame document is loading")
                    }
                    FrameWaitProbe::TimedOut(s) => {
                        let seen = match s {
                            Some(s) => timeout_seen(last, s),
                            None => last,
                        };
                        return Err(wait_deadline_error(wait, seen));
                    }
                }
            }
            FrameTargets::Frames(frames) => {
                let Some(matched) = run_with_budget(
                    &mut budget,
                    matching_frames(
                        &cdp,
                        &checking,
                        &frames,
                        wait.locator,
                        wait.test_id_attribute,
                        wait.operation,
                        sync_mode,
                    ),
                )
                .await
                else {
                    return Err(wait_deadline_error(wait, last));
                };
                let matched = matched?;
                answered = true;
                let total: u64 = matched.iter().map(|(_, count)| *count).sum();
                if total == 0 {
                    if step == Step::Hidden {
                        Seen::Ready { count: None }
                    } else {
                        Seen::waiting(Step::Attached, "no element matches in any frame")
                    }
                } else if total > 1 {
                    let matching_list: Vec<ChildFrameTarget> =
                        matched.into_iter().map(|(frame, _)| frame).collect();
                    let Some(descriptions) = run_with_budget(
                        &mut budget,
                        describe_across(
                            &checking,
                            &matching_list,
                            wait.locator,
                            wait.test_id_attribute,
                            wait.operation,
                        ),
                    )
                    .await
                    else {
                        return Err(wait_deadline_error(wait, last));
                    };
                    Seen::Waiting {
                        step: Step::Unique,
                        observed: format!("{total} elements match"),
                        matches: descriptions?,
                    }
                } else {
                    let frame = &matched[0].0;
                    let recheck = FrameWaitRecheck {
                        cdp: &cdp,
                        checking: &checking,
                        frame,
                        wait,
                        step,
                        bounds,
                        sync_closed,
                    };
                    match probe_frame_wait_once(
                        &recheck,
                        SyncMode::Cached,
                        Duration::ZERO,
                        &mut answered,
                        &mut budget,
                    )
                    .await?
                    {
                        FrameWaitProbe::Seen(s) => s,
                        FrameWaitProbe::FrameGone if step == Step::Hidden => {
                            Seen::Ready { count: None }
                        }
                        FrameWaitProbe::FrameGone => {
                            Seen::waiting(Step::Attached, "frame document went")
                        }
                        FrameWaitProbe::TimedOut(s) => {
                            let seen = match s {
                                Some(s) => timeout_seen(last, s),
                                None => last,
                            };
                            return Err(wait_deadline_error(wait, seen));
                        }
                    }
                }
            }
        };

        match seen {
            Seen::Ready { count } => {
                return match (wait.awaited, count) {
                    (Awaited::State(_), _) => Ok(Waited::State),
                    (Awaited::Count(_), Some(count)) => Ok(Waited::Count(count)),
                    (Awaited::Count(_), None) => Err(CallError::protocol(
                        goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
                        "the guard's script answered ready to a count wait, with no count",
                    )),
                };
            }
            Seen::Invalid { selector, message } => {
                return Err(locator::unparsed(selector.as_deref(), &message));
            }
            waiting @ Seen::Waiting { .. } => {
                last = waiting;
                shadow_probed = true;
                let pause = budget
                    .as_mut()
                    .map_or(RECHECK, |b| b.remaining().min(RECHECK));
                if pause.is_zero()
                    || run_with_budget(&mut budget, clock.sleep(pause))
                        .await
                        .is_none()
                {
                    return Err(wait_deadline_error(wait, last));
                }
            }
            other => return Err(mismatched(&other)),
        }
    }
}

/// Computes the wheel-scroll anchor in main-viewport CSS pixels over a child
/// frame's visible region.
pub(in crate::guard) fn visible_frame_center(
    (ox, oy): (f64, f64),
    (fw, fh): (f64, f64),
    main_viewport: Option<(f64, f64)>,
) -> (f64, f64) {
    let Some((mw, mh)) = main_viewport else {
        return (ox + fw / 2.0, oy + fh / 2.0);
    };
    let left = ox.clamp(0.0, mw);
    let right = (ox + fw).clamp(0.0, mw);
    let top = oy.clamp(0.0, mh);
    let bottom = (oy + fh).clamp(0.0, mh);
    let ax = if right > left {
        f64::midpoint(left, right)
    } else {
        (ox + fw / 2.0).clamp(0.0, (mw - 1.0).max(0.0))
    };
    let ay = if bottom > top {
        f64::midpoint(top, bottom)
    } else {
        (oy + fh / 2.0).clamp(0.0, (mh - 1.0).max(0.0))
    };
    (ax, ay)
}

#[cfg(test)]
mod tests {
    use super::visible_frame_center;

    #[test]
    fn visible_frame_center_translates_and_clamps_to_main_viewport() {
        // Fully visible iframe at (400, 300) of size 300x200 inside 1280x720.
        assert_eq!(
            visible_frame_center((400.0, 300.0), (300.0, 200.0), Some((1280.0, 720.0))),
            (550.0, 400.0)
        );
        // Iframe extending past the bottom-right edge of a 1000x600 viewport:
        // visible intersection is [800..1000] x [500..600], center (900, 550).
        assert_eq!(
            visible_frame_center((800.0, 500.0), (400.0, 300.0), Some((1000.0, 600.0))),
            (900.0, 550.0)
        );
        // Without main viewport metrics, falls back to offset + half frame size.
        assert_eq!(
            visible_frame_center((120.0, 80.0), (200.0, 100.0), None),
            (220.0, 130.0)
        );
    }
}
