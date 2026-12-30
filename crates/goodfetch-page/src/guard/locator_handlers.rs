//! Guard integration for `page.add_locator_handler` (ADR 0085; ADR 0140 C2/C3;
//! pitfall B07): prepares inline main-frame handler queries for `check.js` so
//! registered handlers add zero extra CDP commands when no overlay is visible,
//! handles non-inline (cross-frame) handler visibility checks via `Turn::check`,
//! yields the page's Gesture turn while sending `locator_handler.handle`,
//! re-acquires the turn afterwards, and waits for the handler's locator to hide
//! unless `no_wait_after` is true.

use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::client::ClientRequestError;
use goodfetch_protocol::page::Locator;
use goodfetch_protocol::page::locator_handler::{
    LOCATOR_HANDLER_HANDLE, LocatorHandlerHandleParams, LocatorHandlerHandled,
};

use super::check::{
    self, CALL_CHECK, GUARD_BUNDLE, LocatorHandlerQuery, LocatorQueryRef, Seen, Step, WaitBounds,
};
use super::frames::{self, FrameTargets};
use super::{ActionBudget, DispatchTracker, RECHECK, Request, SLICE, sleep_window};
use crate::cdp::SyncMode;
use crate::errors::Unanswered;
use crate::locator::{self, LocatorRef};
use crate::locator_handlers::{LocatorHandler, handler_failed};
use crate::page_reads::{Reads, Turn};

/// Prepared locator handlers for one guard attempt iteration.
pub(super) struct PreparedHandlers {
    entries: Vec<Arc<LocatorHandler>>,
    /// Indices into `entries` that target the main frame (`frames.is_empty()`).
    main_indices: Vec<usize>,
}

impl PreparedHandlers {
    /// Snapshots eligible locator handlers for `request`, skipping any
    /// `no_wait_after` handler already invoked before this attempt's target
    /// check. Takes zero locks when no handler is registered, when `force` is
    /// true, or while a locator handler is already running on the page.
    pub(super) fn prepare(request: &Request<'_>, skip_ids: &[u64]) -> Self {
        if request.force
            || !request.owner.has_locator_handlers()
            || request.owner.is_locator_handler_running()
        {
            return Self {
                entries: Vec::new(),
                main_indices: Vec::new(),
            };
        }
        let entries: Vec<Arc<LocatorHandler>> = request
            .owner
            .locator_handlers_snapshot()
            .into_iter()
            .filter(|handler| !skip_ids.contains(&handler.id))
            .collect();
        let main_indices = entries
            .iter()
            .enumerate()
            .filter_map(|(index, handler)| handler.locator.frames.is_empty().then_some(index))
            .collect();
        Self {
            entries,
            main_indices,
        }
    }

    /// Borrowed main-frame handler queries passed inline to `check.js` when
    /// the action's target also lives in the main frame.
    pub(super) fn main_queries(
        &self,
        target_in_main: bool,
    ) -> Option<Vec<LocatorHandlerQuery<'_>>> {
        if !target_in_main || self.main_indices.is_empty() {
            return None;
        }
        Some(
            self.main_indices
                .iter()
                .map(|&idx| {
                    let loc = &self.entries[idx].locator;
                    LocatorHandlerQuery {
                        selector: &loc.selector,
                        by: loc.by.as_ref(),
                        steps: (!loc.steps.is_empty()).then_some(loc.steps.as_slice()),
                    }
                })
                .collect(),
        )
    }

    // Note: inline `Seen::Handler { index }` resolution goes exclusively
    // through `resolve_inline_handler` so mixed main/child FIFO order holds.
}

