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

use std::sync::Arc;

use goodfetch_engine::CallError;
use goodfetch_engine::events::Events;
use goodfetch_protocol::page::challenge::{ChallengeStep, ChallengeStepOutcome};
use goodfetch_protocol::page::waits::LoadState;
use goodfetch_protocol::page::{Navigated, PageId, PageResponse, SessionId, WaitUntil};

use super::arrival;
use super::blocked;
use super::blocking_off::ChallengeRetryResult;
use super::{ConsentObserved, DetectedNavigation, Pages};
use crate::blocks::Block;
use crate::browser_run::BrowserRun;
use crate::challenge_ladder::{
    BoundedWindow, ChallengeLadder, ChallengeTimeouts, LadderEvent, LadderState, PresentSteps,
};
use crate::interception::Lists;
use crate::page_events::PageEvents;
use crate::page_navigation::Destination;
use crate::recovery;
use crate::sessions::OpenPage;
use crate::trace;

/// The challenged document that triggered the Challenge ladder.
pub(super) struct ChallengeInitial {
    /// Its response.
    pub(super) response: PageResponse,
    /// Its Block classification (`BlockCause::Challenge` or `BlockCause::Captcha`).
    pub(super) block: Block,
    /// Whether Filter lists blocked any request during its navigation.
    pub(super) touched: bool,
}

/// Records a `cancelled` step in the Run trace if the ladder future is dropped
/// by `$/cancel` before completing.
struct CancelTrace {
    run: Arc<BrowserRun>,
    page_id: PageId,
    session_id: SessionId,
    url: String,
    status: u16,
    block_cause: String,
    step: ChallengeStep,
    finished: bool,
}

impl CancelTrace {
    fn new(page: &OpenPage, page_id: &PageId, ladder: &ChallengeLadder) -> Self {
        Self {
            run: Arc::clone(&page.run),
            page_id: page_id.clone(),
            session_id: page.session.clone(),
            url: ladder.url().to_owned(),
            status: ladder.status(),
            block_cause: ladder.block_cause().as_str().to_owned(),
            step: ChallengeStep::FilterRetry,
            finished: false,
        }
    }

    fn set_step(&mut self, step: ChallengeStep, ladder: &ChallengeLadder) {
        self.step = step;
        ladder.url().clone_into(&mut self.url);
        self.status = ladder.status();
        ladder
            .block_cause()
            .as_str()
            .clone_into(&mut self.block_cause);
    }

    fn finish(&mut self) {
        self.finished = true;
    }
}

impl Drop for CancelTrace {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let entry = serde_json::json!({
            "action": crate::challenge_ladder::TRACE_ACTION,
            "page_id": self.page_id,
            "session_id": self.session_id,
            "url": self.url,
            "status": self.status,
            "block_cause": self.block_cause,
            "state": LadderState::Cancelled.as_str(),
            "step": self.step.as_str(),
            "outcome": ChallengeStepOutcome::Cancelled.as_str(),
            "reason": "call_cancelled",
        });
        let trace = self.run.trace.clone();
        self.run.identity.spawn(async move {
            trace::provenance(&trace, entry).await;
        });
    }
}

fn load_state_for(wait_until: WaitUntil) -> LoadState {
    match wait_until {
        WaitUntil::Commit | WaitUntil::DomContentLoaded => LoadState::DomContentLoaded,
        WaitUntil::Load => LoadState::Load,
    }
}

