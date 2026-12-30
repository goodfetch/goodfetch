//! Drag-and-drop through the guard (`locator.drag_to`, ADR 0085): checks source
//! actionability, moves and holds the left mouse button down on the source,
//! checks target actionability, drags across stepped pointer moves to the
//! target, and releases — always releasing the button if anything fails in
//! between.

use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_protocol::page::Locator;

use super::check::{self, CheckExtras, DRAG_SOURCE_EVENTS, Seen, Step, Target};
use super::{
    Acted, ActionBudget, Asked, CheckOutcome, CheckTiming, DisarmOutcome, DispatchTracker,
    HeldPointer, PendingDisarm, PendingSettle, Request, ResolvedOutcome, SLICE, asked_of,
    at_deadline, check_once, check_slice, deadline_error, landed, lift_hiding, lift_hiding_for,
    mismatched, post_dispatch_error, resolve_landed, settled, uncertain_at, uncertain_error,
    yield_if_routed,
};
use crate::cdp::CdpPage;
use crate::cdp::driver::PageDriver;
use crate::errors::Call;
use crate::human_input::Point;
use crate::locator::{self, LocatorRef};
use crate::page_reads::Turn;

/// How many intermediate `pointermove` steps `drag_to` interpolates between
/// source and target, ensuring pages that verify pointer movement during drag
/// observe smooth motion.
const DRAG_STEPS: u32 = 5;

