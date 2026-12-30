//! One-round-trip locator getters, state questions, and `all*` reads (ADRs
//! 0085, 0121, and 0140; ticket #3281).
//!
//! Every read executes through [`crate::page_reads::Reads`] (`call_guard` /
//! `call_guard_in_frame`) on the guard world's kept bundle handle (`CALL_READ`),
//! costing one CDP command and zero extra world creations past a document's
//! first read, never scrolling the page, and never taking a Gesture turn.
//! Multi-element `all*` reads return at once without waiting; single-element
//! getters and state questions wait for a unique match under `timeout.action`,
//! follow `<label>` where ADR 0085 specifies, fail immediately with
//! `target_unsupported` on wrong-kind targets, and reach open/closed author
//! shadow roots and same-origin/cross-origin child frames.

use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::mask::{Masks, Scope};
use goodfetch_engine::runs::Progress;
use goodfetch_protocol::connection::{DEADLINE_EXCEEDED, DeadlineExceededDetails, Form};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::locator_reads::BoundingBox;

use super::check::{self, CALL_READ, GUARD_BUNDLE, LocatorQueryRef, ReadOutcome, Step};
use super::frames::{self, FrameTargets};
use super::{RECHECK, sleep_window, target_not_unique_at_deadline, target_unsupported};
use crate::cdp::{ChildFrameTarget, SyncMode};
use crate::locator::{self, LocatorRef};
use crate::page_owner::PageOwner;
use crate::page_reads::Reads;

/// Cap on one `read.js` in-page wait slice so Rust promptly re-syncs
/// dynamically attached closed author shadow roots (just above
/// `ClosedShadowCache`'s 150 ms initial miss backoff) and refreshes
/// `PendingRead` before short `timeout.action` deadlines expire.
const READ_SLICE: Duration = Duration::from_millis(155);

/// Multi-element non-waiting `all*` read kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MultiReadKind {
    /// `locator.all_text_contents`.
    AllTextContents,
    /// `locator.all_inner_texts`.
    AllInnerTexts,
}

impl MultiReadKind {
    const fn js_name(self) -> &'static str {
        match self {
            Self::AllTextContents => "all_text_contents",
            Self::AllInnerTexts => "all_inner_texts",
        }
    }
}

/// Single-element waiting getter or state question kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SingleReadKind<'a> {
    TextContent,
    InnerText,
    InnerHtml,
    InputValue,
    GetAttribute(&'a str),
    BoundingBox,
    IsEnabled,
    IsDisabled,
    IsChecked,
    IsEditable,
}

impl<'a> SingleReadKind<'a> {
    const fn js_name(self) -> &'static str {
        match self {
            Self::TextContent => "text_content",
            Self::InnerText => "inner_text",
            Self::InnerHtml => "inner_html",
            Self::InputValue => "input_value",
            Self::GetAttribute(_) => "get_attribute",
            Self::BoundingBox => "bounding_box",
            Self::IsEnabled => "is_enabled",
            Self::IsDisabled => "is_disabled",
            Self::IsChecked => "is_checked",
            Self::IsEditable => "is_editable",
        }
    }

    const fn attr_name(self) -> Option<&'a str> {
        match self {
            Self::GetAttribute(name) => Some(name),
            _ => None,
        }
    }
}

/// Typed answer returned by [`read_one`].
#[derive(Debug)]
pub(crate) enum ReadValue {
    String(String),
    OptionalString(Option<String>),
    BoundingBox(Option<BoundingBox>),
    Bool(bool),
}

/// Context for one single-element waiting locator read.
pub(crate) struct SingleReadRequest<'a> {
    pub(crate) owner: &'a PageOwner,
    pub(crate) operation: &'static str,
    pub(crate) locator: LocatorRef<'a>,
    pub(crate) test_id_attribute: &'a str,
    pub(crate) form: Form,
    pub(crate) kind: SingleReadKind<'a>,
    pub(crate) deadline: &'a Deadline,
    pub(crate) spent: Duration,
    pub(crate) clock: &'a Clock,
    pub(crate) progress: &'a Progress,
    pub(crate) masks: &'a Masks,
}

