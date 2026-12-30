//! Execution of the Challenge ladder on a page (ADRs 0035, 0047, 0079, 0080,
//! 0088, 0092, 0093 and 0128; spec #599, ticket #1058).
//!
//! Runs inside the call that waited for the challenged navigation (`goto`,
//! `reload`, `goBack`, `goForward`, `waitForURL`, or a Gesture that started
//! it), or before the page's next call:
//! 1. Holds [`PageChallenge`] so other page calls wait while the ladder runs;
//! 2. Suspends `timeout.navigation` and holds the crawl-handler lease so
//!    neither `timeout.navigation` nor `timeout.handler` expires;
//! 3. In `detected`, runs ADR 0047's one retry with Filter lists off if lists
//!    blocked a request of the challenged navigation;
//! 4. In `waiting`, waits up to `min(timeout.challenge_wait, remaining)` for a
//!    new document to arrive and pass the Page check (re-judging ONLY on a new
//!    document through `recovery`'s composed detection read, ADR 0140's C4);
//! 5. Records every ladder step in the Run trace (`trace/provenance.jsonl`) and
//!    raises `challenge_unsolved` with `block_cause`, `url`, `status` and
//!    `steps` when the ladder ends without passing.

mod cancel_trace;

use goodfetch_engine::CallError;
use goodfetch_engine::events::Events;
use goodfetch_protocol::connection::{CALL_CANCELLED, CLOSED, DEADLINE_EXCEEDED, Form};
use goodfetch_protocol::page::challenge::{ChallengeStep, ChallengeStepOutcome};
use goodfetch_protocol::page::pause::{HUMAN_PAUSE_DECLINED, PagePauseParams};
use goodfetch_protocol::page::waits::LoadState;
use goodfetch_protocol::page::{Navigated, PAGE_CRASHED, PageId, PageResponse, WaitUntil};
use goodfetch_protocol::run::{EngineStep, PauseOrigin};

use super::arrival;
use super::blocked;
use super::blocking_off::ChallengeRetryResult;
use super::{ConsentObserved, Pages};
use crate::blocks::Block;
use crate::cdp::driver::Arrived;
use crate::challenge_ladder::{
    BoundedWindow, ChallengeLadder, ChallengeTimeouts, LadderEvent, LadderState, PresentSteps,
    deferred_learned_step, effective_learned_step, learned_step, record_learned_step,
    resolve_human_pause_present,
};
use crate::interception::{ListBlockedRequest, Lists};
use crate::page_events::PageEvents;
use crate::page_navigation::{self, Destination};
use crate::recovery;
use crate::sessions::{OpenPage, PageEvent};
use crate::trace;
use cancel_trace::CancelTrace;

/// The challenged document that triggered the Challenge ladder.
pub(super) struct ChallengeInitial {
    /// Its response.
    pub(super) response: PageResponse,
    /// Its Block classification (`BlockCause::Challenge` or `BlockCause::Captcha`).
    pub(super) block: Block,
    /// Requests of this document that Filter lists blocked in memory, read
    /// alongside `recovery`'s composed detection read (ADR 0047, ADR 0140 C4/C5;
    /// ticket #1065). Non-empty iff Filter lists touched the challenge.
    pub(super) blocked_requests: Vec<ListBlockedRequest>,
}

fn load_state_for(wait_until: WaitUntil) -> LoadState {
    match wait_until {
        WaitUntil::Commit | WaitUntil::DomContentLoaded => LoadState::DomContentLoaded,
        WaitUntil::Load => LoadState::Load,
    }
}

/// Wait condition used for ADR 0047's Filter-list retry in `run_filter_retry`:
/// upgrades `WaitUntil::Commit` to `WaitUntil::DomContentLoaded` (matching
/// [`load_state_for`]) so `wait_until: commit` callers let unblocked challenge
/// scripts parse, run, and trigger script-driven reloads before re-judging.
fn retry_wait_until(wait_until: WaitUntil) -> WaitUntil {
    match wait_until {
        WaitUntil::Commit | WaitUntil::DomContentLoaded => WaitUntil::DomContentLoaded,
        WaitUntil::Load => WaitUntil::Load,
    }
}

