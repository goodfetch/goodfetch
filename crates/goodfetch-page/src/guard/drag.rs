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
use super::locator_handlers;
use super::{
    Acted, ActionBudget, Asked, CALL_DISARM, CheckOutcome, CheckTiming, DisarmOutcome,
    DispatchTracker, HeldPointer, PendingDisarm, PendingSettle, Request, ResolvedOutcome, SLICE,
    TurnYieldWatches, asked_of, at_deadline, check_once, deadline_error, landed, lift_hiding,
    lift_hiding_for, mismatched, no_value, post_dispatch_error, resolve_landed, settled,
    slice_with_probe_headroom, uncertain_at, uncertain_error, yield_if_routed,
};
use crate::cdp::driver::PageDriver;
use crate::cdp::{CdpPage, SyncMode, SyncResult};
use crate::errors::{Call, Unanswered};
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
    let mut yield_watches = TurnYieldWatches::of(request.owner);
    let mut should_yield = false;
    let mut ran_no_wait_after: Vec<u64> = Vec::new();
    let mut last_source = Seen::waiting(Step::Attached, "the drag source was not checked yet");
    let mut answered_source = false;
    let mut isolated_probed_source = false;
    let source_sync_closed =
        request.locator.frames.is_empty() && !locator::is_pure_xpath(request.locator);
    let (sx, sy, mut held) = loop {
        if should_yield {
            turn = yield_if_routed(
                request,
                turn,
                &mut yield_watches,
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
        let target_in_main = request.locator.frames.is_empty();
        let prepared_handlers =
            locator_handlers::PreparedHandlers::prepare(request, &ran_no_wait_after);
        if let Some(handler) = locator_handlers::check_non_inline(
            request,
            &mut turn,
            &prepared_handlers,
            target_in_main,
            budget,
            tracker,
        )
        .await?
        {
            turn = locator_handlers::run_handler(
                request,
                turn,
                &handler,
                budget,
                &mut last_source,
                tracker,
                &mut ran_no_wait_after,
            )
            .await?;
            continue;
        }
        let remaining = budget.remaining();
        if remaining.is_zero() {
            return Err(deadline_error(request, last_source, budget.spent()));
        }
        let slice_cap = yield_watches.check_slice();
        let main_handler_queries = prepared_handlers.main_queries(target_in_main);
        let (pre_ctx, pre_sync) = sync_drag_closed_roots(&cdp, &mut turn, source_sync_closed).await;
        let seen = match check_drag_endpoint(
            page,
            &cdp,
            &mut turn,
            DragEndpoint {
                locator: request.locator,
                operation: request.operation,
                test_id_attribute: request.test_id_attribute,
                kind: "drag_source",
                extras: CheckExtras {
                    force: request.force,
                    events: &DRAG_SOURCE_EVENTS,
                    locator_handlers: main_handler_queries.as_deref(),
                    ..CheckExtras::default()
                },
                sync_closed: source_sync_closed,
                pre_ctx,
                pre_sync,
                slice_cap,
            },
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
        {
            DragCheck::Seen(seen) => seen,
            DragCheck::WorldGone => {
                if !super::sleep_retry(budget, clock, progress.as_ref()).await {
                    return Err(deadline_error(request, last_source, budget.spent()));
                }
                continue;
            }
            DragCheck::TimedOut => {
                return Err(deadline_error(request, last_source, budget.spent()));
            }
        };
        match seen {
            Seen::Handler { index } => {
                if let Some(handler) = locator_handlers::resolve_inline_handler(
                    request,
                    &mut turn,
                    &prepared_handlers,
                    index,
                    budget,
                    tracker,
                )
                .await?
                {
                    turn = locator_handlers::run_handler(
                        request,
                        turn,
                        &handler,
                        budget,
                        &mut last_source,
                        tracker,
                        &mut ran_no_wait_after,
                    )
                    .await?;
                } else if budget.remaining().is_zero() {
                    return Err(tracker.deadline_error(request, last_source, budget.spent()));
                }
            }
            Seen::Armed { x, y, forced, .. } => {
                let mut armed_disarm = (!forced)
                    .then(|| turn.active_guard_target())
                    .flatten()
                    .map(|target| PendingDisarm::new(page.clone(), target));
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
                    Ok((DisarmOutcome::Landed, None))
                } else {
                    match budget
                        .track(Box::pin(watch.during_epilogue(landed(&mut turn))))
                        .await
                    {
                        Some(res) => {
                            if let Some(disarm) = armed_disarm.as_mut() {
                                disarm.forget();
                            }
                            res.map(|outcome| (outcome, None))
                        }
                        None => Ok((DisarmOutcome::Missing, armed_disarm.take())),
                    }
                };
                match landed_res {
                    Ok((landed_state, mut pending_disarm)) => {
                        match resolve_landed(landed_state, &watch) {
                            Ok(ResolvedOutcome::Landed) => {
                                tracker.mark_irrevocable();
                                // Drop `pending_disarm` (if `during_epilogue` yielded early on a
                                // cross-doc navigation) so `hook.active` is disarmed best-effort.
                                drop(pending_disarm);
                                break (x, y, held);
                            }
                            Ok(ResolvedOutcome::Suppressed(observed)) => {
                                if cdp.pointer_up(x, y, &call).await.is_ok() {
                                    held.disarm();
                                }
                                tracker.clear_tentative();
                                ran_no_wait_after.clear();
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
        let target_sync_closed =
            target_ref.frames.is_empty() && !locator::is_pure_xpath(target_ref);
        let (tx, ty) = loop {
            let remaining = budget.remaining();
            if remaining.is_zero() {
                return Err(target_deadline(request, target_ref, last_target, budget));
            }
            let (pre_ctx, pre_sync) =
                sync_drag_closed_roots(&cdp, &mut turn, target_sync_closed).await;
            let seen = match check_drag_endpoint(
                page,
                &cdp,
                &mut turn,
                DragEndpoint {
                    locator: target_ref,
                    operation: request.operation,
                    test_id_attribute: request.test_id_attribute,
                    kind: "drag_target",
                    extras: CheckExtras {
                        force: request.force,
                        ..CheckExtras::default()
                    },
                    sync_closed: target_sync_closed,
                    pre_ctx,
                    pre_sync,
                    slice_cap: SLICE,
                },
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
            {
                DragCheck::Seen(seen) => seen,
                DragCheck::WorldGone => {
                    if !super::sleep_retry(budget, clock, progress.as_ref()).await {
                        return Err(target_deadline(request, target_ref, last_target, budget));
                    }
                    continue;
                }
                DragCheck::TimedOut => {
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
                held.move_to(Point { x: mx, y: my });
            }
            cdp.pointer_up(tx, ty, &call).await?;
            held.disarm();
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
            Ok((
                Acted::default(),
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

struct DragEndpoint<'a> {
    locator: LocatorRef<'a>,
    operation: &'static str,
    test_id_attribute: &'a str,
    kind: &'a str,
    extras: CheckExtras<'a>,
    sync_closed: bool,
    pre_ctx: Option<i64>,
    pre_sync: SyncResult,
    slice_cap: Duration,
}

enum DragCheck {
    Seen(Seen),
    WorldGone,
    TimedOut,
}

enum DragRecheck {
    Seen(Seen),
    Unchanged,
    WorldGone,
    TimedOut,
}

async fn retry_drag_closed_shadow(
    cdp: &CdpPage,
    turn: &mut Turn,
    endpoint: &DragEndpoint<'_>,
    extras: CheckExtras<'_>,
    budget: &mut ActionBudget,
    mutated_since: bool,
) -> Result<DragRecheck, CallError> {
    let Some(bundle_res) = budget
        .run_before_deadline(turn.ensure_main_guard_bundle(&GUARD_BUNDLE))
        .await
    else {
        return Ok(DragRecheck::TimedOut);
    };
    let (main_ctx, _) = match bundle_res {
        Ok(pair) => pair,
        Err(Unanswered::WorldGone) => return Ok(DragRecheck::WorldGone),
        Err(Unanswered::Failed(error)) => return Err(error),
    };
    let Some(forced) = budget
        .run_before_deadline(
            cdp.sync_main_closed_shadow_roots_result(main_ctx, SyncMode::AfterMiss),
        )
        .await
    else {
        return Ok(DragRecheck::TimedOut);
    };
    if forced.failed_sync() {
        return Ok(if mutated_since {
            DragRecheck::WorldGone
        } else {
            DragRecheck::Unchanged
        });
    }
    if !forced.present() {
        return Ok(DragRecheck::Unchanged);
    }
    let probe_arg = check::argument(
        Target::Locator(
            endpoint.locator.selector,
            endpoint.locator.by,
            endpoint.locator.steps,
        ),
        endpoint.kind,
        Duration::ZERO,
        false,
        endpoint.test_id_attribute,
        CheckExtras {
            fast_miss: false,
            locator_handlers: None,
            ..extras
        },
    );
    let Some(rechecked_res) = budget
        .run_before_deadline(turn.check::<_, GuardReply>(&GUARD_BUNDLE, CALL_CHECK, &probe_arg))
        .await
    else {
        return Ok(DragRecheck::TimedOut);
    };
    match rechecked_res {
        Ok(Some(rechecked)) => {
            if rechecked.mutated_since_sync(forced, cdp.closed_shadow_epoch(None))
                && matches!(rechecked.seen, Seen::Armed { .. } | Seen::Focused { .. })
            {
                if matches!(rechecked.seen, Seen::Armed { forced: false, .. }) {
                    let _ = turn
                        .call_guard_no_args::<DisarmOutcome>(&GUARD_BUNDLE, CALL_DISARM, false)
                        .await;
                }
                cdp.note_dom_mutation(None);
                return Ok(DragRecheck::Seen(Seen::waiting(
                    Step::Stable,
                    "DOM mutated during closed-root verification",
                )));
            }
            Ok(DragRecheck::Seen(rechecked.seen))
        }
        Ok(None) => Err(no_value()),
        Err(Unanswered::WorldGone) => Ok(DragRecheck::WorldGone),
        Err(Unanswered::Failed(error)) => Err(error),
    }
}

async fn sync_drag_closed_roots(
    cdp: &CdpPage,
    turn: &mut Turn,
    sync_closed: bool,
) -> (Option<i64>, SyncResult) {
    if !sync_closed {
        return (None, SyncResult::unprobed(cdp.closed_shadow_epoch(None)));
    }
    if let Ok((main_ctx, _)) = turn.ensure_main_guard_bundle(&GUARD_BUNDLE).await {
        (
            Some(main_ctx),
            cdp.sync_main_closed_shadow_roots_result(main_ctx, SyncMode::Cached)
                .await,
        )
    } else {
        (
            None,
            SyncResult::failed(cdp.closed_shadow_epoch(None), true),
        )
    }
}

fn drag_check_extras<'a>(
    cdp: &CdpPage,
    endpoint: &DragEndpoint<'a>,
    isolated_probed: bool,
    remaining: Duration,
) -> (Duration, CheckExtras<'a>) {
    let cached_none = cdp.main_closed_roots_cached_none();
    let slice = slice_with_probe_headroom(
        remaining,
        endpoint.slice_cap,
        endpoint.sync_closed && cached_none,
        !isolated_probed,
    );
    let extras = CheckExtras {
        fast_miss: !isolated_probed
            && endpoint.sync_closed
            && !endpoint.pre_sync.probed()
            && !cached_none,
        ..endpoint.extras
    };
    (slice, extras)
}

async fn check_drag_endpoint(
    page: &PageDriver,
    cdp: &CdpPage,
    turn: &mut Turn,
    endpoint: DragEndpoint<'_>,
    budget: &mut ActionBudget,
    timing: CheckTiming<'_>,
    state: super::frames::FrameCheckState<'_, '_>,
) -> Result<DragCheck, CallError> {
    let (slice, extras) =
        drag_check_extras(cdp, &endpoint, *state.isolated_probed, timing.remaining);
    let argument = check::argument(
        Target::Locator(
            endpoint.locator.selector,
            endpoint.locator.by,
            endpoint.locator.steps,
        ),
        endpoint.kind,
        slice,
        false,
        endpoint.test_id_attribute,
        extras,
    );
    let outcome = if endpoint.locator.frames.is_empty() {
        check_once(turn, &argument, budget, timing, state.answered).await?
    } else {
        let frame_ctx = super::frames::FrameCheckContext {
            locator: endpoint.locator,
            operation: endpoint.operation,
            test_id_attribute: endpoint.test_id_attribute,
            kind: endpoint.kind,
            human_scroll: false,
            mutates_in_check: false,
            extras,
            slice_cap: endpoint.slice_cap,
        };
        let frame_state = super::frames::FrameCheckState {
            answered: &mut *state.answered,
            isolated_probed: &mut *state.isolated_probed,
            tracker: &mut *state.tracker,
        };
        super::frames::check_action(page, turn, frame_ctx, budget, timing, frame_state).await?
    };
    let reply = match outcome {
        CheckOutcome::Seen(reply) => reply,
        CheckOutcome::WorldGone => return Ok(DragCheck::WorldGone),
        CheckOutcome::TimedOut => return Ok(DragCheck::TimedOut),
    };
    let ctx_changed = endpoint
        .pre_ctx
        .is_some_and(|ctx| cdp.worlds().main_guard_bundle(cdp.main_frame()).0 != Some(ctx));
    let mutated_since =
        ctx_changed || reply.mutated_since_sync(endpoint.pre_sync, cdp.closed_shadow_epoch(None));
    let mut seen = reply.seen;
    if reply.dom_mutated && (!endpoint.sync_closed || matches!(seen, Seen::Invalid { .. })) {
        cdp.invalidate_closed_shadow_roots(None);
    }
    let missing = matches!(
        seen,
        Seen::Waiting {
            step: Step::Attached,
            ..
        }
    );
    if endpoint.sync_closed
        && !matches!(seen, Seen::Invalid { .. })
        && ((missing && !endpoint.pre_sync.probed()) || mutated_since)
    {
        let mut pending_disarm = matches!(seen, Seen::Armed { forced: false, .. })
            .then(|| turn.active_guard_target())
            .flatten()
            .map(|target| PendingDisarm::new(page.clone(), target));
        if mutated_since {
            cdp.note_dom_mutation(None);
        }
        if missing {
            *state.isolated_probed = true;
        }
        if budget.remaining().is_zero() {
            return Ok(DragCheck::TimedOut);
        }
        match retry_drag_closed_shadow(cdp, turn, &endpoint, extras, budget, mutated_since).await? {
            DragRecheck::Seen(rechecked) => seen = rechecked,
            DragRecheck::Unchanged => {}
            DragRecheck::WorldGone => return Ok(DragCheck::WorldGone),
            DragRecheck::TimedOut => return Ok(DragCheck::TimedOut),
        }
        if let Some(disarm) = pending_disarm.as_mut() {
            disarm.forget();
        }
    }
    Ok(DragCheck::Seen(seen))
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
