//! Frame locator resolution and frame-scoped guard execution across
//! same-origin and out-of-process frames (ADR 0085; ticket #3285).
//!
//! Resolves an ordered chain of [`LocatorFrame`] hops into concrete
//! [`ChildFrameTarget`] values using each enclosing frame's kept guard bundle
//! (`frameOwner` / `frameMatchAt`), `DOM.describeNode`, and `PageWorlds`'
//! out-of-process iframe registry, then runs guard checks, waits, questions,
//! and counts strictly inside those frames without falling back to the main
//! frame or unrelated sibling frames.
//!
//! Size: one concern — frame-locator hop resolution and frame-scoped guard
//! check/wait/ask/count dispatch sharing one `FrameTargets` resolution model
//! and bounded deadline handling.

use std::collections::BTreeSet;
use std::time::Duration;

use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::runs::Progress;
use goodfetch_protocol::connection::Form;
use goodfetch_protocol::page::LocatorFrame;
use serde::Serialize;

use super::check::{
    self, CALL_CHECK, CALL_FRAME_MATCH_AT, CALL_FRAME_OWNER, CheckExtras, FrameMatchAtArgument,
    GUARD_BUNDLE, Seen, Step, Target, frame_owner_argument,
};
use super::{
    ActionBudget, CheckOutcome, Landed, Question, RECHECK, SLICE, Wait, interpret_answer,
    mismatched, sleep_window, target_not_unique_now, wait_deadline_error,
};
use crate::cdp::driver::PageDriver;
use crate::cdp::{CdpPage, ChildFrameTarget, RawHandleOutcome};
use crate::errors::Unanswered;
use crate::locator::{self, LocatorRef};
use crate::page_owner::PageOwner;
use crate::page_reads::{Reads, Turn};
use serde::Deserialize;

/// Outcome of resolving a [`LocatorFrame`] chain against the page's current
/// frame tree and out-of-process iframe targets.
pub(crate) enum FrameTargets {
    /// One or more resolved frames ready to query or act inside.
    Frames(Vec<ChildFrameTarget>),
    /// No frame matched one of the hops, with a human-readable observation.
    Empty(String),
    /// In strict mode, an `Owner` hop matched more than one element.
    Ambiguous(Vec<String>),
    /// An `Owner` hop's CSS selector or XPath expression failed to parse in
    /// the page.
    Invalid {
        selector: Option<String>,
        message: String,
    },
}

#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum OwnerMeta {
    Invalid {
        #[serde(default)]
        selector: Option<String>,
        message: String,
    },
    Many {
        count: usize,
        #[serde(default)]
        token: Option<u64>,
        matches: Vec<String>,
    },
}

