//! Frame-scoped element capture for `locator.evaluate` across same-origin and
//! out-of-process frames (ADRs 0085 and 0121).

use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_protocol::jsonrpc::ProtocolFailure;

use super::super::{FrameTargets, describe_across, matching_frames, resolve};
use crate::cdp::driver::PageDriver;
use crate::cdp::{CdpPage, ChildFrameTarget, SyncMode, SyncResult, TargetSession};
use crate::guard::check::{
    self, CALL_CHECK, CALL_DROP_EVAL_TARGET, GUARD_BUNDLE, GuardReply, Seen, Step,
};
use crate::guard::{
    ActionBudget, CHECK_GRACE, CaptureRequest, CaptureSetup, CapturedElement, RECHECK, SLICE, Wait,
    capture_deadline_err, drop_captured_handle, mismatched, run_with_budget, sleep_retry,
    sleep_window, timeout_seen,
};
use crate::locator::{self, LocatorRef};
use crate::page_reads::{CapturedAll, Reads};

/// Outcome of preparing a frame-scoped `World::Main` locator evaluation when
/// closed author shadow roots may be present (ADR 0121).
pub(crate) enum FrameEvalAllCapture {
    /// Target frame holds closed author shadow roots; all matched elements
    /// were captured in the frame's guard world for main-world transfer.
    Captured(CapturedAll),
    /// Target frame holds no closed author shadow roots; caller may evaluate
    /// directly in the frame's main world.
    NoClosedRoots,
    /// Target frame or document went away before capture completed.
    FrameGone,
}

/// Inputs for frame-scoped closed-shadow element collection
/// (`collect_for_evaluate_all_in_frame`).
pub(crate) struct FrameEvalAllRequest<'a> {
    pub(crate) session: &'a TargetSession,
    pub(crate) frame_id: &'a str,
    pub(crate) operation: &'static str,
    pub(crate) locator: LocatorRef<'a>,
    pub(crate) test_id_attribute: &'a str,
    pub(crate) sync_mode: SyncMode,
}

struct EvalAllFrameReply {
    ctx: i64,
    bundle: Arc<str>,
    reply: GuardReply,
}

async fn drop_eval_all_handle(cdp: &CdpPage, session: &TargetSession, bundle: &str, seen: &Seen) {
    if let Seen::CapturedAll { eval_handle, count } = seen
        && *count > 0
    {
        let _ = cdp
            .call_on_handle_on::<_, serde::de::IgnoredAny>(
                session,
                bundle,
                CALL_DROP_EVAL_TARGET,
                eval_handle,
                false,
            )
            .await;
    }
}

async fn recheck_eval_all_after_mutation<A: serde::Serialize + Sync>(
    cdp: &CdpPage,
    reads: &Reads,
    request: &FrameEvalAllRequest<'_>,
    argument: &A,
    active: &mut EvalAllFrameReply,
) -> Result<bool, CallError> {
    cdp.note_dom_mutation(Some(request.session));
    let recheck = cdp
        .sync_frame_closed_shadow_roots(
            request.session,
            request.frame_id,
            active.ctx,
            SyncMode::AfterMiss,
        )
        .await;
    if recheck.failed_sync() {
        drop_eval_all_handle(cdp, request.session, &active.bundle, &active.reply.seen).await;
        return Err(CallError::protocol(
            ProtocolFailure::InternalError,
            format!(
                "closed shadow-root synchronization failed during `{}`",
                request.operation
            ),
        ));
    }
    if !recheck.present() {
        return Ok(true);
    }
    drop_eval_all_handle(cdp, request.session, &active.bundle, &active.reply.seen).await;
    let Some((ctx, bundle, reply)) = reads
        .call_guard_in_frame_with_bundle::<_, GuardReply>(
            (request.session, request.frame_id),
            &GUARD_BUNDLE,
            CALL_CHECK,
            argument,
            request.operation,
        )
        .await?
    else {
        return Ok(false);
    };
    active.ctx = ctx;
    active.bundle = bundle;
    active.reply = reply;
    Ok(true)
}