/// Executes `locator.drag_to` from `request.locator` onto `target` inside the
/// guard's already-granted `turn`, sharing `budget`.
#[expect(
    clippy::too_many_lines,
    reason = "two-phase drag state machine (source check/down, target check/move/up) with guaranteed pointer release"
)]
pub(super) async fn run(
    page: &PageDriver,
    request: &Request<'_>,
    target: &Locator,
    mut turn: Turn,
    budget: &mut ActionBudget,
    clock: &Clock,
    tracker: &mut DispatchTracker<'_>,
) -> Result<(Acted, Option<PendingSettle>), CallError> {
    let progress = request.window.progress.clone();
    let call = Call::Action {
        operation: request.operation,
    };
    let cdp = CdpPage::of(page);

    // Phase 1: wait for source to be ready and press left button down on it.
    let start_doc_gen = request.owner.document_generation();
    let mut routed = request.owner.routed_requests();
    let mut should_yield = false;
    let mut last_source = Seen::waiting(Step::Attached, "the drag source was not checked yet");
    let mut answered_source = false;
    let mut isolated_probed_source = false;
    let (sx, sy, mut held, source_state_changed, source_in_child_frame) = loop {
        if should_yield {
            turn = yield_if_routed(
                request,
                turn,
                &mut routed,
                budget,
                &mut last_source,
                tracker,
            )
            .await?;
        }
        should_yield = true;
        if budget
            .run_before_deadline(turn.lend_pointer())
            .await
            .is_none()
        {
            return Err(deadline_error(request, last_source, budget.spent()));
        }
        let remaining = budget.remaining();
        if remaining.is_zero() {
            return Err(deadline_error(request, last_source, budget.spent()));
        }
        let slice = remaining.min(check_slice(&routed));
        let extras = CheckExtras {
            force: request.force,
            events: &DRAG_SOURCE_EVENTS,
            ..CheckExtras::default()
        };
        let argument = check::argument(
            Target::Locator(
                request.locator.selector,
                request.locator.by,
                request.locator.steps,
            ),
            "drag_source",
            slice,
            false,
            request.test_id_attribute,
            extras,
        );
        let outcome = if request.locator.frames.is_empty() {
            check_once(
                &mut turn,
                &argument,
                budget,
                CheckTiming {
                    clock,
                    progress: progress.as_ref(),
                    remaining,
                },
                &mut answered_source,
            )
            .await?
        } else {
            super::frames::check_action(
                page,
                &mut turn,
                super::frames::FrameCheckContext {
                    locator: request.locator,
                    operation: request.operation,
                    test_id_attribute: request.test_id_attribute,
                    kind: "drag_source",
                    human_scroll: false,
                    mutates_in_check: false,
                    extras,
                },
                &argument,
                budget,
                CheckTiming {
                    clock,
                    progress: progress.as_ref(),
                    remaining,
                },
                super::frames::FrameCheckState {
                    answered: &mut answered_source,
                    isolated_probed: &mut isolated_probed_source,
                    tracker,
                },
            )
            .await?
        };
        let seen = match outcome {
            CheckOutcome::Seen(seen) => seen,
            CheckOutcome::WorldGone => continue,
            CheckOutcome::TimedOut => {
                return Err(deadline_error(request, last_source, budget.spent()));
            }
        };
        match seen {
            Seen::Armed { x, y, forced, .. } => {
                request.sent.mark(request.operation).await?;
                if forced {
                    tracker.mark_irrevocable();
                } else {
                    tracker.mark_tentative();
                }
                let mut watch = page.watch_gesture();
                if let Err(error) = budget
                    .track(Box::pin(watch.during(cdp.pointer_move_to(x, y, &call))))
                    .await
                {
                    return Err(post_dispatch_error(
                        error,
                        asked_of(request),
                        budget.spent() + request.window.spent,
                    ));
                }
                let mut held = HeldPointer::arm(cdp.clone(), Point { x, y });
                let down = budget
                    .track(Box::pin(watch.during(cdp.pointer_down(x, y, &call))))
                    .await;
                if let Err(error) = down {
                    if cdp.pointer_up(x, y, &call).await.is_ok() {
                        held.disarm();
                    }
                    return Err(post_dispatch_error(
                        error,
                        asked_of(request),
                        budget.spent() + request.window.spent,
                    ));
                }
                let landed_res = if forced {
                    Ok((
                        DisarmOutcome::Landed {
                            state_changed: false,
                        },
                        None,
                    ))
                } else {
                    match budget
                        .track(Box::pin(watch.during_epilogue(landed(&mut turn))))
                        .await
                    {
                        Some(res) => res.map(|outcome| (outcome, None)),
                        None => Ok((
                            DisarmOutcome::Missing,
                            turn.active_guard_target()
                                .map(|target| PendingDisarm::new(page.clone(), target)),
                        )),
                    }
                };
                match landed_res {
                    Ok((landed_state, mut pending_disarm)) => {
                        let source_missing = matches!(landed_state, DisarmOutcome::Missing);
                        match resolve_landed(landed_state, &watch) {
                            Ok(ResolvedOutcome::Landed { state_changed }) => {
                                tracker.mark_irrevocable();
                                // Drop `pending_disarm` (if `during_epilogue` yielded early on a
                                // cross-doc navigation) so `hook.active` is disarmed best-effort.
                                drop(pending_disarm);
                                break (
                                    x,
                                    y,
                                    held,
                                    state_changed || source_missing || watch.has_navigated(),
                                    turn.is_child_frame(),
                                );
                            }
                            Ok(ResolvedOutcome::Suppressed(observed)) => {
                                if cdp.pointer_up(x, y, &call).await.is_ok() {
                                    held.disarm();
                                }
                                tracker.clear_tentative();
                                last_source = Seen::waiting(Step::ReceivesEvents, observed);
                            }
                            Ok(ResolvedOutcome::Uncertain(observed)) => {
                                if cdp.pointer_up(x, y, &call).await.is_ok() {
                                    held.disarm();
                                }
                                return Err(uncertain_error(request, observed, budget.spent()));
                            }
                            Err(error) => {
                                if error.code() == goodfetch_protocol::page::PAGE_CRASHED.name
                                    && let Some(disarm) = pending_disarm.as_mut()
                                {
                                    disarm.forget();
                                }
                                if cdp.pointer_up(x, y, &call).await.is_ok() {
                                    held.disarm();
                                }
                                return Err(post_dispatch_error(
                                    error,
                                    asked_of(request),
                                    budget.spent() + request.window.spent,
                                ));
                            }
                        }
                    }
                    Err(error) => {
                        if cdp.pointer_up(x, y, &call).await.is_ok() {
                            held.disarm();
                        }
                        return Err(post_dispatch_error(
                            error,
                            asked_of(request),
                            budget.spent() + request.window.spent,
                        ));
                    }
                }
            }
            Seen::Invalid { selector, message } => {
                return Err(locator::unparsed(selector.as_deref(), &message));
            }
            Seen::Waiting {
                step: Step::Visible,
                ..
            } => {
                last_source = seen;
                if budget.remaining().is_zero() {
                    return Err(deadline_error(request, last_source, budget.spent()));
                }
                budget.track(lift_hiding(request, &mut turn)).await?;
            }
            waiting @ Seen::Waiting { .. } => {
                last_source = waiting;
                if budget.remaining().is_zero() {
                    return Err(deadline_error(request, last_source, budget.spent()));
                }
            }
            other => return Err(mismatched(&other)),
        }
    };

    // Phase 2: while left button is held (guarded by `held`), wait for target,
    // drag across steps, and release. On any failure or drop before `pointer_up`
    // succeeds, release at the last acknowledged pointer position.
    let target_ref = LocatorRef::of(target);
    let target_result = async {
        let mut last_target = Seen::waiting(Step::Attached, "the drag target was not checked yet");
        let mut answered_target = false;
        let mut isolated_probed_target = false;
        let mut phase2_world_gone = false;
        let (tx, ty) = loop {
            let remaining = budget.remaining();
            if remaining.is_zero() {
                return Err(target_deadline(request, target_ref, last_target, budget));
            }
            let slice = remaining.min(SLICE);
            let target_extras = CheckExtras {
                force: request.force,
                ..CheckExtras::default()
            };
            let argument = check::argument(
                Target::Locator(target_ref.selector, target_ref.by, target_ref.steps),
                "drag_target",
                slice,
                false,
                request.test_id_attribute,
                target_extras,
            );
            let outcome = if target_ref.frames.is_empty() {
                check_once(
                    &mut turn,
                    &argument,
                    budget,
                    CheckTiming {
                        clock,
                        progress: progress.as_ref(),
                        remaining,
                    },
                    &mut answered_target,
                )
                .await?
            } else {
                super::frames::check_action(
                    page,
                    &mut turn,
                    super::frames::FrameCheckContext {
                        locator: target_ref,
                        operation: request.operation,
                        test_id_attribute: request.test_id_attribute,
                        kind: "drag_target",
                        human_scroll: false,
                        mutates_in_check: false,
                        extras: target_extras,
                    },
                    &argument,
                    budget,
                    CheckTiming {
                        clock,
                        progress: progress.as_ref(),
                        remaining,
                    },
                    super::frames::FrameCheckState {
                        answered: &mut answered_target,
                        isolated_probed: &mut isolated_probed_target,
                        tracker,
                    },
                )
                .await?
            };
            let seen = match outcome {
                CheckOutcome::Seen(seen) => seen,
                CheckOutcome::WorldGone => {
                    phase2_world_gone = true;
                    continue;
                }
                CheckOutcome::TimedOut => {
                    return Err(target_deadline(request, target_ref, last_target, budget));
                }
            };
            match seen {
                Seen::Armed { x, y, .. } => break (x, y),
                Seen::Invalid { selector, message } => {
                    return Err(locator::unparsed(selector.as_deref(), &message));
                }
                Seen::Waiting {
                    step: Step::Visible,
                    ..
                } => {
                    last_target = seen;
                    if budget.remaining().is_zero() {
                        return Err(target_deadline(request, target_ref, last_target, budget));
                    }
                    budget
                        .track(lift_hiding_for(request, target_ref, &mut turn))
                        .await?;
                }
                waiting @ Seen::Waiting { .. } => {
                    last_target = waiting;
                    if budget.remaining().is_zero() {
                        return Err(target_deadline(request, target_ref, last_target, budget));
                    }
                }
                other => return Err(mismatched(&other)),
            }
        };

        let drop_in_child_frame = turn.is_child_frame();
        let drop_target = turn.active_guard_target().map(Box::new);
        let mut watch = page.watch_gesture();
        Box::pin(watch.during(async {
            for (mx, my) in crate::cdp::pointer_moves((sx, sy), (tx, ty), DRAG_STEPS) {
                cdp.pointer_drag_to(mx, my, &call).await?;
                held.move_to(Point { x: mx, y: my });
            }
            cdp.pointer_up(tx, ty, &call).await?;
            held.disarm();
            Ok::<_, CallError>(())
        }))
        .await?;
        let (drop_state_changed, drop_checked) =
            match Box::pin(watch.during_epilogue(settled(&mut turn))).await {
                Some(res) => (res?, true),
                None => (false, false),
            };
        Ok((
            watch,
            drop_state_changed,
            drop_checked,
            phase2_world_gone,
            drop_in_child_frame,
            drop_target,
        ))
    }
    .await;

    match target_result {
        Ok((
            watch,
            drop_state_changed,
            drop_checked,
            phase2_world_gone,
            drop_in_child_frame,
            drop_target,
        )) => {
            drop(turn);
            Ok((
                Acted {
                    pool_state: super::PoolStateEffect::from_inline(
                        source_state_changed
                            || drop_state_changed
                            || phase2_world_gone
                            || request.owner.document_generation() != start_doc_gen,
                        drop_checked,
                        source_in_child_frame || drop_in_child_frame,
                        drop_target,
                    ),
                    ..Acted::default()
                },
                Some(PendingSettle {
                    watch: Box::new(watch),
                    disarm: None,
                }),
            ))
        }
        Err(error) => {
            if held.is_armed() {
                let at = held.position();
                if cdp.pointer_up(at.x, at.y, &call).await.is_ok() {
                    held.disarm();
                }
            }
            let target_asked = Asked {
                locator: target_ref,
                form: request.form,
                limit: request.window.limit.clone(),
            };
            Err(post_dispatch_error(
                error,
                target_asked,
                budget.spent() + request.window.spent,
            ))
        }
    }
}

fn target_deadline(
    request: &Request<'_>,
    target: LocatorRef<'_>,
    last: Seen,
    budget: &mut ActionBudget,
) -> CallError {
    let asked = Asked {
        locator: target,
        form: request.form,
        limit: request.window.limit.clone(),
    };
    let elapsed = budget.spent() + request.window.spent;
    match last {
        Seen::Waiting {
            step: Step::Unique, ..
        } => at_deadline(asked, last, elapsed).non_retryable(),
        Seen::Waiting { step, observed, .. } => uncertain_at(
            asked,
            step.waited_for(),
            format!("drag source press already landed before drag target became ready: {observed}"),
            elapsed,
        ),
        _ => uncertain_at(
            asked,
            Step::ReceivesEvents.waited_for(),
            "drag source press already landed before drag target became ready".to_owned(),
            elapsed,
        ),
    }
}