/// Evaluates `locator.all_text_contents` or `locator.all_inner_texts` in one
/// page read through [`Reads`], returning immediately (`[]` when absent),
/// never waiting, never raising `target_not_unique`, and never scrolling.
///
/// # Cancel safety
///
/// Dropping this future at any await point leaves no gesture turn,
/// interception listener, or residual page waiter behind; reads execute
/// outside any gesture turn and never mutate page state.
///
async fn read_all_main(
    reads: &crate::page_reads::Reads,
    arg: &check::ReadArgument<'_>,
    operation: &'static str,
) -> Result<Vec<String>, CallError> {
    let Some(mut outcome) = reads
        .call_guard::<_, ReadOutcome>(&GUARD_BUNDLE, &CALL_READ, arg, operation)
        .await?
    else {
        return Ok(Vec::new());
    };
    if matches!(&outcome, ReadOutcome::Strings { values } if values.is_empty()) {
        let cdp = reads.cdp();
        if let Ok(main_ctx) = cdp.main_guard_world().await
            && cdp
                .sync_main_closed_shadow_roots(main_ctx, SyncMode::Cached)
                .await
                .present()
            && let Some(retried) = reads
                .call_guard::<_, ReadOutcome>(&GUARD_BUNDLE, &CALL_READ, arg, operation)
                .await?
        {
            outcome = retried;
        }
    }
    match outcome {
        ReadOutcome::Strings { values } => Ok(values),
        ReadOutcome::Invalid { selector, message } => {
            Err(locator::unparsed(selector.as_deref(), &message))
        }
        other => Err(unexpected_outcome(operation, &other)),
    }
}

/// # Errors
///
/// Returns `selector_invalid` when the locator fails validation or parsing in
/// the page, or the browser/protocol failure mapped to `operation`.
pub(crate) async fn read_all(
    owner: &PageOwner,
    operation: &'static str,
    locator: LocatorRef<'_>,
    test_id_attribute: &str,
    kind: MultiReadKind,
) -> Result<Vec<String>, CallError> {
    locator::validate(locator)?;
    let reads = owner.reads().await?;
    let query = LocatorQueryRef::new(locator.selector, locator.by, locator.steps);
    let arg = check::read_argument(
        query,
        kind.js_name(),
        None,
        Duration::ZERO,
        test_id_attribute,
    );

    if locator.frames.is_empty() {
        return read_all_main(&reads, &arg, operation).await;
    }

    let cdp = reads.cdp();
    let frames = match frames::resolve(
        cdp,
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
        FrameTargets::Empty(_) | FrameTargets::Ambiguous(_) => return Ok(Vec::new()),
        FrameTargets::Frames(frames) => frames,
    };

    let mut values = Vec::new();
    for frame in &frames {
        let Some((ctx, mut outcome)) = reads
            .call_guard_in_frame::<_, ReadOutcome>(
                (&frame.session, &frame.frame_id),
                &GUARD_BUNDLE,
                &CALL_READ,
                &arg,
                operation,
            )
            .await?
        else {
            continue;
        };
        if matches!(&outcome, ReadOutcome::Strings { values } if values.is_empty())
            && cdp
                .sync_frame_closed_shadow_roots(
                    &frame.session,
                    &frame.frame_id,
                    ctx,
                    SyncMode::Cached,
                )
                .await
                .present()
            && let Some((_, retried)) = reads
                .call_guard_in_frame::<_, ReadOutcome>(
                    (&frame.session, &frame.frame_id),
                    &GUARD_BUNDLE,
                    &CALL_READ,
                    &arg,
                    operation,
                )
                .await?
        {
            outcome = retried;
        }
        match outcome {
            ReadOutcome::Strings {
                values: frame_values,
            } => values.extend(frame_values),
            ReadOutcome::Invalid { selector, message } => {
                return Err(locator::unparsed(selector.as_deref(), &message));
            }
            other => return Err(unexpected_outcome(operation, &other)),
        }
    }
    Ok(values)
}

/// Last waiting observation kept for deadline reporting.
struct PendingRead {
    step: Step,
    observed: String,
    matches: Vec<String>,
}

impl Default for PendingRead {
    fn default() -> Self {
        Self {
            step: Step::Attached,
            observed: "no element matches".to_owned(),
            matches: Vec::new(),
        }
    }
}