/// Resolves an inline main-frame `Seen::Handler { index }` hit in strict FIFO
/// registration order.
///
/// Fast path (ADR 0140 C2/C3): when no child-frame handler precedes
/// `entry_idx` in `prepared.entries`, inline `check.js` has already evaluated
/// every earlier handler in registration order, so the matched handler is
/// returned with zero extra CDP commands.
///
/// Mixed main/child path: when at least one child-frame handler precedes
/// `entry_idx`, probes `&prepared.entries[..=last_earlier_child]` in FIFO
/// order via [`is_visible`] so an earlier handler that became visible
/// mid-slice runs first.
pub(super) async fn resolve_inline_handler(
    request: &Request<'_>,
    turn: &mut Turn,
    prepared: &PreparedHandlers,
    index: usize,
    budget: &mut ActionBudget,
    tracker: &DispatchTracker<'_>,
) -> Result<Option<Arc<LocatorHandler>>, CallError> {
    let Some(&entry_idx) = prepared.main_indices.get(index) else {
        return Ok(None);
    };
    let Some(matched) = prepared.entries.get(entry_idx) else {
        return Ok(None);
    };
    let Some(last_earlier_child) = prepared.entries[..entry_idx]
        .iter()
        .rposition(|handler| !handler.locator.frames.is_empty())
    else {
        return Ok(Some(Arc::clone(matched)));
    };
    for earlier in &prepared.entries[..=last_earlier_child] {
        if budget.remaining().is_zero() {
            return Ok(None);
        }
        if !earlier.is_armed() {
            continue;
        }
        match is_visible(request, turn, &earlier.locator, budget, tracker).await? {
            Probe::Visible => return Ok(Some(Arc::clone(earlier))),
            Probe::Hidden => {}
            Probe::TimedOut => return Ok(None),
        }
    }
    Ok(Some(Arc::clone(matched)))
}

/// Checks any handler not covered inline by the target's `check.js` (or
/// preceding a child-frame handler in FIFO registration order when the target
/// lives in the main frame). Fast path returns `Ok(None)` with zero CDP
/// commands when all registered handlers live in the main frame and the
/// target also lives in the main frame.
pub(super) async fn check_non_inline(
    request: &Request<'_>,
    turn: &mut Turn,
    prepared: &PreparedHandlers,
    target_in_main: bool,
    budget: &mut ActionBudget,
    tracker: &DispatchTracker<'_>,
) -> Result<Option<Arc<LocatorHandler>>, CallError> {
    if prepared.entries.is_empty() {
        return Ok(None);
    }
    let prefix = if target_in_main {
        match prepared
            .entries
            .iter()
            .rposition(|handler| !handler.locator.frames.is_empty())
        {
            Some(last_child) => &prepared.entries[..=last_child],
            None => return Ok(None),
        }
    } else {
        prepared.entries.as_slice()
    };
    for handler in prefix {
        if budget.remaining().is_zero() {
            return Ok(None);
        }
        if !handler.is_armed() {
            continue;
        }
        match is_visible(request, turn, &handler.locator, budget, tracker).await? {
            Probe::Visible => return Ok(Some(Arc::clone(handler))),
            Probe::Hidden => {}
            Probe::TimedOut => return Ok(None),
        }
    }
    Ok(None)
}