/// Target navigation and initial challenge metadata for [`Pages::run_filter_retry`].
struct FilterRetryTarget<'a> {
    destination: Destination<'a>,
    wait_until: WaitUntil,
    initial_url: &'a str,
    block: &'a Block,
    blocked_requests: &'a [ListBlockedRequest],
}

/// Mutable Challenge ladder tracking references threaded across ladder steps.
struct LadderStateRefs<'a> {
    ladder: &'a mut ChallengeLadder,
    seen_loader: &'a mut String,
    cancel_trace: &'a mut CancelTrace,
}

/// New document observed during timed challenge wait.
struct TimedWaitDocument<'a> {
    response: PageResponse,
    loader: Option<&'a str>,
    received: std::time::SystemTime,
}

/// Navigation target threaded through Human pause steps.
#[derive(Clone, Copy)]
struct LadderNavTarget<'a> {
    destination: Destination<'a>,
    wait_until: WaitUntil,
}

/// Records a step outcome, applies `event` to `ladder`, and logs the
/// Provenance entry.
async fn record_step(
    page_id: &PageId,
    page: &OpenPage,
    ladder: &mut ChallengeLadder,
    step: ChallengeStep,
    outcome: ChallengeStepOutcome,
    reason: &str,
    event: LadderEvent,
) -> Result<(), CallError> {
    let record = ladder.record_step(step, outcome, reason);
    let _ = ladder.apply(event)?;
    trace::provenance_with(&page.run.trace, || {
        ladder.trace_entry(page_id, &page.session, &record)
    })
    .await;
    Ok(())
}

/// Records an uncleared `FilterRetry` outcome and advances `ladder`.
async fn end_filter_retry(
    page_id: &PageId,
    page: &OpenPage,
    ladder: &mut ChallengeLadder,
    reason: &str,
) -> Result<(), CallError> {
    record_step(
        page_id,
        page,
        ladder,
        ChallengeStep::FilterRetry,
        ChallengeStepOutcome::NotCleared,
        reason,
        LadderEvent::FilterRetryEnded,
    )
    .await
}

/// Records an uncleared `HumanPause` outcome and advances `ladder`.
async fn end_human_pause(
    page_id: &PageId,
    page: &OpenPage,
    ladder: &mut ChallengeLadder,
    reason: &str,
) -> Result<(), CallError> {
    record_step(
        page_id,
        page,
        ladder,
        ChallengeStep::HumanPause,
        ChallengeStepOutcome::NotCleared,
        reason,
        LadderEvent::HumanPauseEnded,
    )
    .await
}

/// Records `skipped` as skipped with `"learned_step_absent"` when `ladder`
/// ended `Unsolved` because the learned clearing step is absent on this Session.
async fn record_skipped_learned_step(
    page_id: &PageId,
    page: &OpenPage,
    ladder: &mut ChallengeLadder,
    skipped: Option<ChallengeStep>,
) {
    if ladder.state() == LadderState::Unsolved
        && let Some(skipped) = skipped
    {
        let record = ladder.record_step(
            skipped,
            ChallengeStepOutcome::Skipped,
            "learned_step_absent",
        );
        trace::provenance_with(&page.run.trace, || {
            ladder.trace_entry(page_id, &page.session, &record)
        })
        .await;
    }
}

/// Event stream and call form context for [`Pages::run_human_pause`].
#[derive(Clone, Copy)]
struct HumanPauseContext<'a> {
    events: Option<&'a Events>,
    form: Form,
}