/// Evaluates a single-element getter or state question through [`Reads`],
/// returning immediately in one round trip when a unique match is present, or
/// waiting up to `timeout.action` (pauses excluded) while raising
/// `target_unsupported` immediately on wrong-kind targets and
/// `target_not_unique` / `deadline_exceeded` at the deadline.
///
/// # Cancel safety
///
/// Dropping this future at any await point leaves no gesture turn,
/// interception listener, or residual page waiter behind: each in-page probe
/// is a read-only `Runtime.callFunctionOn` bounded by [`READ_SLICE`] and runs
/// outside any gesture turn.
///
/// # Errors
///
/// Returns `selector_invalid` on an unparsable locator, `target_unsupported`
/// immediately on a wrong-kind target (`input_value`, `is_checked`),
/// `target_not_unique` at the deadline on persistent ambiguity,
/// `deadline_exceeded` when no unique match attaches before the deadline, or
/// the browser/protocol failure mapped to `request.operation`.
pub(crate) async fn read_one(request: SingleReadRequest<'_>) -> Result<ReadValue, CallError> {
    locator::validate(request.locator)?;
    let reads = request.owner.reads().await?;
    let remaining = request.deadline.duration().saturating_sub(request.spent);
    let mut expired = std::pin::pin!(sleep_window(
        request.clock,
        Some(request.progress),
        remaining
    ));
    let query = LocatorQueryRef::new(
        request.locator.selector,
        request.locator.by,
        request.locator.steps,
    );
    let slice = remaining.min(READ_SLICE);
    let mut last = PendingRead::default();
    let mut isolated_probed = false;

    loop {
        let probed = if request.locator.frames.is_empty() {
            tokio::select! {
                biased;
                res = probe_main_once(
                    &reads,
                    query,
                    &request,
                    slice,
                    &mut isolated_probed,
                ) => res?,
                () = &mut expired => return Err(deadline_error(&request, last)),
            }
        } else {
            tokio::select! {
                biased;
                res = Box::pin(probe_frame_once(
                    &reads,
                    query,
                    &request,
                    slice,
                    &mut isolated_probed,
                )) => res?,
                () = &mut expired => return Err(deadline_error(&request, last)),
            }
        };

        let Some(outcome) = probed else {
            isolated_probed = false;
            if remaining.is_zero() {
                return Err(deadline_error(&request, last));
            }
            tokio::select! {
                biased;
                () = request.clock.sleep(RECHECK.min(remaining)) => {}
                () = &mut expired => return Err(deadline_error(&request, last)),
            }
            continue;
        };

        match finish_outcome(outcome, &request)? {
            std::ops::ControlFlow::Break(value) => return Ok(value),
            std::ops::ControlFlow::Continue(waiting) => {
                last = waiting;
                if remaining.is_zero() {
                    return Err(deadline_error(&request, last));
                }
                if !request.locator.frames.is_empty() {
                    tokio::select! {
                        biased;
                        () = request.clock.sleep(RECHECK.min(remaining)) => {}
                        () = &mut expired => return Err(deadline_error(&request, last)),
                    }
                }
            }
        }
    }
}

/// Runs one main-frame read probe through `Reads::call_guard`, syncing closed
/// author shadow roots once on an `Attached` miss before retrying immediately.
async fn probe_main_once(
    reads: &Reads,
    query: LocatorQueryRef<'_>,
    request: &SingleReadRequest<'_>,
    slice: Duration,
    isolated_probed: &mut bool,
) -> Result<Option<ReadOutcome>, CallError> {
    let initial_slice = if *isolated_probed {
        slice
    } else {
        Duration::ZERO
    };
    let arg = check::read_argument(
        query,
        request.kind.js_name(),
        request.kind.attr_name(),
        initial_slice,
        request.test_id_attribute,
    );
    let Some(mut outcome) = reads
        .call_guard::<_, ReadOutcome>(&GUARD_BUNDLE, &CALL_READ, &arg, request.operation)
        .await?
    else {
        return Ok(None);
    };

    if matches!(
        outcome,
        ReadOutcome::Waiting {
            step: Step::Attached,
            ..
        }
    ) {
        let sync_mode = SyncMode::from_probed(*isolated_probed);
        *isolated_probed = true;
        let cdp = reads.cdp();
        if let Ok(main_ctx) = cdp.main_guard_world().await
            && cdp
                .sync_main_closed_shadow_roots(main_ctx, sync_mode)
                .await
                .present()
        {
            let instant = check::read_argument(
                query,
                request.kind.js_name(),
                request.kind.attr_name(),
                Duration::ZERO,
                request.test_id_attribute,
            );
            let Some(retried) = reads
                .call_guard::<_, ReadOutcome>(
                    &GUARD_BUNDLE,
                    &CALL_READ,
                    &instant,
                    request.operation,
                )
                .await?
            else {
                return Ok(None);
            };
            outcome = retried;
        }
    } else if matches!(outcome, ReadOutcome::Waiting { .. }) {
        *isolated_probed = true;
    }

    Ok(Some(outcome))
}