/// Runs one triggered locator handler: acquires the page's single-handler
/// execution guard, yields `turn` so the handler's own clicks never deadlock,
/// sends `locator_handler.handle` within `budget`, fails immediately with
/// `page_handler_failed` while keeping the handler registered if it throws,
/// records success (auto-removing on `times` exhaustion), re-acquires `turn`,
/// and waits for `handler.locator` to hide unless `no_wait_after` is true.
///
/// # Cancel safety
///
/// Dropping this future at any await point drops the active-handler RAII
/// guard, any in-flight `Sent` request (enqueuing `$/cancel`), and any
/// re-acquired `Turn`.
pub(super) async fn run_handler(
    request: &Request<'_>,
    turn: Turn,
    handler: &Arc<LocatorHandler>,
    budget: &mut ActionBudget,
    last: &mut Seen,
    tracker: &DispatchTracker<'_>,
    ran_no_wait_after: &mut Vec<u64>,
) -> Result<Turn, CallError> {
    if !handler.is_armed() {
        return Ok(turn);
    }
    let Some(active) = request.owner.enter_locator_handler() else {
        return Ok(turn);
    };
    let active_epoch = active.epoch();
    // Yield the page's Gesture turn before calling into the program so the
    // handler's own clicks, fills, or keyboard inputs never deadlock (ADR 0085).
    drop(turn);

    let params = LocatorHandlerHandleParams {
        id: handler.call.clone(),
        page_id: request.owner.current_page_id(),
        locator: handler.locator.clone(),
    };
    let Some(sent) = budget
        .run_before_deadline(
            handler
                .client
                .send::<LocatorHandlerHandled>(&LOCATOR_HANDLER_HANDLE, &params),
        )
        .await
    else {
        let waiting = Seen::waiting(
            Step::ReceivesEvents,
            "a locator handler did not finish before the action's deadline",
        );
        return Err(tracker.deadline_error(request, waiting, budget.spent()));
    };
    let Ok(mut sent) = sent else {
        // Its Connection ended: no program answers there any more.
        request.owner.remove_locator_handler(handler);
        return reacquire_turn(request, active_epoch, budget, last, tracker).await;
    };
    let Some(answered) = budget.run_before_deadline(sent.answer()).await else {
        let waiting = Seen::waiting(
            Step::ReceivesEvents,
            "a locator handler did not finish before the action's deadline",
        );
        return Err(tracker.deadline_error(request, waiting, budget.spent()));
    };
    match answered {
        Ok(LocatorHandlerHandled {}) => {
            request.owner.record_locator_handler_success(handler);
            if handler.no_wait_after {
                ran_no_wait_after.push(handler.id);
            }
            let mut turn = reacquire_turn(request, active_epoch, budget, last, tracker).await?;
            if !handler.no_wait_after {
                wait_until_hidden(request, &mut turn, &handler.locator, budget, tracker).await?;
            }
            Ok(turn)
        }
        Err(
            ClientRequestError::Failed { message, .. } | ClientRequestError::Malformed(message),
        ) => {
            // Handler stays registered for subsequent actions (ADR 0085).
            let url = request.owner.current_url().unwrap_or_default();
            Err(handler_failed(&url, &message))
        }
        Err(ClientRequestError::Gone) => {
            request.owner.remove_locator_handler(handler);
            reacquire_turn(request, active_epoch, budget, last, tracker).await
        }
    }
}

async fn reacquire_turn(
    request: &Request<'_>,
    active_epoch: u64,
    budget: &mut ActionBudget,
    last: &mut Seen,
    tracker: &DispatchTracker<'_>,
) -> Result<Turn, CallError> {
    let Some(turn) = budget
        .run_before_deadline(
            request
                .owner
                .resume_handler_turn(request.operation, active_epoch),
        )
        .await
    else {
        let waiting = std::mem::replace(
            last,
            Seen::waiting(Step::Attached, "the action waited its turn on the page"),
        );
        return Err(tracker.deadline_error(request, waiting, budget.spent()));
    };
    match turn {
        Ok(turn) => Ok(turn.counting(request.action.commands(request.human_input.is_some()))),
        Err(error) => Err(tracker.map_error(error, request, budget.spent())),
    }
}

/// Outcome of a non-waiting visibility probe for a locator handler.
enum Probe {
    Visible,
    Hidden,
    TimedOut,
}

