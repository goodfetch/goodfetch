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
    Acted, ActionBudget, Asked, CHECK_GRACE, CHECK_SCRIPT, Landed, Request, SLICE, at_deadline,
    deadline_error, landed, lift_hiding, mismatched, no_value, settled, sleep_window,
};
use crate::cdp::CdpPage;
use crate::cdp::driver::PageDriver;
use crate::errors::{Call, Unanswered};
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
) -> Result<Acted, CallError> {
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
        let check_result = if answered_source {
            let grace = remaining.saturating_add(CHECK_GRACE);
            tokio::select! {
                biased;
                res = budget.track(turn.check_typed::<_, Seen>(&CHECK_SCRIPT, &argument)) => Some(res),
                () = sleep_window(clock, progress.as_ref(), grace) => None,
            }
        } else {
            Some(
                budget
                    .track(turn.check_typed::<_, Seen>(&CHECK_SCRIPT, &argument))
                    .await,
            )
        };
        let Some(check_result) = check_result else {
            return Err(deadline_error(request, last_source, budget.spent()));
        };
        let seen = match check_result {
            Ok(Some(seen)) => {
                answered_source = true;
                seen
            }
            Ok(None) => return Err(no_value()),
            Err(Unanswered::WorldGone) => continue,
            Err(Unanswered::Failed(error)) => return Err(error),
        };
        match seen {
            Seen::Armed { x, y, forced, .. } => {
                request.sent.mark(request.operation).await?;
                cdp.pointer_move_to(x, y, &call).await?;
                cdp.pointer_down(x, y, &call).await?;
                if forced {
                    break (x, y);
                }
                match budget.track(landed(&mut turn)).await? {
                    Landed::Landed => break (x, y),
                    Landed::Intercepted { observed } => {
                        let _ = cdp.pointer_up(x, y, &call).await;
                        last_source = Seen::waiting(Step::ReceivesEvents, observed);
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
    // and release. On any failure before `pointer_up`, release at `(sx, sy)`.
    let target_ref = LocatorRef::of(target);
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
            let check_result = if answered_target {
                let grace = remaining.saturating_add(CHECK_GRACE);
                tokio::select! {
                    biased;
                    res = budget.track(turn.check_typed::<_, Seen>(&CHECK_SCRIPT, &argument)) => Some(res),
                    () = sleep_window(clock, progress.as_ref(), grace) => None,
                }
            } else {
                Some(
                    budget
                        .track(turn.check_typed::<_, Seen>(&CHECK_SCRIPT, &argument))
                        .await,
                )
            };
            let Some(check_result) = check_result else {
                return Err(target_deadline(request, target_ref, last_target, budget));
            };
            let seen = match check_result {
                Ok(Some(seen)) => {
                    answered_target = true;
                    seen
                }
                Ok(None) => return Err(no_value()),
                Err(Unanswered::WorldGone) => continue,
                Err(Unanswered::Failed(error)) => return Err(error),
            };
            match seen {
                Seen::Armed { x, y, .. } => break (x, y),
                Seen::Invalid { selector, message } => {
                    return Err(locator::unparsed(selector.as_deref(), &message));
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
            settled(&mut turn).await
        }))
        .await?;
        Ok(watch)
    }
    .await;

    match target_result {
        Ok(watch) => {
            drop(turn);
            Box::pin(page.settle_gesture(watch)).await;
            Ok(Acted::default())
        }
        Err(error) => {
            let _ = cdp.pointer_up(sx, sy, &call).await;
            Err(error)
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
    at_deadline(asked, last, budget.spent() + request.window.spent)
}