/// Resolves a frame-scoped locator strictly to a single target frame or an
/// immediate waiting/invalid [`ReadOutcome`].
async fn resolve_single_frame_target(
    reads: &Reads,
    request: &SingleReadRequest<'_>,
    isolated_probed: &mut bool,
) -> Result<Result<ChildFrameTarget, ReadOutcome>, CallError> {
    let cdp = reads.cdp();
    let sync_mode = SyncMode::from_probed(*isolated_probed);
    match frames::resolve(
        cdp,
        reads,
        request.locator.frames,
        request.test_id_attribute,
        request.operation,
        true,
        sync_mode,
    )
    .await?
    {
        FrameTargets::Invalid { selector, message } => {
            Ok(Err(ReadOutcome::Invalid { selector, message }))
        }
        FrameTargets::Ambiguous(matches) => Ok(Err(ReadOutcome::Waiting {
            step: Step::Unique,
            observed: format!("{} frames match", matches.len()),
            matches,
        })),
        FrameTargets::Empty(observed) => {
            *isolated_probed = true;
            Ok(Err(ReadOutcome::Waiting {
                step: Step::Attached,
                observed,
                matches: Vec::new(),
            }))
        }
        FrameTargets::Frames(mut list) if list.len() == 1 => {
            Ok(Ok(list.pop().expect("invariant: checked list.len() == 1")))
        }
        FrameTargets::Frames(list) => {
            let matched = frames::matching_frames(
                cdp,
                reads,
                &list,
                request.locator,
                request.test_id_attribute,
                request.operation,
                sync_mode,
            )
            .await?;
            let total: u64 = matched.iter().map(|(_, count)| *count).sum();
            if total == 0 {
                *isolated_probed = true;
                return Ok(Err(ReadOutcome::Waiting {
                    step: Step::Attached,
                    observed: "no element matches in any frame".to_owned(),
                    matches: Vec::new(),
                }));
            }
            if total > 1 {
                let frames_list: Vec<ChildFrameTarget> =
                    matched.into_iter().map(|(frame, _)| frame).collect();
                let descriptions = frames::describe_across(
                    reads,
                    &frames_list,
                    request.locator,
                    request.test_id_attribute,
                    request.operation,
                )
                .await?;
                return Ok(Err(ReadOutcome::Waiting {
                    step: Step::Unique,
                    observed: format!("{total} elements match"),
                    matches: descriptions,
                }));
            }
            Ok(Ok(matched
                .into_iter()
                .next()
                .expect("invariant: total == 1 implies one matching frame")
                .0))
        }
    }
}