/// Non-waiting, non-strict visibility probe (`any_visible`, `found.some(shown)`)
/// for a handler locator not evaluated inline by `check.js`, routed through
/// `Turn::check` / `Turn::check_in_frame` and strictly bounded by `budget`.
async fn is_visible(
    request: &Request<'_>,
    turn: &mut Turn,
    loc: &Locator,
    budget: &mut ActionBudget,
    tracker: &DispatchTracker<'_>,
) -> Result<Probe, CallError> {
    if budget.remaining().is_zero() {
        return Ok(Probe::TimedOut);
    }
    let arg = check::wait_argument(
        LocatorQueryRef::new(&loc.selector, loc.by.as_ref(), &loc.steps),
        "any_visible",
        WaitBounds::default(),
        Duration::ZERO,
        request.test_id_attribute,
    );
    if loc.frames.is_empty() {
        let Some(checked) = budget
            .run_before_deadline(turn.check::<_, Seen>(&GUARD_BUNDLE, CALL_CHECK, &arg))
            .await
        else {
            return Ok(Probe::TimedOut);
        };
        return match checked {
            Ok(Some(Seen::Answer { value: true })) => Ok(Probe::Visible),
            Ok(Some(Seen::Invalid { selector, message })) => Err(tracker.map_error(
                locator::unparsed(selector.as_deref(), &message),
                request,
                budget.spent(),
            )),
            Ok(_) | Err(Unanswered::WorldGone) => Ok(Probe::Hidden),
            Err(Unanswered::Failed(error)) => {
                Err(tracker.map_error(error, request, budget.spent()))
            }
        };
    }
    let cdp = turn.cdp();
    let reads = Reads::of(cdp.clone());
    let Some(resolved) = budget
        .run_before_deadline(frames::resolve(
            &cdp,
            &reads,
            &loc.frames,
            request.test_id_attribute,
            request.operation,
            false,
            SyncMode::Cached,
        ))
        .await
    else {
        return Ok(Probe::TimedOut);
    };
    let resolved = resolved.map_err(|error| tracker.map_error(error, request, budget.spent()))?;
    match resolved {
        FrameTargets::Empty(_) | FrameTargets::Ambiguous(_) => Ok(Probe::Hidden),
        FrameTargets::Invalid { selector, message } => Err(tracker.map_error(
            locator::unparsed(selector.as_deref(), &message),
            request,
            budget.spent(),
        )),
        FrameTargets::Frames(targets) => {
            for target in targets {
                if budget.remaining().is_zero() {
                    return Ok(Probe::TimedOut);
                }
                let Some(checked) = budget
                    .run_before_deadline(turn.check_in_frame::<_, Seen>(
                        (&target.session, &target.frame_id),
                        &GUARD_BUNDLE,
                        CALL_CHECK,
                        &arg,
                    ))
                    .await
                else {
                    return Ok(Probe::TimedOut);
                };
                match checked {
                    Ok(Some((_, Seen::Answer { value: true }))) => return Ok(Probe::Visible),
                    Ok(Some((_, Seen::Invalid { selector, message }))) => {
                        return Err(tracker.map_error(
                            locator::unparsed(selector.as_deref(), &message),
                            request,
                            budget.spent(),
                        ));
                    }
                    Ok(_) | Err(Unanswered::WorldGone) => {}
                    Err(Unanswered::Failed(error)) => {
                        return Err(tracker.map_error(error, request, budget.spent()));
                    }
                }
            }
            Ok(Probe::Hidden)
        }
    }
}

/// Waits within `budget` for `loc` to have no visible match, using
/// `Turn::check` (the non-strict `all_hidden` locator wait of `check.js`), in
/// each frame its frame hops reach.
async fn wait_until_hidden(
    request: &Request<'_>,
    turn: &mut Turn,
    loc: &Locator,
    budget: &mut ActionBudget,
    tracker: &DispatchTracker<'_>,
) -> Result<(), CallError> {
    let overlay = locator::render(request.form, LocatorRef::of(loc), None);
    let mut last_waiting = Seen::waiting(
        Step::Hidden,
        format!("overlay `{overlay}` stayed visible after its locator handler ran"),
    );
    loop {
        if budget.remaining().is_zero() {
            return Err(tracker.deadline_error(request, last_waiting, budget.spent()));
        }
        let still = if loc.frames.is_empty() {
            hidden_in_main(request, turn, loc, budget, tracker).await?
        } else {
            hidden_in_frames(request, turn, loc, budget, tracker).await?
        };
        match still {
            Hidden::Yes => return Ok(()),
            Hidden::No(waiting) => last_waiting = waiting,
            Hidden::TimedOut => {
                return Err(tracker.deadline_error(request, last_waiting, budget.spent()));
            }
            Hidden::Unknown => {
                let wait = RECHECK.min(budget.remaining());
                if !wait.is_zero() {
                    let clock = budget.clock;
                    let progress = request.window.progress.as_ref();
                    let _ = budget
                        .run_before_deadline(sleep_window(&clock, progress, wait))
                        .await;
                }
            }
        }
    }
}

/// What one `all_hidden` wait of an overlay found.
enum Hidden {
    /// It has no visible match.
    Yes,
    /// It is still visible, as the page showed.
    No(Seen),
    /// Its document went, or it answered nothing readable: look again.
    Unknown,
    /// The action's deadline expired before the hidden check completed.
    TimedOut,
}