/// Resolves `frames` starting from the page's main frame across same-origin
/// iframes and cross-origin out-of-process iframes (OOPIFs).
///
/// When `strict` is `true`, an `Owner` hop that matches more than one element
/// inside an enclosing frame returns [`FrameTargets::Ambiguous`]. When
/// `strict` is `false` (for `count`, `wait_for_count`, and `evaluate_all`),
/// every matched frame owner element is entered.
#[expect(
    clippy::too_many_lines,
    reason = "single frame-hop traversal handling Any, Owner, closed-shadow retry, and multi-match expansion"
)]
pub(crate) async fn resolve(
    cdp: &CdpPage,
    reads: &Reads,
    frames: &[LocatorFrame],
    test_id_attribute: &str,
    operation: &'static str,
    strict: bool,
) -> Result<FrameTargets, CallError> {
    let mut current = vec![cdp.main_frame_target()];

    for hop in frames {
        match hop {
            LocatorFrame::Any => {
                let mut next = Vec::new();
                let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
                for parent in &current {
                    for descendant in cdp.descendant_frames(parent).await {
                        if seen.insert((descendant.session.0.clone(), descendant.frame_id.clone()))
                        {
                            next.push(descendant);
                        }
                    }
                }
                if next.is_empty() {
                    return Ok(FrameTargets::Empty(
                        "no child frame is attached to the page".to_owned(),
                    ));
                }
                current = next;
            }
            LocatorFrame::Owner { locator: owner } => {
                let arg = frame_owner_argument(
                    (&owner.selector, owner.by.as_ref(), &owner.steps),
                    test_id_attribute,
                    !strict,
                );
                let mut next = Vec::new();
                let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
                let mut ambiguous: Vec<String> = Vec::new();
                let mut non_frame: Option<String> = None;

                for parent in &current {
                    let Some((ctx, mut outcome)) = reads
                        .call_guard_raw_in_frame(
                            (&parent.session, &parent.frame_id),
                            &GUARD_BUNDLE,
                            CALL_FRAME_OWNER,
                            &arg,
                            operation,
                        )
                        .await?
                    else {
                        continue;
                    };
                    if matches!(outcome, RawHandleOutcome::Empty)
                        && cdp.sync_closed_shadow_roots(&parent.session, ctx).await
                        && let Some((_, retried)) = reads
                            .call_guard_raw_in_frame(
                                (&parent.session, &parent.frame_id),
                                &GUARD_BUNDLE,
                                CALL_FRAME_OWNER,
                                &arg,
                                operation,
                            )
                            .await?
                    {
                        outcome = retried;
                    }
                    match outcome {
                        RawHandleOutcome::Empty => {}
                        RawHandleOutcome::Node(object_id) => {
                            if let Some(described) = cdp
                                .describe_frame_owner_element(&parent.session, object_id)
                                .await
                            {
                                if let Some(child_frame_id) = described.frame_id {
                                    let child =
                                        cdp.child_frame_for_id(parent, child_frame_id).await;
                                    if seen
                                        .insert((child.session.0.clone(), child.frame_id.clone()))
                                    {
                                        next.push(child);
                                    }
                                } else {
                                    non_frame = Some(format!(
                                        "matched <{}> has no content frame",
                                        described.local_name
                                    ));
                                }
                            }
                        }
                        RawHandleOutcome::Text(json_text) => {
                            let Ok(meta) = serde_json::from_str::<OwnerMeta>(&json_text) else {
                                continue;
                            };
                            match meta {
                                OwnerMeta::Invalid { selector, message } => {
                                    return Ok(FrameTargets::Invalid { selector, message });
                                }
                                OwnerMeta::Many {
                                    count,
                                    token,
                                    matches,
                                } => {
                                    if strict {
                                        ambiguous.extend(matches);
                                    } else if let Some(token) = token {
                                        for index in 0..count {
                                            let match_arg = FrameMatchAtArgument {
                                                token,
                                                index,
                                                release: index + 1 == count,
                                            };
                                            let Some((_, RawHandleOutcome::Node(object_id))) =
                                                reads
                                                    .call_guard_raw_in_frame(
                                                        (&parent.session, &parent.frame_id),
                                                        &GUARD_BUNDLE,
                                                        CALL_FRAME_MATCH_AT,
                                                        &match_arg,
                                                        operation,
                                                    )
                                                    .await?
                                            else {
                                                continue;
                                            };
                                            if let Some(described) = cdp
                                                .describe_frame_owner_element(
                                                    &parent.session,
                                                    object_id,
                                                )
                                                .await
                                                && let Some(child_frame_id) = described.frame_id
                                            {
                                                let child = cdp
                                                    .child_frame_for_id(parent, child_frame_id)
                                                    .await;
                                                if seen.insert((
                                                    child.session.0.clone(),
                                                    child.frame_id.clone(),
                                                )) {
                                                    next.push(child);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                if strict && !ambiguous.is_empty() {
                    return Ok(FrameTargets::Ambiguous(ambiguous));
                }
                if next.is_empty() {
                    return Ok(FrameTargets::Empty(non_frame.unwrap_or_else(|| {
                        "no frame matches the frame locator".to_owned()
                    })));
                }
                current = next;
            }
        }
    }

    Ok(FrameTargets::Frames(current))
}

/// Counts matches of `locator` in each candidate frame, returning the frames
/// with at least one match paired with their match counts, or `Err` on a
/// selector parse error or browser failure.
pub(crate) async fn matching_frames(
    cdp: &CdpPage,
    reads: &Reads,
    candidates: &[ChildFrameTarget],
    locator: LocatorRef<'_>,
    test_id_attribute: &str,
    operation: &'static str,
) -> Result<Vec<(ChildFrameTarget, u64)>, CallError> {
    let arg = check::wait_argument(
        (locator.selector, locator.by, locator.steps),
        "count_now",
        (None, None),
        Duration::ZERO,
        test_id_attribute,
    );
    let mut matched = Vec::new();
    let mut zero_frames = Vec::new();
    for frame in candidates {
        let Some((ctx, seen)) = reads
            .call_guard_in_frame::<_, Seen>(
                (&frame.session, &frame.frame_id),
                &GUARD_BUNDLE,
                CALL_CHECK,
                &arg,
                operation,
            )
            .await?
        else {
            continue;
        };
        match seen {
            Seen::Count { count } if count > 0 => matched.push((frame.clone(), count)),
            Seen::Count { .. } => zero_frames.push((frame, ctx)),
            Seen::Invalid { selector, message } => {
                return Err(locator::unparsed(selector.as_deref(), &message));
            }
            other => return Err(mismatched(&other)),
        }
    }
    if matched.is_empty() {
        for (frame, ctx) in zero_frames {
            if !cdp.sync_closed_shadow_roots(&frame.session, ctx).await {
                continue;
            }
            if let Some((_, Seen::Count { count })) = reads
                .call_guard_in_frame::<_, Seen>(
                    (&frame.session, &frame.frame_id),
                    &GUARD_BUNDLE,
                    CALL_CHECK,
                    &arg,
                    operation,
                )
                .await?
                && count > 0
            {
                matched.push((frame.clone(), count));
            }
        }
    }
    Ok(matched)
}

/// Collects formatted HTML element descriptions for all matches of `locator`
/// across `frames`, for `target_not_unique` error details.
async fn describe_across(
    reads: &Reads,
    frames: &[ChildFrameTarget],
    locator: LocatorRef<'_>,
    test_id_attribute: &str,
    operation: &'static str,
) -> Result<Vec<String>, CallError> {
    let arg = check::wait_argument(
        (locator.selector, locator.by, locator.steps),
        "describe_matches",
        (None, None),
        Duration::ZERO,
        test_id_attribute,
    );
    let mut descriptions = Vec::new();
    for frame in frames {
        if let Some((_, Seen::Waiting { matches, .. })) = reads
            .call_guard_in_frame::<_, Seen>(
                (&frame.session, &frame.frame_id),
                &GUARD_BUNDLE,
                CALL_CHECK,
                &arg,
                operation,
            )
            .await?
        {
            descriptions.extend(matches);
        }
    }
    Ok(descriptions)
}

/// Builds a `target_not_unique` error listing every element matched across
/// `frames` for `locator`, spelled in `form`.
pub(crate) async fn target_not_unique_across(
    reads: &Reads,
    frames: &[ChildFrameTarget],
    locator: LocatorRef<'_>,
    test_id_attribute: &str,
    operation: &'static str,
    form: Form,
) -> Result<CallError, CallError> {
    let descriptions =
        describe_across(reads, frames, locator, test_id_attribute, operation).await?;
    Ok(target_not_unique_now(form, locator, descriptions))
}

/// Runs one check of a frame-scoped action (`!locator.frames.is_empty()`) for
/// `guard::attempt` or `guard::drag`, resolving the frame chain, translating
/// pointer coordinates to main-viewport space, and focusing `turn` onto the
/// target frame.
#[expect(
    clippy::too_many_arguments,
    reason = "shares attempt/drag check context without allocating an intermediate request struct"
)]
#[expect(
    clippy::too_many_lines,
    reason = "handles single-frame check, closed-shadow retry, coordinate translation, and multi-frame Any uniqueness"
)]
pub(super) async fn check_action<A: Serialize + Sync>(
    page: &PageDriver,
    turn: &mut Turn,
    locator: LocatorRef<'_>,
    operation: &'static str,
    test_id_attribute: &str,
    (kind, human_scroll, extras): (&str, bool, CheckExtras<'_>),
    argument: &A,
    budget: &mut ActionBudget,
    (clock, progress, remaining): (&Clock, Option<&Progress>, Duration),
    answered: &mut bool,
) -> Result<CheckOutcome, CallError> {
    let cdp = CdpPage::of(page);
    let reads = Reads::of(cdp.clone());
    let Some(resolved) = budget
        .run_before_deadline(resolve(
            &cdp,
            &reads,
            locator.frames,
            test_id_attribute,
            operation,
            true,
        ))
        .await
    else {
        return Ok(CheckOutcome::TimedOut);
    };
    let target = match resolved? {
        FrameTargets::Invalid { selector, message } => {
            *answered = true;
            return Ok(CheckOutcome::Seen(Seen::Invalid { selector, message }));
        }
        FrameTargets::Ambiguous(matches) => {
            *answered = true;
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
            *answered = true;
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
                    locator,
                    test_id_attribute,
                    operation,
                ))
                .await
            else {
                return Ok(CheckOutcome::TimedOut);
            };
            let matched = matched_res?;
            let total: u64 = matched.iter().map(|(_, count)| *count).sum();
            if total == 0 {
                *answered = true;
                let _ = budget
                    .run_before_deadline(sleep_window(clock, progress, RECHECK.min(remaining)))
                    .await;
                return Ok(CheckOutcome::Seen(Seen::waiting(
                    Step::Attached,
                    "no element matches in any frame",
                )));
            }
            let ambiguous_match = if kind == "scroll" {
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
                        locator,
                        test_id_attribute,
                        operation,
                    ))
                    .await
                else {
                    return Ok(CheckOutcome::TimedOut);
                };
                let descriptions = descriptions?;
                *answered = true;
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

    let check_result = if *answered {
        let grace = remaining.saturating_add(super::CHECK_GRACE);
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
        return Ok(CheckOutcome::TimedOut);
    };
    let (ctx, mut seen) = match check_result {
        Ok(Some((ctx, seen))) => {
            *answered = true;
            (ctx, seen)
        }
        Ok(None) => return Err(super::no_value()),
        Err(Unanswered::WorldGone) => {
            let _ = budget
                .run_before_deadline(sleep_window(clock, progress, RECHECK.min(remaining)))
                .await;
            return Ok(CheckOutcome::WorldGone);
        }
        Err(Unanswered::Failed(error)) => return Err(error),
    };

    // Closed shadow root fallback inside this specific target frame only.
    if matches!(
        seen,
        Seen::Waiting {
            step: Step::Attached,
            ..
        }
    ) {
        let Some(synced) = budget
            .run_before_deadline(cdp.sync_closed_shadow_roots(&target.session, ctx))
            .await
        else {
            return Ok(CheckOutcome::TimedOut);
        };
        if synced {
            let probe_arg = check::argument(
                Target::Locator(locator.selector, locator.by, locator.steps),
                kind,
                Duration::ZERO,
                human_scroll,
                test_id_attribute,
                extras,
            );
            let Some(retried_res) = budget
                .run_before_deadline(turn.check_in_frame::<_, Seen>(
                    (&target.session, &target.frame_id),
                    &GUARD_BUNDLE,
                    CALL_CHECK,
                    &probe_arg,
                ))
                .await
            else {
                return Ok(CheckOutcome::TimedOut);
            };
            if let Ok(Some((_, retried))) = retried_res {
                seen = retried;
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
                turn.focus_child_frame(target.session, target.frame_id, ctx);
                let _ = turn
                    .call_guard_no_args::<Landed>(&GUARD_BUNDLE, super::CALL_DISARM, false)
                    .await;
                return Ok(CheckOutcome::TimedOut);
            };
            let Some((ox, oy)) = offset else {
                turn.focus_child_frame(target.session, target.frame_id, ctx);
                let _ = turn
                    .call_guard_no_args::<Landed>(&GUARD_BUNDLE, super::CALL_DISARM, false)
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
                turn.focus_child_frame(target.session, target.frame_id, ctx);
                let _ = turn
                    .call_guard_no_args::<Landed>(&GUARD_BUNDLE, super::CALL_DISARM, false)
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
            let Some(offset) = budget
                .run_before_deadline(cdp.child_frame_offset(&target.owner_chain))
                .await
            else {
                return Ok(CheckOutcome::TimedOut);
            };
            let Some((ox, oy)) = offset else {
                let _ = budget
                    .run_before_deadline(sleep_window(clock, progress, RECHECK.min(remaining)))
                    .await;
                return Ok(CheckOutcome::Seen(Seen::waiting(
                    Step::Visible,
                    "the frame's owner element is not visible",
                )));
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

    turn.focus_child_frame(target.session, target.frame_id, ctx);
    Ok(CheckOutcome::Seen(seen))
}

/// Frame-scoped implementation of `guard::wait` (`locator.wait_for` and
/// `locator.wait_for_count`) when `!wait.locator.frames.is_empty()`.
#[expect(
    clippy::too_many_lines,
    reason = "handles Count, Hidden/Detached, and Attached/Visible wait loops across resolved frames"
)]
pub(super) async fn wait(
    page: &PageDriver,
    wait: &Wait<'_>,
    step: Step,
    bounds: (Option<u64>, Option<u64>),
    clock: &Clock,
) -> Result<super::Waited, CallError> {
    let window_left = wait.window.as_ref().map(super::Window::left);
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
    let checking = wait
        .owner
        .reads(cdp.clone())
        .await?
        .counting(Row::ActionCheckCommands);
    let slice = window_left.map_or(SLICE, |left| left.min(SLICE));
    let strict = step != Step::Count;

    loop {
        if window_left.is_some_and(|left| left.is_zero()) {
            return Err(wait_deadline_error(wait, last));
        }
        let resolved = tokio::select! {
            biased;
            res = resolve(&cdp, &checking, wait.locator.frames, wait.test_id_attribute, wait.operation, strict) => res?,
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
                    let in_bounds = bounds.0.is_none_or(|min| min == 0);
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
                    res = matching_frames(&cdp, &checking, &frames, wait.locator, wait.test_id_attribute, wait.operation) => res?,
                    () = &mut expired => return Err(wait_deadline_error(wait, last)),
                };
                let total: u64 = matched.iter().map(|(_, count)| *count).sum();
                let in_bounds = bounds.0.is_none_or(|min| total >= min)
                    && bounds.1.is_none_or(|max| total <= max);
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
                    (wait.locator.selector, wait.locator.by, wait.locator.steps),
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
                                synced = cdp.sync_closed_shadow_roots(&frame.session, ctx) => synced,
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
                    (wait.locator.selector, wait.locator.by, wait.locator.steps),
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
                                synced = cdp.sync_closed_shadow_roots(&frame.session, ctx) => synced,
                                () = &mut expired => return Err(wait_deadline_error(wait, last)),
                            };
                            if synced {
                                let probe = check::wait_argument(
                                    (wait.locator.selector, wait.locator.by, wait.locator.steps),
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
                    res = matching_frames(&cdp, &checking, &frames, wait.locator, wait.test_id_attribute, wait.operation) => res?,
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
                        (wait.locator.selector, wait.locator.by, wait.locator.steps),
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
                    (super::Awaited::State(_), _) => Ok(super::Waited::State),
                    (super::Awaited::Count(_), Some(count)) => Ok(super::Waited::Count(count)),
                    (super::Awaited::Count(_), None) => Err(CallError::protocol(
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

/// Frame-scoped non-waiting strict question (`locator.is_visible`,
/// `locator.is_hidden`) when `!locator.frames.is_empty()`.
pub(super) async fn ask(
    page: &PageDriver,
    owner: &PageOwner,
    operation: &'static str,
    locator: LocatorRef<'_>,
    test_id_attribute: &str,
    form: Form,
    question: Question,
) -> Result<bool, CallError> {
    let cdp = CdpPage::of(page);
    let reads = owner.reads(cdp.clone()).await?;
    let frames = match resolve(
        &cdp,
        &reads,
        locator.frames,
        test_id_attribute,
        operation,
        true,
    )
    .await?
    {
        FrameTargets::Invalid { selector, message } => {
            return Err(locator::unparsed(selector.as_deref(), &message));
        }
        FrameTargets::Ambiguous(matches) => {
            return Err(target_not_unique_now(form, locator, matches));
        }
        FrameTargets::Empty(_) => return Ok(question.when_missing()),
        FrameTargets::Frames(frames) => frames,
    };

    let matched =
        matching_frames(&cdp, &reads, &frames, locator, test_id_attribute, operation).await?;
    let total: u64 = matched.iter().map(|(_, count)| *count).sum();
    if total == 0 {
        return Ok(question.when_missing());
    }
    if total > 1 {
        let matching_list: Vec<ChildFrameTarget> =
            matched.into_iter().map(|(frame, _)| frame).collect();
        let descriptions = describe_across(
            &reads,
            &matching_list,
            locator,
            test_id_attribute,
            operation,
        )
        .await?;
        return Err(target_not_unique_now(form, locator, descriptions));
    }

    let frame = &matched[0].0;
    let arg = check::wait_argument(
        (locator.selector, locator.by, locator.steps),
        question.action_name(),
        (None, None),
        Duration::ZERO,
        test_id_attribute,
    );
    let Some((_, seen)) = reads
        .call_guard_in_frame::<_, Seen>(
            (&frame.session, &frame.frame_id),
            &GUARD_BUNDLE,
            CALL_CHECK,
            &arg,
            operation,
        )
        .await?
    else {
        return Ok(question.when_missing());
    };
    interpret_answer(seen, form, locator)
}

/// Frame-scoped non-waiting element count (`locator.count`) when
/// `!locator.frames.is_empty()`.
pub(super) async fn count(
    page: &PageDriver,
    owner: &PageOwner,
    operation: &'static str,
    locator: LocatorRef<'_>,
    test_id_attribute: &str,
) -> Result<u64, CallError> {
    let cdp = CdpPage::of(page);
    let reads = owner.reads(cdp.clone()).await?;
    let frames = match resolve(
        &cdp,
        &reads,
        locator.frames,
        test_id_attribute,
        operation,
        false,
    )
    .await?
    {
        FrameTargets::Invalid { selector, message } => {
            return Err(locator::unparsed(selector.as_deref(), &message));
        }
        FrameTargets::Empty(_) | FrameTargets::Ambiguous(_) => return Ok(0),
        FrameTargets::Frames(frames) => frames,
    };
    let matched =
        matching_frames(&cdp, &reads, &frames, locator, test_id_attribute, operation).await?;
    Ok(matched
        .iter()
        .fold(0u64, |acc, (_, count)| acc.saturating_add(*count)))
}

/// Computes the wheel-scroll anchor in main-viewport CSS pixels over a child
/// frame's visible region.
fn visible_frame_center(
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