/// Runs one frame-scoped read probe through `Reads::call_guard_in_frame`,
/// translating `BoundingBox` into main-viewport coordinates for child frames.
async fn probe_frame_once(
    reads: &Reads,
    query: LocatorQueryRef<'_>,
    request: &SingleReadRequest<'_>,
    slice: Duration,
    isolated_probed: &mut bool,
) -> Result<Option<ReadOutcome>, CallError> {
    let cdp = reads.cdp();
    let target = match resolve_single_frame_target(reads, request, isolated_probed).await? {
        Ok(target) => target,
        Err(outcome) => return Ok(Some(outcome)),
    };

    let initial_slice = if *isolated_probed {
        slice
    } else {
        Duration::ZERO
    };
    let arg = check::read_argument(
        query,
        request.kind.js_name(),
        request.kind.attr_name(),
        initial_slice,
        request.test_id_attribute,
    );
    let Some((frame_ctx, mut outcome)) = reads
        .call_guard_in_frame::<_, ReadOutcome>(
            (&target.session, &target.frame_id),
            &GUARD_BUNDLE,
            &CALL_READ,
            &arg,
            request.operation,
        )
        .await?
    else {
        return Ok(None);
    };

    if matches!(
        outcome,
        ReadOutcome::Waiting {
            step: Step::Attached,
            ..
        }
    ) {
        let retry_mode = SyncMode::from_probed(*isolated_probed);
        *isolated_probed = true;
        if cdp
            .sync_frame_closed_shadow_roots(
                &target.session,
                &target.frame_id,
                frame_ctx,
                retry_mode,
            )
            .await
            .present()
        {
            let instant = check::read_argument(
                query,
                request.kind.js_name(),
                request.kind.attr_name(),
                Duration::ZERO,
                request.test_id_attribute,
            );
            let Some((_, retried)) = reads
                .call_guard_in_frame::<_, ReadOutcome>(
                    (&target.session, &target.frame_id),
                    &GUARD_BUNDLE,
                    &CALL_READ,
                    &instant,
                    request.operation,
                )
                .await?
            else {
                return Ok(None);
            };
            outcome = retried;
        }
    } else if matches!(outcome, ReadOutcome::Waiting { .. }) {
        *isolated_probed = true;
    }

    if let ReadOutcome::Box {
        value: Some(mut bbox),
    } = outcome
        && !target.owner_chain.is_empty()
    {
        outcome = match cdp.child_frame_offset_no_scroll(&target.owner_chain).await {
            Some((ox, oy)) => {
                bbox.x += ox;
                bbox.y += oy;
                ReadOutcome::Box { value: Some(bbox) }
            }
            None => ReadOutcome::Box { value: None },
        };
    }

    Ok(Some(outcome))
}

fn finish_outcome(
    outcome: ReadOutcome,
    request: &SingleReadRequest<'_>,
) -> Result<std::ops::ControlFlow<ReadValue, PendingRead>, CallError> {
    match outcome {
        ReadOutcome::String { value } => Ok(std::ops::ControlFlow::Break(ReadValue::String(value))),
        ReadOutcome::OptionalString { value } => Ok(std::ops::ControlFlow::Break(
            ReadValue::OptionalString(value),
        )),
        ReadOutcome::Box { value } => {
            Ok(std::ops::ControlFlow::Break(ReadValue::BoundingBox(value)))
        }
        ReadOutcome::Bool { value } => Ok(std::ops::ControlFlow::Break(ReadValue::Bool(value))),
        ReadOutcome::Unsupported { accepts, found } => {
            let masked = request.masks.apply(&found, Scope::Returned).into_owned();
            Err(target_unsupported(request.operation, accepts, masked))
        }
        ReadOutcome::Invalid { selector, message } => {
            Err(locator::unparsed(selector.as_deref(), &message))
        }
        ReadOutcome::Waiting {
            step,
            observed,
            matches,
        } => Ok(std::ops::ControlFlow::Continue(PendingRead {
            step,
            observed,
            matches,
        })),
        other @ ReadOutcome::Strings { .. } => Err(unexpected_outcome(request.operation, &other)),
    }
}

fn deadline_error(request: &SingleReadRequest<'_>, last: PendingRead) -> CallError {
    let limit = request.deadline.limit().clone();
    let elapsed = u64::try_from(request.deadline.duration().as_millis()).unwrap_or(u64::MAX);
    if last.step == Step::Unique {
        let masked: Vec<String> = last
            .matches
            .into_iter()
            .map(|entry| request.masks.apply(&entry, Scope::Returned).into_owned())
            .collect();
        return target_not_unique_at_deadline(
            request.form,
            request.locator,
            masked,
            limit,
            elapsed,
        );
    }
    let target = locator::render(request.form, request.locator, None);
    let observed = request
        .masks
        .apply(&last.observed, Scope::Returned)
        .into_owned();
    CallError::new(
        &DEADLINE_EXCEEDED,
        format!(
            "it waited for {target} to be {} until `{}` ({} ms, {}) passed: {observed}.",
            last.step.as_str(),
            limit.key,
            limit.value,
            limit.layer.as_str(),
        ),
        &DeadlineExceededDetails {
            limit,
            elapsed,
            waited_for: last.step.waited_for(),
            ended_by: None,
            observed: None,
        },
    )
}

fn unexpected_outcome(operation: &'static str, outcome: &ReadOutcome) -> CallError {
    CallError::protocol(
        ProtocolFailure::InternalError,
        format!("`{operation}` received unexpected guard read outcome: {outcome:?}"),
    )
}
