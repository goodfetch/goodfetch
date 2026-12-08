//! Drag-and-drop through the guard (`locator.drag_to`, ADR 0085): checks source
//! actionability, moves and holds the left mouse button down on the source,
//! checks target actionability, drags across stepped pointer moves to the
//! target, and releases — always releasing the button if anything fails in
//! between.

use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_protocol::page::Locator;

use super::check::{
    self, CALL_CHECK, CheckExtras, DRAG_SOURCE_EVENTS, GUARD_BUNDLE, GuardReply, Seen, Step, Target,
};
use super::{
    Acted, ActionBudget, Asked, CheckOutcome, Landed, Request, at_deadline, check_once,
    check_slice, deadline_error, landed, lift_hiding, lift_hiding_for, mismatched, settled,
};
use crate::cdp::driver::PageDriver;
use crate::cdp::{CdpPage, ClosedRootsSync};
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
) -> Result<Acted, CallError> {
    let progress = request.window.progress.clone();
    let call = Call::Action {
        operation: request.operation,
    };
    let cdp = CdpPage::of(page);

    // Phase 1: wait for source to be ready and press left button down on it.
    let mut last_source = Seen::waiting(Step::Attached, "the drag source was not checked yet");
    let mut answered_source = false;
    let mut probed_source = false;
    let source_sync_closed = !locator::is_pure_xpath(request.locator);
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
        let sync = if source_sync_closed && let Ok(main_ctx) = turn.main_guard_world().await {
            cdp.sync_main_closed_shadow_roots(main_ctx, false).await
        } else {
            ClosedRootsSync::SkippedNone
        };
        let slice = check_slice(
            remaining,
            !probed_source && source_sync_closed && !sync.probed(),
        );
        let source_extras = CheckExtras {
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
            source_extras,
        );
        let reply = match check_once(
            &mut turn,
            &argument,
            budget,
            (clock, progress.as_ref(), remaining),
            &mut answered_source,
        )
        .await?
        {
            CheckOutcome::Seen(reply) => reply,
            CheckOutcome::WorldGone => continue,
            CheckOutcome::TimedOut => {
                return Err(deadline_error(request, last_source, budget.spent()));
            }
        };
        let mut seen = reply.seen;
        let missing = matches!(
            seen,
            Seen::Waiting {
                step: Step::Attached,
                ..
            }
        );
        if source_sync_closed && !sync.probed() && (missing || reply.dom_mutated) {
            if missing {
                probed_source = true;
            }
            if let Ok(main_ctx) = turn.main_guard_world().await
                && let Some(forced) = budget
                    .run_before_deadline(cdp.sync_main_closed_shadow_roots(main_ctx, true))
                    .await
                && forced.is_present()
            {
                let probe_arg = check::argument(
                    Target::Locator(
                        request.locator.selector,
                        request.locator.by,
                        request.locator.steps,
                    ),
                    "drag_source",
                    Duration::ZERO,
                    false,
                    request.test_id_attribute,
                    source_extras,
                );
                if let Some(Ok(Some(rechecked))) = budget
                    .run_before_deadline(turn.check::<_, GuardReply>(
                        &GUARD_BUNDLE,
                        CALL_CHECK,
                        &probe_arg,
                    ))
                    .await
                {
                    seen = rechecked.seen;
                }
            }
        }
        match seen {
            Seen::Armed { x, y, forced, .. } => {
                request.sent.mark(request.operation).await?;
                cdp.pointer_move_to(x, y, &call).await?;
                cdp.pointer_down(x, y, &call).await?;
                if forced {
                    break (x, y);
                }
                match budget.track(landed(&mut turn)).await {
                    Ok(Landed::Landed) => break (x, y),
                    Ok(Landed::Intercepted { observed }) => {
                        let _ = cdp.pointer_up(x, y, &call).await;
                        last_source = Seen::waiting(Step::ReceivesEvents, observed);
                    }
                    Err(error) => {
                        let _ = cdp.pointer_up(x, y, &call).await;
                        return Err(error);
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
        let mut probed_target = false;
        let target_sync_closed = !locator::is_pure_xpath(target_ref);
        let (tx, ty) = loop {
            let remaining = budget.remaining();
            if remaining.is_zero() {
                return Err(target_deadline(request, target_ref, last_target, budget));
            }
            let sync = if target_sync_closed && let Ok(main_ctx) = turn.main_guard_world().await {
                cdp.sync_main_closed_shadow_roots(main_ctx, false).await
            } else {
                ClosedRootsSync::SkippedNone
            };
            let slice = check_slice(
                remaining,
                !probed_target && target_sync_closed && !sync.probed(),
            );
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
            let reply = match check_once(
                &mut turn,
                &argument,
                budget,
                (clock, progress.as_ref(), remaining),
                &mut answered_target,
            )
            .await?
            {
                CheckOutcome::Seen(reply) => reply,
                CheckOutcome::WorldGone => continue,
                CheckOutcome::TimedOut => {
                    return Err(target_deadline(request, target_ref, last_target, budget));
                }
            };
            let mut seen = reply.seen;
            let missing = matches!(
                seen,
                Seen::Waiting {
                    step: Step::Attached,
                    ..
                }
            );
            if target_sync_closed && !sync.probed() && (missing || reply.dom_mutated) {
                if missing {
                    probed_target = true;
                }
                if let Ok(main_ctx) = turn.main_guard_world().await
                    && let Some(forced) = budget
                        .run_before_deadline(cdp.sync_main_closed_shadow_roots(main_ctx, true))
                        .await
                    && forced.is_present()
                {
                    let probe_arg = check::argument(
                        Target::Locator(target_ref.selector, target_ref.by, target_ref.steps),
                        "drag_target",
                        Duration::ZERO,
                        false,
                        request.test_id_attribute,
                        target_extras,
                    );
                    if let Some(Ok(Some(rechecked))) = budget
                        .run_before_deadline(turn.check::<_, GuardReply>(
                            &GUARD_BUNDLE,
                            CALL_CHECK,
                            &probe_arg,
                        ))
                        .await
                    {
                        seen = rechecked.seen;
                    }
                }
            }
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
            if !released {
                let _ = cdp.pointer_up(sx, sy, &call).await;
            }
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
