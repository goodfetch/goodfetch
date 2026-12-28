//! Frame locator resolution and frame-scoped guard execution across
//! same-origin and out-of-process frames (ADR 0085; ticket #3285).
//!
//! Resolves an ordered chain of [`LocatorFrame`] hops into concrete
//! [`ChildFrameTarget`] values using each enclosing frame's kept guard bundle
//! (`CALL_FRAME_OWNER` / `CALL_FRAME_MATCH_AT` via `resolve`),
//! `DOM.describeNode`, and `PageWorlds`'
//! out-of-process iframe registry, then runs guard checks, waits, questions,
//! and counts strictly inside those frames without falling back to the main
//! frame or unrelated sibling frames.

mod polling;

use std::collections::BTreeSet;
use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_protocol::connection::Form;
use goodfetch_protocol::page::LocatorFrame;
use serde::Deserialize;

pub(super) use self::polling::{
    FrameCheckContext, FrameCheckState, check_action, visible_frame_center, wait,
};

use super::check::{
    self, CALL_CHECK, CALL_FRAME_MATCH_AT, CALL_FRAME_OWNER, FrameMatchAtArgument, GUARD_BUNDLE,
    Seen, frame_owner_argument,
};
use super::{Question, interpret_answer, mismatched, target_not_unique_now};
use crate::cdp::driver::PageDriver;
use crate::cdp::{CdpPage, ChildFrameTarget, RawHandleOutcome, SyncMode};
use crate::locator::{self, LocatorRef};
use crate::page_owner::PageOwner;
use crate::page_reads::Reads;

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
    sync_mode: SyncMode,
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
                    check::LocatorQueryRef {
                        selector: &owner.selector,
                        by: owner.by.as_ref(),
                        steps: &owner.steps,
                    },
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
                        && cdp
                            .sync_closed_shadow_roots(&parent.session, ctx, sync_mode)
                            .await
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
    sync_mode: SyncMode,
) -> Result<Vec<(ChildFrameTarget, u64)>, CallError> {
    let arg = check::wait_argument(
        check::LocatorQueryRef {
            selector: locator.selector,
            by: locator.by,
            steps: locator.steps,
        },
        "count_now",
        check::WaitBounds::default(),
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
            if !cdp
                .sync_closed_shadow_roots(&frame.session, ctx, sync_mode)
                .await
            {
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
pub(crate) async fn describe_across(
    reads: &Reads,
    frames: &[ChildFrameTarget],
    locator: LocatorRef<'_>,
    test_id_attribute: &str,
    operation: &'static str,
) -> Result<Vec<String>, CallError> {
    let arg = check::wait_argument(
        check::LocatorQueryRef {
            selector: locator.selector,
            by: locator.by,
            steps: locator.steps,
        },
        "describe_matches",
        check::WaitBounds::default(),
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
        SyncMode::Cached,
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

    let matched = matching_frames(
        &cdp,
        &reads,
        &frames,
        locator,
        test_id_attribute,
        operation,
        SyncMode::Cached,
    )
    .await?;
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
        check::LocatorQueryRef {
            selector: locator.selector,
            by: locator.by,
            steps: locator.steps,
        },
        question.action_name(),
        check::WaitBounds::default(),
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
        SyncMode::Cached,
    )
    .await?
    {
        FrameTargets::Invalid { selector, message } => {
            return Err(locator::unparsed(selector.as_deref(), &message));
        }
        FrameTargets::Empty(_) | FrameTargets::Ambiguous(_) => return Ok(0),
        FrameTargets::Frames(frames) => frames,
    };
    let matched = matching_frames(
        &cdp,
        &reads,
        &frames,
        locator,
        test_id_attribute,
        operation,
        SyncMode::Cached,
    )
    .await?;
    Ok(matched
        .iter()
        .fold(0u64, |acc, (_, count)| acc.saturating_add(*count)))
}
