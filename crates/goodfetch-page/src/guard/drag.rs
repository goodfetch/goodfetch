//! Drag-and-drop through the guard (`locator.drag_to`, ADR 0085): checks source
//! actionability, moves and holds the left mouse button down on the source,
//! checks target actionability, drags across stepped pointer moves to the
//! target, and releases — always releasing the button if anything fails in
//! between.

use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::sync::{AtomicBool, Ordering};
use goodfetch_protocol::page::Locator;

use super::check::{self, CheckExtras, DRAG_SOURCE_EVENTS, Seen, Step, Target};
use super::{
    Acted, ActionBudget, Asked, CheckOutcome, DisarmOutcome, Request, ResolvedOutcome, SLICE,
    asked_of, at_deadline, check_once, deadline_error, landed, lift_hiding, lift_hiding_for,
    mark_forced_dispatch, mismatched, post_dispatch_error, resolve_landed, settled, uncertain_at,
    uncertain_error,
};
use crate::cdp::CdpPage;
use crate::cdp::driver::{GestureWatch, PageDriver};
use crate::errors::Call;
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
    dispatched: &AtomicBool,
) -> Result<(Acted, Option<Box<GestureWatch>>), CallError> {
    let progress = request.window.progress.clone();
    let call = Call::Action {
        operation: request.operation,
    };
    let cdp = CdpPage::of(page);

    // Phase 1: wait for source to be ready and press left button down on it.
    let mut last_source = Seen::waiting(Step::Attached, "the drag source was not checked yet");
    let mut answered_source = false;
    let (sx, sy) = loop {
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
        let slice = remaining.min(SLICE);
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
            CheckExtras {
                force: request.force,
                events: &DRAG_SOURCE_EVENTS,
                ..CheckExtras::default()
            },
        );
        let seen = match check_once(
            &mut turn,
            &argument,
            budget,
            (clock, progress.as_ref(), remaining),
            &mut answered_source,
        )
        .await?
        {
            CheckOutcome::Seen(seen) => seen,
            CheckOutcome::WorldGone => continue,
            CheckOutcome::TimedOut => {
                return Err(deadline_error(request, last_source, budget.spent()));
            }
        };
        match seen {
            Seen::Armed { x, y, forced, .. } => {
                request.sent.mark(request.operation).await?;
                dispatched.store(true, Ordering::Release);
                mark_forced_dispatch(forced);
                let mut watch = page.watch_gesture();
                let pressed = budget
                    .track(Box::pin(watch.during(async {
                        cdp.pointer_move_to(x, y, &call).await?;
                        cdp.pointer_down(x, y, &call).await?;
                        if forced {
                            Ok(DisarmOutcome::Landed)
                        } else {
                            landed(&mut turn).await
                        }
                    })))
                    .await;
                match pressed {
                    Ok(landed_state) => match resolve_landed(landed_state, &watch) {
                        Ok(ResolvedOutcome::Landed) => break (x, y),
                        Ok(ResolvedOutcome::Suppressed(observed)) => {
                            let _ = cdp.pointer_up(x, y, &call).await;
                            dispatched.store(false, Ordering::Release);
                            last_source = Seen::waiting(Step::ReceivesEvents, observed);
                        }
                        Ok(ResolvedOutcome::Uncertain(observed)) => {
                            let _ = cdp.pointer_up(x, y, &call).await;
                            return Err(uncertain_error(request, observed, budget.spent()));
                        }
                        Err(error) => {
                            let _ = cdp.pointer_up(x, y, &call).await;
                            return Err(post_dispatch_error(
                                error,
                                asked_of(request),
                                budget.spent() + request.window.spent,
                            ));
                        }
                    },
                    Err(error) => {
                        let _ = cdp.pointer_up(x, y, &call).await;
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

    // Phase 2: while left button is held, wait for target, drag across steps,
    // and release. On any failure before `pointer_up` succeeds, release at
    // `(sx, sy)`.
    let target_ref = LocatorRef::of(target);
    let mut released = false;
    let target_result = async {
        let mut last_target = Seen::waiting(Step::Attached, "the drag target was not checked yet");
        let mut answered_target = false;
        let (tx, ty) = loop {
            let remaining = budget.remaining();
            if remaining.is_zero() {
                return Err(target_deadline(request, target_ref, last_target, budget));
            }
            let slice = remaining.min(SLICE);
            let argument = check::argument(
                Target::Locator(target_ref.selector, target_ref.by, target_ref.steps),
                "drag_target",
                slice,
                false,
                request.test_id_attribute,
                CheckExtras {
                    force: request.force,
                    ..CheckExtras::default()
                },
            );
            let seen = match check_once(
                &mut turn,
                &argument,
                budget,
                (clock, progress.as_ref(), remaining),
                &mut answered_target,
            )
            .await?
            {
                CheckOutcome::Seen(seen) => seen,
                CheckOutcome::WorldGone => continue,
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

        let mut watch = page.watch_gesture();
        Box::pin(watch.during(async {
            for (mx, my) in crate::cdp::pointer_moves((sx, sy), (tx, ty), DRAG_STEPS) {
                cdp.pointer_drag_to(mx, my, &call).await?;
            }
            cdp.pointer_up(tx, ty, &call).await?;
            released = true;
            Ok::<_, CallError>(())
        }))
        .await?;
        if let Some(res) = Box::pin(watch.during_epilogue(settled(&mut turn))).await {
            res?;
        }
        Ok(watch)
    }
    .await;

    match target_result {
        Ok(watch) => {
            drop(turn);
            Ok((Acted::default(), Some(Box::new(watch))))
        }
        Err(error) => {
            if !released {
                let _ = cdp.pointer_up(sx, sy, &call).await;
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