impl Pages {
    /// Runs the Challenge ladder for `initial` on `page_id`, returning the
    /// cleared navigation and its consent-detected flag on pass, or
    /// `challenge_unsolved` (or lifecycle cancellation) on failure.
    pub(super) async fn run_challenge_ladder(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        destination: Destination<'_>,
        wait_until: WaitUntil,
        initial: ChallengeInitial,
        events: Option<&Events>,
    ) -> Result<(Navigated, ConsentObserved), CallError> {
        let Some(_in_ladder) = page.owner.challenge().enter() else {
            page.owner.interception().discard_cached_navigation();
            let received = self
                .events(page_id)
                .ok()
                .and_then(|ev| ev.answered_at(&initial.response.request_id))
                .unwrap_or_else(|| page.clock.wall());
            return Err(blocked::blocked(initial.block, &initial.response, received));
        };
        let _excluded_wait = page.driver.begin_excluded_wait(&initial.response.url);

        let session_own = self
            .sessions
            .own_settings(&page.session)
            .map(|(_, values)| values)
            .unwrap_or_default();
        let timeouts = ChallengeTimeouts::resolve(page.run.identity.settings(), &session_own);
        let present = PresentSteps::default();
        let mut ladder = ChallengeLadder::new(
            initial.block.cause.clone(),
            initial.response.url.clone(),
            initial.response.status,
            present,
            timeouts,
            page.clock,
        );
        let mut cancel_trace = CancelTrace::new(page, page_id, &ladder);

        let initial_url = initial.response.url;
        let mut seen_loader = PageEvents::loader_of(&initial.response.request_id).to_owned();

        // Step 1 (`detected`): ADR 0047 Filter-list retry when lists blocked a request.
        if initial.touched && page.owner.interception().lists_for(&initial_url) == Lists::On {
            if let Some(cleared) = self
                .run_filter_retry(
                    page_id,
                    page,
                    (destination, wait_until),
                    (&initial_url, &initial.block),
                    events,
                    (&mut ladder, &mut seen_loader, &mut cancel_trace),
                )
                .await?
            {
                cancel_trace.finish();
                return Ok(cleared);
            }
        } else {
            let _ = ladder.apply(LadderEvent::FilterRetryEnded)?;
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
                return Ok(passed);
            }
        }

