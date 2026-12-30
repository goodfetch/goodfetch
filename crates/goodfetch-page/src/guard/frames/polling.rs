//! Frame-scoped guard action checking and wait polling across same-origin and
//! out-of-process frames (ADR 0085; ticket #3285).

use std::time::Duration;

use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use serde::Serialize;

use super::{FrameTargets, describe_across, matching_frames, resolve};
use crate::cdp::driver::PageDriver;
use crate::cdp::{CdpPage, ChildFrameTarget, SyncMode};
use crate::errors::Unanswered;
use crate::guard::check::{self, CALL_CHECK, CheckExtras, GUARD_BUNDLE, Seen, Step, Target};
use crate::guard::{
    ActionBudget, Awaited, CALL_DISARM, CHECK_GRACE, CheckOutcome, CheckTiming, DisarmOutcome,
    DispatchTracker, RECHECK, SLICE, Wait, Waited, Window, is_pre_mutation_seen, mismatched,
    no_value, sleep_window, wait_deadline_error,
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
}

/// Mutable per-attempt state threaded across frame-scoped action polls.
pub(in crate::guard) struct FrameCheckState<'a, 'b> {
    pub(in crate::guard) answered: &'a mut bool,
    pub(in crate::guard) isolated_probed: &'a mut bool,
    pub(in crate::guard) tracker: &'a mut DispatchTracker<'b>,
}