/// The argument of `loc`'s non-strict `all_hidden` wait for at most `slice`.
fn hidden_argument<'a>(
    request: &Request<'a>,
    loc: &'a Locator,
    slice: Duration,
) -> check::WaitArgument<'a> {
    check::wait_argument(
        LocatorQueryRef::new(&loc.selector, loc.by.as_ref(), &loc.steps),
        "all_hidden",
        WaitBounds::default(),
        slice,
        request.test_id_attribute,
    )
}

/// One `all_hidden` wait of `loc` in the main frame.
async fn hidden_in_main(
    request: &Request<'_>,
    turn: &mut Turn,
    loc: &Locator,
    budget: &mut ActionBudget,
    tracker: &DispatchTracker<'_>,
) -> Result<Hidden, CallError> {
    let remaining = budget.remaining();
    if remaining.is_zero() {
        return Ok(Hidden::TimedOut);
    }
    let arg = hidden_argument(request, loc, remaining.min(SLICE));
    let Some(checked) = budget
        .run_before_deadline(turn.check::<_, Seen>(&GUARD_BUNDLE, CALL_CHECK, &arg))
        .await
    else {
        return Ok(Hidden::TimedOut);
    };
    match checked {
        Ok(Some(Seen::Ready { .. })) => Ok(Hidden::Yes),
        Ok(Some(Seen::Waiting { observed, .. })) => {
            Ok(Hidden::No(Seen::waiting(Step::Hidden, observed)))
        }
        Ok(Some(Seen::Invalid { selector, message })) => Err(tracker.map_error(
            locator::unparsed(selector.as_deref(), &message),
            request,
            budget.spent(),
        )),
        Ok(_) | Err(Unanswered::WorldGone) => Ok(Hidden::Unknown),
        Err(Unanswered::Failed(error)) => Err(tracker.map_error(error, request, budget.spent())),
    }
}

/// One `all_hidden` wait of `loc` in each frame its hops reach: hidden once it
/// is in all of them, or no frame matches.
async fn hidden_in_frames(
    request: &Request<'_>,
    turn: &mut Turn,
    loc: &Locator,
    budget: &mut ActionBudget,
    tracker: &DispatchTracker<'_>,
) -> Result<Hidden, CallError> {
    let cdp = turn.cdp();
    let reads = Reads::of(cdp.clone());
    let Some(resolved) = budget
        .run_before_deadline(frames::resolve(
            &cdp,
            &reads,
            &loc.frames,
            request.test_id_attribute,
            request.operation,
            false,
            SyncMode::Cached,
        ))
        .await
    else {
        return Ok(Hidden::TimedOut);
    };
    let resolved = resolved.map_err(|error| tracker.map_error(error, request, budget.spent()))?;
    let targets = match resolved {
        FrameTargets::Empty(_) => return Ok(Hidden::Yes),
        FrameTargets::Invalid { selector, message } => {
            return Err(tracker.map_error(
                locator::unparsed(selector.as_deref(), &message),
                request,
                budget.spent(),
            ));
        }
        FrameTargets::Ambiguous(_) => Vec::new(),
        FrameTargets::Frames(targets) => targets,
    };
    for target in targets {
        let remaining = budget.remaining();
        if remaining.is_zero() {
            return Ok(Hidden::TimedOut);
        }
        let arg = hidden_argument(request, loc, remaining.min(SLICE));
        let Some(checked) = budget
            .run_before_deadline(turn.check_in_frame::<_, Seen>(
                (&target.session, &target.frame_id),
                &GUARD_BUNDLE,
                CALL_CHECK,
                &arg,
            ))
            .await
        else {
            return Ok(Hidden::TimedOut);
        };
        match checked {
            Ok(Some((_, Seen::Ready { .. }))) => {}
            Ok(Some((_, Seen::Waiting { observed, .. }))) => {
                return Ok(Hidden::No(Seen::waiting(Step::Hidden, observed)));
            }
            Ok(Some((_, Seen::Invalid { selector, message }))) => {
                return Err(tracker.map_error(
                    locator::unparsed(selector.as_deref(), &message),
                    request,
                    budget.spent(),
                ));
            }
            Ok(_) | Err(Unanswered::WorldGone) => return Ok(Hidden::Unknown),
            Err(Unanswered::Failed(error)) => {
                return Err(tracker.map_error(error, request, budget.spent()));
            }
        }
    }
    Ok(Hidden::Yes)
}