impl Pages {
    /// Loads any per-domain learned clearing step from run state, constructs
    /// the [`ChallengeLadder`] for `initial` on `page`, and records a skipped
    /// step when the learned step is absent for this Session (#1071).
    async fn start_challenge_ladder(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        initial: &ChallengeInitial,
    ) -> (Option<String>, ChallengeLadder) {
        let domain = crate::interception::domain_key(&initial.response.url);
        let learned = match domain.as_deref() {
            Some(key) => learned_step(&page.run.state, key).await,
            None => None,
        };
        let session_own = self
            .sessions
            .own_settings(&page.session)
            .map(|(_, values)| values)
            .unwrap_or_default();
        let timeouts = ChallengeTimeouts::resolve(page.run.identity.settings(), &session_own);
        let present = PresentSteps {
            human_paused: resolve_human_pause_present(
                page.run.identity.settings(),
                &session_own,
                page.visibility.is_visible(),
                page.run.engine.has_live_view(),
            ),
            ..PresentSteps::default()
        };
        let filter_retry_needed = !initial.blocked_requests.is_empty()
            && page.owner.filter_lists_for(&initial.response.url) == Lists::On;
        let effective_learned = effective_learned_step(learned, filter_retry_needed);
        let learned_after_detected = deferred_learned_step(learned, filter_retry_needed);
        let mut ladder = ChallengeLadder::new_starting_at(
            initial.block.cause.clone(),
            initial.response.url.clone(),
            initial.response.status,
            present,
            timeouts,
            page.clock,
            effective_learned,
        )
        .with_learned_after_detected(learned_after_detected);
        record_skipped_learned_step(page_id, page, &mut ladder, effective_learned).await;
        (domain, ladder)
    }

    /// Persists `step` as the learned clearing step for `domain` in this Run's
    /// run state (ADRs 0004 and 0035; #1071).
    async fn learn_clearing_step(page: &OpenPage, domain: Option<&str>, step: ChallengeStep) {
        if let Some(key) = domain {
            record_learned_step(&page.run.state, key, step).await;
        }
    }