async fn sync_frame_eval_all_roots(
    cdp: &CdpPage,
    request: &FrameEvalAllRequest<'_>,
    frame_ctx: i64,
) -> Result<SyncResult, CallError> {
    let mut sync = cdp
        .sync_frame_closed_shadow_roots(
            request.session,
            request.frame_id,
            frame_ctx,
            request.sync_mode,
        )
        .await;
    if sync.failed_sync() {
        return Err(CallError::protocol(
            ProtocolFailure::InternalError,
            format!(
                "closed shadow-root synchronization failed during `{}`",
                request.operation
            ),
        ));
    }
    if !sync.present() && !sync.probed() {
        sync = cdp
            .sync_frame_closed_shadow_roots(
                request.session,
                request.frame_id,
                frame_ctx,
                SyncMode::AfterMiss,
            )
            .await;
        if sync.failed_sync() {
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "closed shadow-root synchronization failed during `{}`",
                    request.operation
                ),
            ));
        }
    }
    Ok(sync)
}

/// Captures all matches of `locator` in `(session, frame_id)`'s guard world
/// when closed author shadow roots are present in that frame, for main-world
/// `locator.evaluate_all`, `locator.wait_for_function`, and
/// `locator.scroll_collect` (ADRs 0085 and 0121).
///
/// # Errors
///
/// `selector_invalid`, `pattern_unsupported`, `invalid_params`, or the
/// browser's failure codes.
///
/// # Cancel safety
///
/// Dropping the future stops capture; any unconsumed `evalTargets` handle
/// expires via its bounded TTL timer in `check.js`.
pub(crate) async fn collect_for_evaluate_all_in_frame(
    page: &PageDriver,
    reads: &Reads,
    request: FrameEvalAllRequest<'_>,
) -> Result<FrameEvalAllCapture, CallError> {
    locator::validate(request.locator)?;
    if locator::is_pure_xpath(request.locator) {
        return Ok(FrameEvalAllCapture::NoClosedRoots);
    }
    let Some((frame_ctx, _)) = reads
        .ensure_frame_guard_bundle(
            (request.session, request.frame_id),
            &GUARD_BUNDLE,
            request.operation,
        )
        .await?
    else {
        return Ok(FrameEvalAllCapture::FrameGone);
    };
    let cdp = CdpPage::of(page);
    let sync = sync_frame_eval_all_roots(&cdp, &request, frame_ctx).await?;
    if !sync.present() {
        return Ok(FrameEvalAllCapture::NoClosedRoots);
    }
    let argument = check::wait_argument(
        check::LocatorQueryRef {
            selector: request.locator.selector,
            by: request.locator.by,
            steps: request.locator.steps,
        },
        "collect_eval",
        check::WaitBounds::default(),
        Duration::ZERO,
        request.test_id_attribute,
    );
    let Some((ctx, bundle, reply)) = reads
        .call_guard_in_frame_with_bundle::<_, GuardReply>(
            (request.session, request.frame_id),
            &GUARD_BUNDLE,
            CALL_CHECK,
            &argument,
            request.operation,
        )
        .await?
    else {
        return Ok(FrameEvalAllCapture::FrameGone);
    };
    let mut active = EvalAllFrameReply { ctx, bundle, reply };
    if active.reply.dom_mutated && matches!(active.reply.seen, Seen::Invalid { .. }) {
        cdp.invalidate_closed_shadow_roots(Some(request.session));
    }
    let ctx_changed = active.ctx != frame_ctx;
    if !matches!(active.reply.seen, Seen::Invalid { .. })
        && (ctx_changed
            || active
                .reply
                .mutated_since_sync(sync, cdp.closed_shadow_epoch(Some(request.session))))
        && !recheck_eval_all_after_mutation(&cdp, reads, &request, &argument, &mut active).await?
    {
        return Ok(FrameEvalAllCapture::FrameGone);
    }
    match active.reply.seen {
        Seen::CapturedAll { eval_handle, count } => {
            Ok(FrameEvalAllCapture::Captured(CapturedAll {
                target: Some(request.session.clone()),
                frame: request.frame_id.to_owned(),
                guard_context: active.ctx,
                guard_bundle: active.bundle,
                eval_handle,
                count,
            }))
        }
        Seen::Invalid { selector, message } => {
            Err(locator::unparsed(selector.as_deref(), &message))
        }
        other => Err(mismatched(&other)),
    }
}