/// Runs one check of a frame-scoped action (`!locator.frames.is_empty()`) for
/// `guard::attempt` or `guard::drag`, resolving the frame chain, translating
/// pointer coordinates to main-viewport space, and focusing `turn` onto the
/// target frame.
#[expect(
    clippy::too_many_lines,
    reason = "handles single-frame check, closed-shadow retry, coordinate translation, and multi-frame Any uniqueness"
)]
pub(in crate::guard) async fn check_action<A: Serialize + Sync>(
    page: &PageDriver,
    turn: &mut Turn,
    ctx: FrameCheckContext<'_>,
    argument: &A,
    budget: &mut ActionBudget,
    timing: CheckTiming<'_>,
    state: FrameCheckState<'_, '_>,
) -> Result<CheckOutcome, CallError> {
    let CheckTiming {
        clock,
        progress,
        remaining,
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
            return Ok(CheckOutcome::Seen(Seen::Invalid { selector, message }));
        }
        FrameTargets::Ambiguous(matches) => {
            *state.answered = true;
            let _ = budget
                .run_before_deadline(sleep_window(clock, progress, RECHECK.min(remaining)))
                .await;
            return Ok(CheckOutcome::Seen(Seen::Waiting {
                step: Step::Unique,
                observed: format!("{} frames match", matches.len()),
                matches,
            }));
        }
        FrameTargets::Empty(observed) => {
            *state.answered = true;
            *state.isolated_probed = true;
            let _ = budget
                .run_before_deadline(sleep_window(clock, progress, RECHECK.min(remaining)))
                .await;
            return Ok(CheckOutcome::Seen(Seen::waiting(Step::Attached, observed)));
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
                let _ = budget
                    .run_before_deadline(sleep_window(clock, progress, RECHECK.min(remaining)))
                    .await;
                return Ok(CheckOutcome::Seen(Seen::waiting(
                    Step::Attached,
                    "no element matches in any frame",
                )));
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
                let _ = budget
                    .run_before_deadline(sleep_window(clock, progress, RECHECK.min(remaining)))
                    .await;
                return Ok(CheckOutcome::Seen(Seen::Waiting {
                    step: Step::Unique,
                    observed: format!("{total} elements match"),
                    matches: descriptions,
                }));
            }
            matched
                .into_iter()
                .next()
                .expect("invariant: total > 0 implies at least one matching frame")
                .0
        }
    };

    if ctx.mutates_in_check {
        state.tracker.mark_tentative();
    }
    let check_result = if *state.answered {
        let grace = remaining.saturating_add(CHECK_GRACE);
        tokio::select! {
            biased;
            res = budget.track(turn.check_in_frame::<_, Seen>(
                (&target.session, &target.frame_id),
                &GUARD_BUNDLE,
                CALL_CHECK,
                argument,
            )) => Some(res),
            () = sleep_window(clock, progress, grace) => None,
        }
    } else {
        Some(
            budget
                .track(turn.check_in_frame::<_, Seen>(
                    (&target.session, &target.frame_id),
                    &GUARD_BUNDLE,
                    CALL_CHECK,
                    argument,
                ))
                .await,
        )
    };
    let Some(check_result) = check_result else {
        if ctx.mutates_in_check {
            state.tracker.mark_irrevocable();
        }
        return Ok(CheckOutcome::TimedOut);
    };
    let (mut frame_ctx, mut seen) = match check_result {
        Ok(Some((frame_ctx, seen))) => {
            *state.answered = true;
            if ctx.mutates_in_check && is_pre_mutation_seen(&seen) {
                state.tracker.clear_tentative();
            }
            (frame_ctx, seen)
        }
        Ok(None) => {
            if ctx.mutates_in_check {
                state.tracker.mark_irrevocable();
            }
            return Err(no_value());
        }
        Err(Unanswered::WorldGone) => {
            if ctx.mutates_in_check {
                state.tracker.mark_irrevocable();
            }
            let _ = budget
                .run_before_deadline(sleep_window(clock, progress, RECHECK.min(remaining)))
                .await;
            return Ok(CheckOutcome::WorldGone);
        }
        Err(Unanswered::Failed(error)) => {
            if ctx.mutates_in_check {
                state.tracker.mark_irrevocable();
            }
            return Err(error);
        }
    };

    // Closed shadow root fallback inside this specific target frame only.
    if matches!(
        seen,
        Seen::Waiting {
            step: Step::Attached,
            ..
        }
    ) {
        let retry_mode = SyncMode::from_probed(*state.isolated_probed);
        *state.isolated_probed = true;
        let Some(synced) = budget
            .run_before_deadline(cdp.sync_closed_shadow_roots(
                &target.session,
                frame_ctx,
                retry_mode,
            ))
            .await
        else {
            return Ok(CheckOutcome::TimedOut);
        };
        if synced {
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
            let Some(retried_res) = budget
                .run_before_deadline(turn.check_in_frame::<_, Seen>(
                    (&target.session, &target.frame_id),
                    &GUARD_BUNDLE,
                    CALL_CHECK,
                    &probe_arg,
                ))
                .await
            else {
                if ctx.mutates_in_check {
                    state.tracker.mark_irrevocable();
                }
                return Ok(CheckOutcome::TimedOut);
            };
            match retried_res {
                Ok(Some((retried_ctx, retried))) => {
                    if ctx.mutates_in_check && is_pre_mutation_seen(&retried) {
                        state.tracker.clear_tentative();
                    }
                    frame_ctx = retried_ctx;
                    seen = retried;
                }
                Ok(None) | Err(Unanswered::WorldGone) => {
                    if ctx.mutates_in_check {
                        state.tracker.mark_irrevocable();
                    }
                }
                Err(Unanswered::Failed(error)) => {
                    if ctx.mutates_in_check {
                        state.tracker.mark_irrevocable();
                    }
                    return Err(error);
                }
            }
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
            let Some(offset) = budget
                .run_before_deadline(cdp.child_frame_offset(&target.owner_chain))
                .await
            else {
                turn.focus_child_frame(target.session, target.frame_id, frame_ctx);
                let _ = turn
                    .call_guard_no_args::<DisarmOutcome>(&GUARD_BUNDLE, CALL_DISARM, false)
                    .await;
                return Ok(CheckOutcome::TimedOut);
            };
            let Some((ox, oy)) = offset else {
                turn.focus_child_frame(target.session, target.frame_id, frame_ctx);
                let _ = turn
                    .call_guard_no_args::<DisarmOutcome>(&GUARD_BUNDLE, CALL_DISARM, false)
                    .await;
                let _ = budget
                    .run_before_deadline(sleep_window(clock, progress, RECHECK.min(remaining)))
                    .await;
                return Ok(CheckOutcome::Seen(Seen::waiting(
                    Step::Visible,
                    "the frame's owner element is not visible",
                )));
            };
            *x += ox;
            *y += oy;
            let Some(main_viewport) = budget.run_before_deadline(cdp.main_viewport_size()).await
            else {
                turn.focus_child_frame(target.session, target.frame_id, frame_ctx);
                let _ = turn
                    .call_guard_no_args::<DisarmOutcome>(&GUARD_BUNDLE, CALL_DISARM, false)
                    .await;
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
            let ((ox, oy), main_viewport) = match resolve_child_offset_and_viewport(
                &cdp,
                &target.owner_chain,
                budget,
                timing,
                false,
            )
            .await
            {
                Ok(resolved) => resolved,
                Err(wait) => return Ok(wait.into_outcome()),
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
        Seen::Focused {
            ref mut box_rect,
            ref mut boxes,
            ref mut viewport_width,
            ref mut viewport_height,
            ref mut password_boxes,
            ..
        } if box_rect.is_some() || !boxes.is_empty() || !password_boxes.is_empty() => {
            // Fail closed when child-frame offset or main visual viewport
            // cannot be resolved (B4): never leave iframe-local coordinates or
            // synthesize a corrupted viewport size (`+= ox` / `+= oy`).
            let ((ox, oy), main_viewport) = match resolve_child_offset_and_viewport(
                &cdp,
                &target.owner_chain,
                budget,
                timing,
                true,
            )
            .await
            {
                Ok(resolved) => resolved,
                Err(wait) => return Ok(wait.into_outcome()),
            };
            let (mw, mh) = main_viewport
                .expect("invariant: require_viewport=true guarantees main_viewport is Some");
            if let Some(rect) = box_rect.as_mut() {
                rect.x += ox;
                rect.y += oy;
            }
            for rect in boxes.iter_mut() {
                rect.x += ox;
                rect.y += oy;
            }
            for pw in password_boxes.iter_mut() {
                pw.x += ox;
                pw.y += oy;
            }
            *viewport_width = mw;
            *viewport_height = mh;
        }
        _ => {}
    }

    turn.focus_child_frame(target.session, target.frame_id, frame_ctx);
    Ok(CheckOutcome::Seen(seen))
}

/// Compact error outcome when child-frame offset or viewport resolution did
/// not complete yet.
#[derive(Clone, Copy)]
enum ChildOffsetWait {
    TimedOut,
    OwnerNotVisible,
    ViewportUnresolved,
}

impl ChildOffsetWait {
    fn into_outcome(self) -> CheckOutcome {
        match self {
            Self::TimedOut => CheckOutcome::TimedOut,
            Self::OwnerNotVisible => CheckOutcome::Seen(Seen::waiting(
                Step::Visible,
                "the frame's owner element is not visible",
            )),
            Self::ViewportUnresolved => CheckOutcome::Seen(Seen::waiting(
                Step::Visible,
                "the main viewport size could not be resolved",
            )),
        }
    }
}

/// Resolves a child frame's `(ox, oy)` viewport offset and optional main visual
/// viewport size within `budget`, failing closed when `require_viewport` is
/// set and either value cannot be obtained.
async fn resolve_child_offset_and_viewport(
    cdp: &CdpPage,
    owner_chain: &[(crate::cdp::TargetSession, String)],
    budget: &mut ActionBudget,
    timing: CheckTiming<'_>,
    require_viewport: bool,
) -> Result<((f64, f64), Option<(f64, f64)>), ChildOffsetWait> {
    let CheckTiming {
        clock,
        progress,
        remaining,
    } = timing;
    let Some(offset) = budget
        .run_before_deadline(cdp.child_frame_offset(owner_chain))
        .await
    else {
        return Err(ChildOffsetWait::TimedOut);
    };
    let Some((ox, oy)) = offset else {
        let _ = budget
            .run_before_deadline(sleep_window(clock, progress, RECHECK.min(remaining)))
            .await;
        return Err(ChildOffsetWait::OwnerNotVisible);
    };
    let Some(main_viewport) = budget.run_before_deadline(cdp.main_viewport_size()).await else {
        return Err(ChildOffsetWait::TimedOut);
    };
    if require_viewport && main_viewport.is_none() {
        let _ = budget
            .run_before_deadline(sleep_window(clock, progress, RECHECK.min(remaining)))
            .await;
        return Err(ChildOffsetWait::ViewportUnresolved);
    }
    Ok(((ox, oy), main_viewport))
}

/// Frame-scoped implementation of `guard::wait` (`locator.wait_for` and
/// `locator.wait_for_count`) when `!wait.locator.frames.is_empty()`.
#[expect(
    clippy::too_many_lines,
    reason = "handles Count, Hidden/Detached, and Attached/Visible wait loops across resolved frames"
)]
pub(in crate::guard) async fn wait(
    page: &PageDriver,
    wait: &Wait<'_>,
    step: Step,
    bounds: check::WaitBounds,
    clock: &Clock,
) -> Result<Waited, CallError> {
    let window_left = wait.window.as_ref().map(Window::left);
    let window_progress = wait.window.as_ref().and_then(|w| w.progress.clone());
    let mut expired = std::pin::pin!(async {
        match window_left {
            Some(left) => sleep_window(clock, window_progress.as_ref(), left).await,
            None => std::future::pending::<()>().await,
        }
    });
    let mut last = Seen::Waiting {
        step,
        observed: "the frame was not checked yet".to_owned(),
        matches: Vec::new(),
    };
    let cdp = CdpPage::of(page);
    let checking = wait.owner.reads().await?.counting(Row::ActionCheckCommands);
    let slice = window_left.map_or(SLICE, |left| left.min(SLICE));
    let strict = step != Step::Count;
    let mut shadow_probed = false;

    loop {
        if window_left.is_some_and(|left| left.is_zero()) {
            return Err(wait_deadline_error(wait, last));
        }
        let sync_mode = SyncMode::from_probed(shadow_probed);
        let resolved = tokio::select! {
            biased;
            res = resolve(&cdp, &checking, wait.locator.frames, wait.test_id_attribute, wait.operation, strict, sync_mode) => res?,
            () = &mut expired => return Err(wait_deadline_error(wait, last)),
        };

        let seen = match resolved {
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
                let matched = tokio::select! {
                    biased;
                    res = matching_frames(&cdp, &checking, &frames, wait.locator, wait.test_id_attribute, wait.operation, sync_mode) => res?,
                    () = &mut expired => return Err(wait_deadline_error(wait, last)),
                };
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
                let arg = check::wait_argument(
                    check::LocatorQueryRef {
                        selector: wait.locator.selector,
                        by: wait.locator.by,
                        steps: wait.locator.steps,
                    },
                    step.as_str(),
                    bounds,
                    Duration::ZERO,
                    wait.test_id_attribute,
                );
                let mut waiting_seen = None;
                for frame in &frames {
                    let check_res = tokio::select! {
                        biased;
                        res = checking.call_guard_in_frame::<_, Seen>(
                            (&frame.session, &frame.frame_id),
                            &GUARD_BUNDLE,
                            CALL_CHECK,
                            &arg,
                            wait.operation,
                        ) => res?,
                        () = &mut expired => return Err(wait_deadline_error(wait, last)),
                    };
                    if let Some((ctx, mut s)) = check_res {
                        if matches!(s, Seen::Ready { .. }) {
                            let synced = tokio::select! {
                                biased;
                                synced = cdp.sync_closed_shadow_roots(&frame.session, ctx, sync_mode) => synced,
                                () = &mut expired => return Err(wait_deadline_error(wait, last)),
                            };
                            if synced {
                                let retried = tokio::select! {
                                    biased;
                                    res = checking.call_guard_in_frame::<_, Seen>(
                                        (&frame.session, &frame.frame_id),
                                        &GUARD_BUNDLE,
                                        CALL_CHECK,
                                        &arg,
                                        wait.operation,
                                    ) => res?,
                                    () = &mut expired => return Err(wait_deadline_error(wait, last)),
                                };
                                if let Some((_, retried)) = retried {
                                    s = retried;
                                }
                            }
                        }
                        match s {
                            Seen::Invalid { selector, message } => {
                                return Err(locator::unparsed(selector.as_deref(), &message));
                            }
                            waiting @ Seen::Waiting { .. } => {
                                waiting_seen = Some(waiting);
                                break;
                            }
                            _ => {}
                        }
                    }
                }
                waiting_seen.unwrap_or(Seen::Ready { count: None })
            }
            FrameTargets::Frames(frames) if frames.len() == 1 => {
                let frame = &frames[0];
                let arg = check::wait_argument(
                    check::LocatorQueryRef {
                        selector: wait.locator.selector,
                        by: wait.locator.by,
                        steps: wait.locator.steps,
                    },
                    step.as_str(),
                    bounds,
                    if step == Step::Hidden {
                        Duration::ZERO
                    } else {
                        slice
                    },
                    wait.test_id_attribute,
                );
                let checked = tokio::select! {
                    biased;
                    res = checking.call_guard_in_frame::<_, Seen>(
                        (&frame.session, &frame.frame_id),
                        &GUARD_BUNDLE,
                        CALL_CHECK,
                        &arg,
                        wait.operation,
                    ) => res?,
                    () = &mut expired => return Err(wait_deadline_error(wait, last)),
                };
                match checked {
                    Some((ctx, mut s)) => {
                        let needs_shadow_sync = if step == Step::Hidden {
                            matches!(s, Seen::Ready { .. })
                        } else {
                            matches!(
                                s,
                                Seen::Waiting {
                                    step: Step::Attached,
                                    ..
                                }
                            )
                        };
                        if needs_shadow_sync {
                            let synced = tokio::select! {
                                biased;
                                synced = cdp.sync_closed_shadow_roots(&frame.session, ctx, sync_mode) => synced,
                                () = &mut expired => return Err(wait_deadline_error(wait, last)),
                            };
                            if synced {
                                let probe = check::wait_argument(
                                    check::LocatorQueryRef {
                                        selector: wait.locator.selector,
                                        by: wait.locator.by,
                                        steps: wait.locator.steps,
                                    },
                                    step.as_str(),
                                    bounds,
                                    Duration::ZERO,
                                    wait.test_id_attribute,
                                );
                                let retried = tokio::select! {
                                    biased;
                                    res = checking.call_guard_in_frame::<_, Seen>(
                                        (&frame.session, &frame.frame_id),
                                        &GUARD_BUNDLE,
                                        CALL_CHECK,
                                        &probe,
                                        wait.operation,
                                    ) => res?,
                                    () = &mut expired => return Err(wait_deadline_error(wait, last)),
                                };
                                if let Some((_, retried)) = retried {
                                    s = retried;
                                }
                            }
                        }
                        s
                    }
                    None if step == Step::Hidden => Seen::Ready { count: None },
                    None => Seen::waiting(Step::Attached, "frame document is loading"),
                }
            }
            FrameTargets::Frames(frames) => {
                let matched = tokio::select! {
                    biased;
                    res = matching_frames(&cdp, &checking, &frames, wait.locator, wait.test_id_attribute, wait.operation, sync_mode) => res?,
                    () = &mut expired => return Err(wait_deadline_error(wait, last)),
                };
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
                    let descriptions = tokio::select! {
                        biased;
                        res = describe_across(
                            &checking,
                            &matching_list,
                            wait.locator,
                            wait.test_id_attribute,
                            wait.operation,
                        ) => res?,
                        () = &mut expired => return Err(wait_deadline_error(wait, last)),
                    };
                    Seen::Waiting {
                        step: Step::Unique,
                        observed: format!("{total} elements match"),
                        matches: descriptions,
                    }
                } else {
                    let frame = &matched[0].0;
                    let arg = check::wait_argument(
                        check::LocatorQueryRef {
                            selector: wait.locator.selector,
                            by: wait.locator.by,
                            steps: wait.locator.steps,
                        },
                        step.as_str(),
                        bounds,
                        Duration::ZERO,
                        wait.test_id_attribute,
                    );
                    let checked = tokio::select! {
                        biased;
                        res = checking.call_guard_in_frame::<_, Seen>(
                            (&frame.session, &frame.frame_id),
                            &GUARD_BUNDLE,
                            CALL_CHECK,
                            &arg,
                            wait.operation,
                        ) => res?,
                        () = &mut expired => return Err(wait_deadline_error(wait, last)),
                    };
                    match checked {
                        Some((_, s)) => s,
                        None if step == Step::Hidden => Seen::Ready { count: None },
                        None => Seen::waiting(Step::Attached, "frame document went"),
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
                tokio::select! {
                    biased;
                    () = clock.sleep(slice.min(RECHECK)) => {}
                    () = &mut expired => return Err(wait_deadline_error(wait, last)),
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