    /// Runs the Challenge ladder for `initial` on `page_id`, returning the
    /// cleared navigation and its consent-detected flag on pass, or
    /// `challenge_unsolved` (or lifecycle cancellation) on failure.
    #[expect(
        clippy::too_many_arguments,
        reason = "coordinates page identity, navigation destination, initial block, event stream, and caller form across ladder steps"
    )]
    pub(super) async fn run_challenge_ladder(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        destination: Destination<'_>,
        wait_until: WaitUntil,
        initial: ChallengeInitial,
        events: Option<&Events>,
        form: Form,
    ) -> Result<(Navigated, ConsentObserved), CallError> {
        let Some(_in_ladder) = page.owner.enter_challenge() else {
            page.owner.discard_cached_navigation();
            let received = page
                .owner
                .response_answered_at(&initial.response.request_id)
                .unwrap_or_else(|| page.clock.wall());
            return Err(blocked::blocked(initial.block, &initial.response, received));
        };
        let _excluded_wait = page.driver.begin_excluded_wait(&initial.response.url);

        let (domain, mut ladder) = self.start_challenge_ladder(page_id, page, &initial).await;
        let mut cancel_trace = CancelTrace::new(page, page_id, &ladder);
        let initial_url = initial.response.url;
        let mut seen_loader = PageEvents::loader_of(&initial.response.request_id).to_owned();

        // Step 1 (`detected`): ADR 0047 Filter-list retry when lists blocked a request.
        if ladder.state() == LadderState::Detected {
            if !initial.blocked_requests.is_empty()
                && page.owner.filter_lists_for(&initial_url) == Lists::On
            {
                if let Some(cleared) = Box::pin(self.run_filter_retry(
                    page_id,
                    page,
                    FilterRetryTarget {
                        destination,
                        wait_until,
                        initial_url: &initial_url,
                        block: &initial.block,
                        blocked_requests: &initial.blocked_requests,
                    },
                    events,
                    LadderStateRefs {
                        ladder: &mut ladder,
                        seen_loader: &mut seen_loader,
                        cancel_trace: &mut cancel_trace,
                    },
                ))
                .await?
                {
                    cancel_trace.finish();
                    Self::learn_clearing_step(page, domain.as_deref(), ChallengeStep::FilterRetry)
                        .await;
                    return Ok(cleared);
                }
            } else {
                let _ = ladder.apply(LadderEvent::FilterRetryEnded)?;
            }
            let skipped = ladder.learned_after_detected();
            record_skipped_learned_step(page_id, page, &mut ladder, skipped).await;
        }

        // Step 2 (`waiting`): timed wait for an invisible challenge to clear
        // on a new document, bounded by `min(timeout.challenge_wait, remaining)`.
        if ladder.state() == LadderState::Waiting {
            cancel_trace.set_step(ChallengeStep::TimedWait, &ladder);
            let outcome = self
                .run_timed_wait(
                    page_id,
                    page,
                    destination,
                    load_state_for(wait_until),
                    &mut ladder,
                    &mut seen_loader,
                    &mut cancel_trace,
                )
                .await?;
            if let Some(passed) = outcome {
                cancel_trace.finish();
                Self::learn_clearing_step(page, domain.as_deref(), ChallengeStep::TimedWait).await;
                return Ok(passed);
            }
        }

        // Step 6 (`human_paused`): wait for a person when a human channel is
        // configured and `session.recovery.human_pause` is on (ADRs 0006,
        // 0035, 0092 and 0102; ticket #1067).
        if ladder.state() == LadderState::HumanPaused {
            cancel_trace.set_step(ChallengeStep::HumanPause, &ladder);
            if let Some(passed) = self
                .run_human_pause(
                    page_id,
                    page,
                    LadderNavTarget {
                        destination,
                        wait_until,
                    },
                    HumanPauseContext { events, form },
                    &mut ladder,
                    &mut cancel_trace,
                )
                .await?
            {
                cancel_trace.finish();
                Self::learn_clearing_step(page, domain.as_deref(), ChallengeStep::HumanPause).await;
                return Ok(passed);
            }
        }

        cancel_trace.finish();
        page.owner.discard_cached_navigation();
        Err(ladder.unsolved_error())
    }

    /// Runs step 1 (`detected`): ADR 0047's one retry with Filter lists off.
    /// Returns `Ok(Some(..))` if the retry cleared the challenge and passed
    /// the Page check, or `Ok(None)` when the ladder advances to `Waiting`.
    #[expect(
        clippy::too_many_lines,
        reason = "handles lifecycle end, ladder deadline, and all four ChallengeRetryResult outcomes in one step"
    )]
    async fn run_filter_retry(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        target: FilterRetryTarget<'_>,
        events: Option<&Events>,
        state: LadderStateRefs<'_>,
    ) -> Result<Option<(Navigated, ConsentObserved)>, CallError> {
        let FilterRetryTarget {
            destination,
            wait_until,
            initial_url,
            block,
            blocked_requests,
        } = target;
        let LadderStateRefs {
            ladder,
            seen_loader,
            cancel_trace,
        } = state;
        cancel_trace.set_step(ChallengeStep::FilterRetry, ladder);
        let remaining = ladder.remaining_budget();
        let retry_outcome = tokio::select! {
            biased;
            ended = page.life.wait_ended() => {
                return Err(Self::cancel_step(
                    page_id,
                    page,
                    ChallengeStep::FilterRetry,
                    ended,
                    ladder,
                    cancel_trace,
                )
                .await);
            }
            () = page.clock.sleep(remaining) => {
                let record = ladder.record_step(
                    ChallengeStep::FilterRetry,
                    ChallengeStepOutcome::TimedOut,
                    "timeout.challenge",
                );
                let _ = ladder.apply(LadderEvent::LadderDeadline)?;
                cancel_trace.finish();
                trace::provenance_with(&page.run.trace, || {
                    ladder.trace_entry(page_id, &page.session, &record)
                })
                .await;
                page.owner.discard_cached_navigation();
                return Err(ladder.unsolved_error());
            }
            result = self.retry_challenge_without_lists(
                page_id,
                page,
                super::blocking_off::RetryTarget {
                    destination,
                    wait_until: retry_wait_until(wait_until),
                },
                initial_url,
                block,
                blocked_requests,
                events,
            ) => result,
        };
        match retry_outcome {
            Ok(ChallengeRetryResult::Cleared {
                response,
                consent_observed,
            }) => {
                record_step(
                    page_id,
                    page,
                    ladder,
                    ChallengeStep::FilterRetry,
                    ChallengeStepOutcome::Passed,
                    "filter_retry_cleared",
                    LadderEvent::FilterRetryCleared,
                )
                .await?;
                Ok(Some((
                    Navigated {
                        response: Some(response),
                    },
                    consent_observed,
                )))
            }
            Ok(ChallengeRetryResult::NotCleared {
                response,
                judged,
                block,
            }) => {
                PageEvents::loader_of(&response.request_id).clone_into(seen_loader);
                let reason = if let Some(retry_block) = block {
                    if retry_block.checks_the_browser() {
                        let cause_name = retry_block.cause.as_str().to_owned();
                        ladder.update_document(
                            retry_block.cause,
                            response.url.clone(),
                            response.status,
                        );
                        format!("still_{cause_name}")
                    } else {
                        cancel_trace.finish();
                        page.owner.discard_cached_navigation();
                        let received = page
                            .owner
                            .response_answered_at(&response.request_id)
                            .unwrap_or_else(|| page.clock.wall());
                        return Err(blocked::blocked(retry_block, &response, received));
                    }
                } else if let Err(error) = judged {
                    format!("page_check_{}", error.code())
                } else {
                    "filter_retry_ended".to_owned()
                };
                end_filter_retry(page_id, page, ladder, &reason).await?;
                Ok(None)
            }
            Ok(ChallengeRetryResult::NoDocument) => {
                end_filter_retry(page_id, page, ladder, "no_document").await?;
                Ok(None)
            }
            Err(error) => {
                end_filter_retry(page_id, page, ladder, error.code()).await?;
                Ok(None)
            }
        }
    }

    /// Runs step 2 (`waiting`): waits for new documents until one passes the
    /// Page check without a challenge Block cause, or the step/ladder deadline
    /// expires, or the page ends.
    #[expect(
        clippy::too_many_arguments,
        reason = "step 2 coordinates page events, ladder state machine, document loader tracking, and cancellation trace"
    )]
    async fn run_timed_wait(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        destination: Destination<'_>,
        load_state: LoadState,
        ladder: &mut ChallengeLadder,
        seen_loader: &mut String,
        cancel_trace: &mut CancelTrace,
    ) -> Result<Option<(Navigated, ConsentObserved)>, CallError> {
        let window = ladder.wait_window();
        let total = window.duration();
        let started = page.clock.now();

        loop {
            let elapsed = page.clock.now().saturating_duration_since(started);
            let remaining = total.saturating_sub(elapsed);
            if remaining.is_zero() {
                self.finish_wait_timeout(page_id, page, ladder, window)
                    .await?;
                return Ok(None);
            }
            tokio::select! {
                biased;
                ended = page.life.wait_ended() => {
                    return Err(Self::cancel_step(
                        page_id,
                        page,
                        ChallengeStep::TimedWait,
                        ended,
                        ladder,
                        cancel_trace,
                    )
                    .await);
                }
                () = page.clock.sleep(remaining) => {
                    self.finish_wait_timeout(page_id, page, ladder, window)
                        .await?;
                    return Ok(None);
                }
                next = page.owner.wait_for_new_document(seen_loader, load_state) => {
                    let Some((new_loader, new_response, received)) = next else {
                        let ended = page.life.wait_ended().await;
                        return Err(Self::cancel_step(
                            page_id,
                            page,
                            ChallengeStep::TimedWait,
                            ended,
                            ladder,
                            cancel_trace,
                        )
                        .await);
                    };
                    *seen_loader = new_loader;
                    super::record_navigation_observation(page, Some(seen_loader.as_str()));
                    page.owner.mark_document_judged(&new_response.request_id);
                    if let Some(passed) = self
                        .judge_timed_wait_document(
                            page_id,
                            page,
                            destination,
                            TimedWaitDocument {
                                response: new_response,
                                loader: Some(seen_loader.as_str()),
                                received,
                            },
                            ladder,
                            cancel_trace,
                        )
                        .await?
                    {
                        return Ok(Some(passed));
                    }
                }
            }
        }
    }

    /// Judges one new document that arrived during step 2 (`waiting`),
    /// returning `Ok(Some(..))` if it cleared the Challenge and passed its Page
    /// check, `Ok(None)` if waiting should continue, or `Err(..)` on a
    /// non-challenge block or fatal lifecycle error.
    async fn judge_timed_wait_document(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        destination: Destination<'_>,
        document: TimedWaitDocument<'_>,
        ladder: &mut ChallengeLadder,
        cancel_trace: &mut CancelTrace,
    ) -> Result<Option<(Navigated, ConsentObserved)>, CallError> {
        let TimedWaitDocument {
            response: mut new_response,
            loader,
            received,
        } = document;
        let judging = arrival::judging(page, page_id, destination, self.blocks.as_ref());
        let (block, consent_observed, read) = match self
            .detect_navigation(page, &judging, &mut new_response, loader, true)
            .await
        {
            Ok(detected) => detected,
            Err(error) => {
                return Err(Self::cancel_step(
                    page_id,
                    page,
                    ChallengeStep::TimedWait,
                    error,
                    ladder,
                    cancel_trace,
                )
                .await);
            }
        };
        if let Some(new_block) = block {
            if new_block.checks_the_browser() {
                ladder.update_document(
                    new_block.cause,
                    new_response.url.clone(),
                    new_response.status,
                );
                cancel_trace.set_step(ChallengeStep::TimedWait, ladder);
                return Ok(None);
            }
            cancel_trace.finish();
            page.owner.discard_cached_navigation();
            return Err(blocked::blocked(new_block, &new_response, received));
        }
        let judged = recovery::judge_with_read(&judging, &new_response, read).await;
        if judged.is_ok() {
            record_step(
                page_id,
                page,
                ladder,
                ChallengeStep::TimedWait,
                ChallengeStepOutcome::Passed,
                "page_check_passed",
                LadderEvent::PageCheckPassed,
            )
            .await?;
            return Ok(Some((
                Navigated {
                    response: Some(new_response),
                },
                consent_observed,
            )));
        }
        Ok(None)
    }

    /// Transitions `ladder` out of `Waiting` when its bounded wait window
    /// expires and records the step in the Run trace.
    async fn finish_wait_timeout(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        ladder: &mut ChallengeLadder,
        window: BoundedWindow,
    ) -> Result<(), CallError> {
        let (event, reason) = match window {
            BoundedWindow::Step(_) => (LadderEvent::WaitEnded, "timeout.challenge_wait"),
            BoundedWindow::Ladder(_) => (LadderEvent::LadderDeadline, "timeout.challenge"),
        };
        record_step(
            page_id,
            page,
            ladder,
            ChallengeStep::TimedWait,
            ChallengeStepOutcome::TimedOut,
            reason,
            event,
        )
        .await
    }

    /// Runs step 6 (`human_paused`): raises a Human pause shown in "Needs you"
    /// with `step: "challenge"`, waits for a person with every enclosing clock
    /// and `timeout.challenge` stopped, and then judges the resulting page
    /// through the Page check (ADRs 0006, 0035, 0092 and 0102; ticket #1067).
    async fn run_human_pause(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        nav: LadderNavTarget<'_>,
        ctx: HumanPauseContext<'_>,
        ladder: &mut ChallengeLadder,
        cancel_trace: &mut CancelTrace,
    ) -> Result<Option<(Navigated, ConsentObserved)>, CallError> {
        let HumanPauseContext { events, form } = ctx;
        let params = PagePauseParams {
            page_id: page_id.clone(),
            reason: Some(format!(
                "Challenge (`{}`) on `{}`; complete it and answer Done to continue.",
                ladder.block_cause().as_str(),
                ladder.url(),
            )),
            until: None,
            timeout: None,
        };
        let paused = Box::pin(self.pause_without_rejudge(
            params,
            form,
            PauseOrigin::Engine {
                step: EngineStep::ChallengeLadder,
            },
        ))
        .await;
        match paused {
            Ok(_) => {
                self.rejudge_after_human_pause(page_id, page, nav, events, ladder, cancel_trace)
                    .await
            }
            Err(error) if error.code() == DEADLINE_EXCEEDED.name => {
                record_step(
                    page_id,
                    page,
                    ladder,
                    ChallengeStep::HumanPause,
                    ChallengeStepOutcome::TimedOut,
                    "timeout.human_pause",
                    LadderEvent::HumanPauseEnded,
                )
                .await?;
                Ok(None)
            }
            Err(error) if error.code() == HUMAN_PAUSE_DECLINED.name => {
                end_human_pause(page_id, page, ladder, HUMAN_PAUSE_DECLINED.name).await?;
                Ok(None)
            }
            Err(error) => Err(Self::cancel_step(
                page_id,
                page,
                ChallengeStep::HumanPause,
                error,
                ladder,
                cancel_trace,
            )
            .await),
        }
    }

    /// Records `step` as cancelled by `error`, transitions `ladder` to
    /// `Cancelled`, disarms `cancel_trace`, and writes the Provenance entry
    /// carrying `error.code()` as `reason`.
    async fn cancel_step(
        page_id: &PageId,
        page: &OpenPage,
        step: ChallengeStep,
        error: CallError,
        ladder: &mut ChallengeLadder,
        cancel_trace: &mut CancelTrace,
    ) -> CallError {
        let record = ladder.record_step(step, ChallengeStepOutcome::Cancelled, error.code());
        let _ = ladder.apply(LadderEvent::CallCancelled);
        cancel_trace.finish();
        trace::provenance_with(&page.run.trace, || {
            ladder.trace_entry(page_id, &page.session, &record)
        })
        .await;
        error
    }

    /// Re-judges the page after a person ends the Challenge ladder's Human
    /// pause: only the Page check declares the Challenge passed (#1067).
    #[expect(
        clippy::too_many_lines,
        reason = "handles unjudged post-pause document or fresh reload plus block detection, Page check, and ladder state transition"
    )]
    async fn rejudge_after_human_pause(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        nav: LadderNavTarget<'_>,
        events: Option<&Events>,
        ladder: &mut ChallengeLadder,
        cancel_trace: &mut CancelTrace,
    ) -> Result<Option<(Navigated, ConsentObserved)>, CallError> {
        let LadderNavTarget {
            destination,
            wait_until,
        } = nav;
        let (mut response, loader, received, read_encoding) =
            if let Some((response, received, _requested)) = page.owner.take_unjudged_document() {
                let loader = Some(PageEvents::loader_of(&response.request_id).to_owned());
                (response, loader, received, true)
            } else {
                let again = match destination {
                    Destination::Url(url) => Destination::Url(url),
                    Destination::Reload | Destination::Back | Destination::Forward => {
                        Destination::Reload
                    }
                };
                let arrived = page
                    .life
                    .call(
                        PageEvent::Goto,
                        page_navigation::navigate(
                            &page.owner,
                            page.driver.clone(),
                            again,
                            wait_until,
                            None,
                        ),
                    )
                    .await;
                let page_navigation::NavigationArrived {
                    arrived,
                    read_encoding,
                } = match arrived {
                    Ok(arrived) => arrived,
                    Err(error) if is_fatal_lifecycle_error(&error) => {
                        return Err(Self::cancel_step(
                            page_id,
                            page,
                            ChallengeStep::HumanPause,
                            error,
                            ladder,
                            cancel_trace,
                        )
                        .await);
                    }
                    Err(error) => {
                        end_human_pause(page_id, page, ladder, error.code()).await?;
                        return Ok(None);
                    }
                };
                let arrived_doc = match events {
                    Some(events) => {
                        arrival::arrived(
                            page.run.identity.id(),
                            page_id,
                            &page.driver,
                            arrived,
                            events,
                        )
                        .await
                    }
                    None => match arrived {
                        Arrived::Document(doc) => doc.map(|doc| *doc),
                        Arrived::Download { .. } => None,
                    },
                };
                let Some(doc) = arrived_doc else {
                    end_human_pause(page_id, page, ladder, "no_document").await?;
                    return Ok(None);
                };
                page.owner.mark_document_judged(&doc.response.request_id);
                let received = page
                    .owner
                    .response_answered_at(&doc.response.request_id)
                    .unwrap_or_else(|| page.clock.wall());
                (doc.response, doc.loader, received, read_encoding)
            };

        super::record_navigation_observation(
            page,
            loader
                .as_deref()
                .or_else(|| Some(PageEvents::loader_of(&response.request_id))),
        );
        let judging = arrival::judging(page, page_id, destination, self.blocks.as_ref());
        let (block, consent_observed, read) = match self
            .detect_navigation(
                page,
                &judging,
                &mut response,
                loader.as_deref(),
                read_encoding,
            )
            .await
        {
            Ok(detected) => detected,
            Err(error) => {
                return Err(Self::cancel_step(
                    page_id,
                    page,
                    ChallengeStep::HumanPause,
                    error,
                    ladder,
                    cancel_trace,
                )
                .await);
            }
        };
        if let Some(new_block) = block {
            if new_block.checks_the_browser() {
                let reason = format!("still_{}", new_block.cause.as_str());
                ladder.update_document(new_block.cause, response.url.clone(), response.status);
                end_human_pause(page_id, page, ladder, &reason).await?;
                return Ok(None);
            }
            cancel_trace.finish();
            page.owner.discard_cached_navigation();
            return Err(blocked::blocked(new_block, &response, received));
        }

        match recovery::judge_with_read(&judging, &response, read).await {
            Ok(()) => {
                record_step(
                    page_id,
                    page,
                    ladder,
                    ChallengeStep::HumanPause,
                    ChallengeStepOutcome::Passed,
                    "page_check_passed",
                    LadderEvent::PageCheckPassed,
                )
                .await?;
                Ok(Some((
                    Navigated {
                        response: Some(response),
                    },
                    consent_observed,
                )))
            }
            Err(error) => {
                let reason = format!("page_check_{}", error.code());
                end_human_pause(page_id, page, ladder, &reason).await?;
                Ok(None)
            }
        }
    }
}

fn is_fatal_lifecycle_error(error: &CallError) -> bool {
    let code = error.code();
    code == CALL_CANCELLED.name || code == PAGE_CRASHED.name || code == CLOSED.name
}

#[cfg(test)]
mod tests {
    use goodfetch_protocol::page::WaitUntil;

    use super::retry_wait_until;

    #[test]
    fn retry_wait_until_upgrades_commit_to_dom_content_loaded_and_preserves_stronger_waits() {
        assert_eq!(
            retry_wait_until(WaitUntil::Commit),
            WaitUntil::DomContentLoaded
        );
        assert_eq!(
            retry_wait_until(WaitUntil::DomContentLoaded),
            WaitUntil::DomContentLoaded
        );
        assert_eq!(retry_wait_until(WaitUntil::Load), WaitUntil::Load);
    }
}