/// Frame-scoped implementation of `guard::capture_for_evaluate` when
/// `!request.locator.frames.is_empty()` (`locator.evaluate`, ADRs 0085 and 0121).
#[expect(
    clippy::too_many_lines,
    reason = "deadline wait loop resolving frame chain, closed shadow roots, and strict capture in one frame"
)]
pub(in crate::guard) async fn capture_for_evaluate(
    page: &PageDriver,
    request: &CaptureRequest<'_>,
    clock: &Clock,
) -> Result<CapturedElement, CallError> {
    let CaptureSetup {
        mut budget,
        progress,
        mut last,
        cdp,
        reads,
        sync_closed,
        query,
    } = CaptureSetup::start(page, request, clock, "the frame was not checked yet").await?;
    let mut shadow_probed = false;

    loop {
        let remaining = budget.remaining();
        if remaining.is_zero() {
            return Err(capture_deadline_err(request, last, budget.spent()));
        }
        let sync_mode = SyncMode::from_probed(shadow_probed);
        let Some(resolved) = budget
            .run_before_deadline(resolve(
                &cdp,
                &reads,
                request.locator.frames,
                request.test_id_attribute,
                request.operation,
                true,
                sync_mode,
            ))
            .await
        else {
            return Err(capture_deadline_err(request, last, budget.spent()));
        };
        let target = match resolved? {
            FrameTargets::Invalid { selector, message } => {
                return Err(locator::unparsed(selector.as_deref(), &message));
            }
            FrameTargets::Ambiguous(matches) => {
                last = Seen::Waiting {
                    step: Step::Unique,
                    observed: format!("{} frames match", matches.len()),
                    matches,
                };
                if budget
                    .run_before_deadline(sleep_window(
                        clock,
                        progress.as_ref(),
                        RECHECK.min(remaining),
                    ))
                    .await
                    .is_none()
                {
                    return Err(capture_deadline_err(request, last, budget.spent()));
                }
                continue;
            }
            FrameTargets::Empty(observed) => {
                last = Seen::waiting(Step::Attached, observed);
                shadow_probed = true;
                if budget
                    .run_before_deadline(sleep_window(
                        clock,
                        progress.as_ref(),
                        RECHECK.min(remaining),
                    ))
                    .await
                    .is_none()
                {
                    return Err(capture_deadline_err(request, last, budget.spent()));
                }
                continue;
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
                        request.locator,
                        request.test_id_attribute,
                        request.operation,
                        sync_mode,
                    ))
                    .await
                else {
                    return Err(capture_deadline_err(request, last, budget.spent()));
                };
                let matched = matched_res?;
                let total: u64 = matched.iter().map(|(_, count)| *count).sum();
                if total == 0 {
                    last = Seen::waiting(Step::Attached, "no element matches in any frame");
                    shadow_probed = true;
                    if budget
                        .run_before_deadline(sleep_window(
                            clock,
                            progress.as_ref(),
                            RECHECK.min(remaining),
                        ))
                        .await
                        .is_none()
                    {
                        return Err(capture_deadline_err(request, last, budget.spent()));
                    }
                    continue;
                }
                if total > 1 {
                    let matching_list: Vec<ChildFrameTarget> =
                        matched.into_iter().map(|(frame, _)| frame).collect();
                    let Some(descriptions) = budget
                        .run_before_deadline(describe_across(
                            &reads,
                            &matching_list,
                            request.locator,
                            request.test_id_attribute,
                            request.operation,
                        ))
                        .await
                    else {
                        return Err(capture_deadline_err(request, last, budget.spent()));
                    };
                    last = Seen::Waiting {
                        step: Step::Unique,
                        observed: format!("{total} elements match"),
                        matches: descriptions?,
                    };
                    if budget
                        .run_before_deadline(sleep_window(
                            clock,
                            progress.as_ref(),
                            RECHECK.min(remaining),
                        ))
                        .await
                        .is_none()
                    {
                        return Err(capture_deadline_err(request, last, budget.spent()));
                    }
                    continue;
                }
                matched
                    .into_iter()
                    .next()
                    .expect("invariant: total == 1 implies one matching frame")
                    .0
            }
        };

        let (pre_ctx, pre_sync) = if sync_closed {
            let Some(synced) = budget
                .run_before_deadline(super::pre_sync_frame_closed_roots(
                    &cdp,
                    &reads,
                    &target,
                    request.operation,
                    sync_mode,
                ))
                .await
            else {
                return Err(capture_deadline_err(request, last, budget.spent()));
            };
            synced?
        } else {
            (
                None,
                SyncResult::unprobed(cdp.closed_shadow_epoch(Some(&target.session))),
            )
        };

        let slice = remaining.min(SLICE);
        let arg = check::wait_argument(
            query,
            "capture",
            check::WaitBounds::default(),
            slice,
            request.test_id_attribute,
        )
        .with_fast_miss(!shadow_probed && sync_closed && !pre_sync.probed());
        let grace = remaining.saturating_add(CHECK_GRACE);
        let checked = tokio::select! {
            biased;
            res = budget.track(reads.call_guard_in_frame_with_bundle::<_, GuardReply>(
                (&target.session, &target.frame_id),
                &GUARD_BUNDLE,
                CALL_CHECK,
                &arg,
                request.operation,
            )) => Some(res),
            () = sleep_window(clock, progress.as_ref(), grace) => None,
        };
        let Some(checked) = checked else {
            return Err(capture_deadline_err(request, last, budget.spent()));
        };
        let Some((mut frame_ctx, mut bundle, reply)) = checked? else {
            if budget
                .run_before_deadline(sleep_window(clock, progress.as_ref(), RECHECK.min(slice)))
                .await
                .is_none()
            {
                return Err(capture_deadline_err(request, last, budget.spent()));
            }
            continue;
        };
        let ctx_changed = pre_ctx.is_some_and(|pre| frame_ctx != pre);
        let mutated_since = ctx_changed
            || reply.mutated_since_sync(pre_sync, cdp.closed_shadow_epoch(Some(&target.session)));
        let mut seen = reply.seen;
        if reply.dom_mutated && (!sync_closed || matches!(seen, Seen::Invalid { .. })) {
            cdp.invalidate_closed_shadow_roots(Some(&target.session));
        }
        let missing = matches!(
            seen,
            Seen::Waiting {
                step: Step::Attached,
                ..
            }
        );
        if sync_closed
            && ((missing && !pre_sync.probed()) || mutated_since)
            && !matches!(seen, Seen::Invalid { .. })
        {
            if mutated_since {
                cdp.note_dom_mutation(Some(&target.session));
            }
            let Some(synced) = budget
                .run_before_deadline(cdp.sync_frame_closed_shadow_roots(
                    &target.session,
                    &target.frame_id,
                    frame_ctx,
                    SyncMode::AfterMiss,
                ))
                .await
            else {
                drop_captured_handle(&cdp, Some(&target.session), &bundle, &seen).await;
                return Err(capture_deadline_err(
                    request,
                    timeout_seen(last, seen),
                    budget.spent(),
                ));
            };
            if synced.failed_sync() {
                drop_captured_handle(&cdp, Some(&target.session), &bundle, &seen).await;
                if mutated_since || matches!(seen, Seen::Captured { .. }) {
                    if matches!(seen, Seen::Waiting { .. }) {
                        last = seen;
                    }
                    if !sleep_retry(&mut budget, clock, progress.as_ref()).await {
                        return Err(capture_deadline_err(request, last, budget.spent()));
                    }
                    continue;
                }
            } else if synced.present() {
                drop_captured_handle(&cdp, Some(&target.session), &bundle, &seen).await;
                let probe_arg = check::wait_argument(
                    query,
                    "capture",
                    check::WaitBounds::default(),
                    Duration::ZERO,
                    request.test_id_attribute,
                );
                let Some(retried) = budget
                    .run_before_deadline(reads.call_guard_in_frame_with_bundle::<_, GuardReply>(
                        (&target.session, &target.frame_id),
                        &GUARD_BUNDLE,
                        CALL_CHECK,
                        &probe_arg,
                        request.operation,
                    ))
                    .await
                else {
                    return Err(capture_deadline_err(
                        request,
                        timeout_seen(last, seen),
                        budget.spent(),
                    ));
                };
                if let Some((next_ctx, next_bundle, retried_reply)) = retried? {
                    frame_ctx = next_ctx;
                    bundle = next_bundle;
                    if matches!(retried_reply.seen, Seen::Captured { .. })
                        && retried_reply.mutated_since_sync(
                            synced,
                            cdp.closed_shadow_epoch(Some(&target.session)),
                        )
                    {
                        drop_captured_handle(
                            &cdp,
                            Some(&target.session),
                            &bundle,
                            &retried_reply.seen,
                        )
                        .await;
                        cdp.note_dom_mutation(Some(&target.session));
                        last = Seen::waiting(
                            Step::Stable,
                            "DOM mutated during closed-root verification",
                        );
                        if !sleep_retry(&mut budget, clock, progress.as_ref()).await {
                            return Err(capture_deadline_err(request, last, budget.spent()));
                        }
                        continue;
                    }
                    seen = retried_reply.seen;
                } else {
                    if !sleep_retry(&mut budget, clock, progress.as_ref()).await {
                        return Err(capture_deadline_err(request, last, budget.spent()));
                    }
                    continue;
                }
            }
        }
        match seen {
            Seen::Captured { eval_handle } => {
                return Ok(CapturedElement {
                    target: Some(target.session),
                    frame: target.frame_id,
                    guard_context: frame_ctx,
                    guard_bundle: bundle,
                    eval_handle,
                });
            }
            Seen::Invalid { selector, message } => {
                return Err(locator::unparsed(selector.as_deref(), &message));
            }
            waiting @ Seen::Waiting { .. } => {
                last = waiting;
                shadow_probed = true;
            }
            other => return Err(mismatched(&other)),
        }
    }
}