        cancel_trace.finish();
        page.owner.interception().discard_cached_navigation();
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
        (destination, wait_until): (Destination<'_>, WaitUntil),
        (initial_url, block): (&str, &Block),
        events: Option<&Events>,
        (ladder, seen_loader, cancel_trace): (&mut ChallengeLadder, &mut String, &mut CancelTrace),
    ) -> Result<Option<(Navigated, ConsentObserved)>, CallError> {
        cancel_trace.set_step(ChallengeStep::FilterRetry, ladder);
        let remaining = ladder.remaining_budget();
        let retry_outcome = tokio::select! {
            biased;
            ended = page.life.wait_ended() => {
                let record = ladder.record_step(
                    ChallengeStep::FilterRetry,
                    ChallengeStepOutcome::Cancelled,
                    ended.code(),
                );
                let _ = ladder.apply(LadderEvent::CallCancelled)?;
                cancel_trace.finish();
                trace::provenance(
                    &page.run.trace,
                    ladder.trace_entry(page_id, &page.session, &record),
                )
                .await;
                return Err(ended);
            }
            () = page.clock.sleep(remaining) => {
                let record = ladder.record_step(
                    ChallengeStep::FilterRetry,
                    ChallengeStepOutcome::TimedOut,
                    "timeout.challenge",
                );
                let _ = ladder.apply(LadderEvent::LadderDeadline)?;
                cancel_trace.finish();
                trace::provenance(
                    &page.run.trace,
                    ladder.trace_entry(page_id, &page.session, &record),
                )
                .await;
                page.owner.interception().discard_cached_navigation();
                return Err(ladder.unsolved_error());
            }
            result = self.retry_challenge_without_lists(
                page_id,
                page,
                (destination, wait_until),
                initial_url,
                block,
                events,
            ) => result,
        };
        match retry_outcome {
            Ok(ChallengeRetryResult::Cleared {
                response,
                consent_observed,
            }) => {
                let record = ladder.record_step(
                    ChallengeStep::FilterRetry,
                    ChallengeStepOutcome::Passed,
                    "filter_retry_cleared",
                );
                let _ = ladder.apply(LadderEvent::FilterRetryCleared)?;
                trace::provenance(
                    &page.run.trace,
                    ladder.trace_entry(page_id, &page.session, &record),
                )
                .await;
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
                        page.owner.interception().discard_cached_navigation();
                        let received = self
                            .events(page_id)
                            .ok()
                            .and_then(|ev| ev.answered_at(&response.request_id))
                            .unwrap_or_else(|| page.clock.wall());
                        return Err(blocked::blocked(retry_block, &response, received));
                    }
                } else if let Err(error) = judged {
                    format!("page_check_{}", error.code())
                } else {
                    "filter_retry_ended".to_owned()
                };
                let record = ladder.record_step(
                    ChallengeStep::FilterRetry,
                    ChallengeStepOutcome::NotCleared,
                    reason,
                );
                let _ = ladder.apply(LadderEvent::FilterRetryEnded)?;
                trace::provenance(
                    &page.run.trace,
                    ladder.trace_entry(page_id, &page.session, &record),
                )
                .await;
                Ok(None)
            }
            Ok(ChallengeRetryResult::NoDocument) => {
                let record = ladder.record_step(
                    ChallengeStep::FilterRetry,
                    ChallengeStepOutcome::NotCleared,
                    "no_document",
                );
                let _ = ladder.apply(LadderEvent::FilterRetryEnded)?;
                trace::provenance(
                    &page.run.trace,
                    ladder.trace_entry(page_id, &page.session, &record),
                )
                .await;
                Ok(None)
            }
            Err(error) => {
                let record = ladder.record_step(
                    ChallengeStep::FilterRetry,
                    ChallengeStepOutcome::NotCleared,
                    error.code(),
                );
                let _ = ladder.apply(LadderEvent::FilterRetryEnded)?;
                trace::provenance(
                    &page.run.trace,
                    ladder.trace_entry(page_id, &page.session, &record),
                )
                .await;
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
        let page_events = self.events(page_id)?;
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
                    let record = ladder.record_step(
                        ChallengeStep::TimedWait,
                        ChallengeStepOutcome::Cancelled,
                        ended.code(),
                    );
                    let _ = ladder.apply(LadderEvent::CallCancelled)?;
                    cancel_trace.finish();
                    trace::provenance(
                        &page.run.trace,
                        ladder.trace_entry(page_id, &page.session, &record),
                    )
                    .await;
                    return Err(ended);
                }
                () = page.clock.sleep(remaining) => {
                    self.finish_wait_timeout(page_id, page, ladder, window)
                        .await?;
                    return Ok(None);
                }
                next = page_events.wait_for_new_document(seen_loader, load_state) => {
                    let Some((new_loader, mut new_response, received)) = next else {
                        let ended = page.life.wait_ended().await;
                        let record = ladder.record_step(
                            ChallengeStep::TimedWait,
                            ChallengeStepOutcome::Cancelled,
                            ended.code(),
                        );
                        let _ = ladder.apply(LadderEvent::CallCancelled)?;
                        cancel_trace.finish();
                        trace::provenance(
                            &page.run.trace,
                            ladder.trace_entry(page_id, &page.session, &record),
                        )
                        .await;
                        return Err(ended);
                    };
                    *seen_loader = new_loader;
                    page_events.judged(&new_response.request_id);
                    let judging = arrival::judging(page, page_id, destination, self.blocks.as_ref());
                    let DetectedNavigation {
                        block,
                        consent_observed,
                        read,
                    } = self
                        .detect_navigation(
                            page,
                            &judging,
                            &mut new_response,
                            Some(seen_loader.as_str()),
                            true,
                        )
                        .await?;
                    if let Some(new_block) = block {
                        if new_block.checks_the_browser() {
                            ladder.update_document(
                                new_block.cause,
                                new_response.url.clone(),
                                new_response.status,
                            );
                            cancel_trace.set_step(ChallengeStep::TimedWait, ladder);
                            continue;
                        }
                        cancel_trace.finish();
                        page.owner.interception().discard_cached_navigation();
                        return Err(blocked::blocked(new_block, &new_response, received));
                    }
                    let judged = recovery::judge_with_read(&judging, &new_response, read).await;
                    if judged.is_ok() {
                        let record = ladder.record_step(
                            ChallengeStep::TimedWait,
                            ChallengeStepOutcome::Passed,
                            "page_check_passed",
                        );
                        let _ = ladder.apply(LadderEvent::PageCheckPassed)?;
                        trace::provenance(
                            &page.run.trace,
                            ladder.trace_entry(page_id, &page.session, &record),
                        )
                        .await;
                        return Ok(Some((
                            Navigated {
                                response: Some(new_response),
                            },
                            consent_observed,
                        )));
                    }
                }
            }
        }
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
        let record = ladder.record_step(
            ChallengeStep::TimedWait,
            ChallengeStepOutcome::TimedOut,
            reason,
        );
        let _ = ladder.apply(event)?;
        trace::provenance(
            &page.run.trace,
            ladder.trace_entry(page_id, &page.session, &record),
        )
        .await;
        Ok(())
    }
}