/// Inputs for rechecking a frame-scoped wait observation against closed author
/// shadow roots (ADR 0121).
pub(super) struct FrameWaitRecheck<'a> {
    pub(super) cdp: &'a CdpPage,
    pub(super) checking: &'a Reads,
    pub(super) frame: &'a ChildFrameTarget,
    pub(super) wait: &'a Wait<'a>,
    pub(super) step: Step,
    pub(super) bounds: check::WaitBounds,
    pub(super) sync_closed: bool,
}

/// Outcome of [`recheck_frame_wait_closed_roots`].
pub(super) enum FrameWaitRecheckOutcome {
    /// Verified or updated wait observation.
    Seen(Seen),
    /// Outer wait budget expired during sync or recheck; carries the last seen
    /// observation so [`timeout_seen`] can preserve `Step::Unique`.
    TimedOut(Seen),
}

/// Synchronizes and rechecks closed author shadow roots for a single-frame or
/// detached frame-scoped wait observation, failing closed on sync failure,
/// vanished frame context, or back-to-back DOM mutation.
pub(super) async fn recheck_frame_wait_closed_roots(
    recheck: &FrameWaitRecheck<'_>,
    ctx: i64,
    ctx_changed: bool,
    pre_sync: SyncResult,
    reply: GuardReply,
    budget: &mut Option<ActionBudget>,
) -> Result<FrameWaitRecheckOutcome, CallError> {
    let FrameWaitRecheck {
        cdp,
        frame,
        step,
        sync_closed,
        ..
    } = *recheck;
    let mutated_since = ctx_changed
        || reply.mutated_since_sync(pre_sync, cdp.closed_shadow_epoch(Some(&frame.session)));
    let s = reply.seen;
    if !sync_closed || matches!(s, Seen::Invalid { .. }) {
        if reply.dom_mutated {
            cdp.invalidate_closed_shadow_roots(Some(&frame.session));
        }
        return Ok(FrameWaitRecheckOutcome::Seen(s));
    }
    let needs_unmutated_probe = !pre_sync.probed()
        && if matches!(step, Step::Hidden | Step::Detached) {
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
    if !(mutated_since || needs_unmutated_probe) {
        return Ok(FrameWaitRecheckOutcome::Seen(s));
    }
    if mutated_since {
        cdp.note_dom_mutation(Some(&frame.session));
    }
    let Some(synced) = run_with_budget(
        budget,
        cdp.sync_frame_closed_shadow_roots(
            &frame.session,
            &frame.frame_id,
            ctx,
            SyncMode::AfterMiss,
        ),
    )
    .await
    else {
        return Ok(FrameWaitRecheckOutcome::TimedOut(s));
    };
    if synced.failed_sync() {
        return Ok(FrameWaitRecheckOutcome::Seen(
            if mutated_since || matches!(s, Seen::Ready { .. }) {
                Seen::waiting(step, "closed-root verification failed; retrying")
            } else {
                s
            },
        ));
    }
    if !synced.present() {
        return Ok(FrameWaitRecheckOutcome::Seen(s));
    }
    recheck_frame_wait_probe(recheck, synced, s, budget).await
}

/// Runs a zero-slice guard probe inside `recheck.frame` after closed shadow
/// roots were synced, rejecting a `Ready` observation if another DOM/epoch
/// mutation raced during verification.
async fn recheck_frame_wait_probe(
    recheck: &FrameWaitRecheck<'_>,
    synced: SyncResult,
    fallback: Seen,
    budget: &mut Option<ActionBudget>,
) -> Result<FrameWaitRecheckOutcome, CallError> {
    let FrameWaitRecheck {
        cdp,
        checking,
        frame,
        wait,
        step,
        bounds,
        ..
    } = *recheck;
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
    let Some(retried) = run_with_budget(
        budget,
        checking.call_guard_in_frame::<_, GuardReply>(
            (&frame.session, &frame.frame_id),
            &GUARD_BUNDLE,
            CALL_CHECK,
            &probe,
            wait.operation,
        ),
    )
    .await
    else {
        return Ok(FrameWaitRecheckOutcome::TimedOut(fallback));
    };
    let Some((_, retried)) = retried? else {
        return Ok(FrameWaitRecheckOutcome::Seen(Seen::waiting(
            step,
            "frame document went during closed-root verification",
        )));
    };
    if matches!(retried.seen, Seen::Ready { .. })
        && retried.mutated_since_sync(synced, cdp.closed_shadow_epoch(Some(&frame.session)))
    {
        cdp.note_dom_mutation(Some(&frame.session));
        return Ok(FrameWaitRecheckOutcome::Seen(Seen::waiting(
            step,
            "DOM mutated during closed-root verification",
        )));
    }
    Ok(FrameWaitRecheckOutcome::Seen(retried.seen))
}
