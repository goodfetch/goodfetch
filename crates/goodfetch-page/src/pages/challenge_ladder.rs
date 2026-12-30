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
use goodfetch_protocol::connection::{DEADLINE_EXCEEDED, Form};
use goodfetch_protocol::page::challenge::{ChallengeStep, ChallengeStepOutcome};
use goodfetch_protocol::page::pause::{HUMAN_PAUSE_DECLINED, PagePauseParams};
use goodfetch_protocol::page::waits::LoadState;
use goodfetch_protocol::page::{Navigated, PageId, PageResponse, SessionId, WaitUntil};
use goodfetch_protocol::run::{EngineStep, PauseOrigin};

use super::arrival;
use super::blocked;
use super::blocking_off::ChallengeRetryResult;
use super::challenge_solver::{
    ChallengedDocument, LadderNavTarget, RejudgeOutcome, RejudgeStep, SolverStepOutcome,
    Step4Context,
};
use super::{ConsentObserved, DetectedNavigation, Pages};
use crate::blocks::Block;
use crate::browser_run::BrowserRun;
use crate::challenge_ladder::{
    BoundedWindow, ChallengeLadder, ChallengeTimeouts, LadderEvent, LadderState, PresentSteps,
    resolve_challenge_solver, resolve_human_pause_present,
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
        if self.finished || !self.run.trace.logs_provenance() {
            return;
        }
        let page_id = self.page_id.clone();
        let session_id = self.session_id.clone();
        let url = self.url.clone();
        let status = self.status;
        let block_cause = self.block_cause.clone();
        let step = self.step;
        let trace = self.run.trace.clone();
        self.run.identity.spawn(async move {
            trace::provenance_with(&trace, || {
                serde_json::json!({
                    "action": crate::challenge_ladder::TRACE_ACTION,
                    "page_id": page_id,
                    "session_id": session_id,
                    "url": url,
                    "status": status,
                    "block_cause": block_cause,
                    "state": LadderState::Cancelled.as_str(),
                    "step": step.as_str(),
                    "outcome": ChallengeStepOutcome::Cancelled.as_str(),
                    "reason": "call_cancelled",
                })
            })
            .await;
        });
    }
}

fn load_state_for(wait_until: WaitUntil) -> LoadState {
    match wait_until {
        WaitUntil::Commit | WaitUntil::DomContentLoaded => LoadState::DomContentLoaded,
        WaitUntil::Load => LoadState::Load,
    }
}

/// Target navigation and initial challenge metadata for [`Pages::run_filter_retry`].
struct FilterRetryTarget<'a> {
    destination: Destination<'a>,
    wait_until: WaitUntil,
    initial_url: &'a str,
    block: &'a Block,
}

/// Mutable Challenge ladder tracking references threaded across ladder steps.
struct LadderStateRefs<'a> {
    ladder: &'a mut ChallengeLadder,
    seen_loader: &'a mut String,
    current_response: &'a mut PageResponse,
    current_rule: &'a mut &'static str,
    cancel_trace: &'a mut CancelTrace,
}

/// New document observed during timed challenge wait.
struct TimedWaitDocument<'a> {
    response: PageResponse,
    loader: Option<&'a str>,
    received: std::time::SystemTime,
}

/// Event stream and call form context for [`Pages::run_human_pause`].
#[derive(Clone, Copy)]
struct HumanPauseContext<'a> {
    events: Option<&'a Events>,
    form: Form,
}

impl Pages {
    /// Constructs a [`ChallengeLadder`] and resolves any configured
    /// `challenge.solver` from the Session's and Run's settings for `initial`
    /// on `page`.
    fn new_challenge_ladder(
        &self,
        page: &OpenPage,
        initial: &ChallengeInitial,
    ) -> (ChallengeLadder, Option<String>) {
        let session_own = self
            .sessions
            .own_settings(&page.session)
            .map(|(_, values)| values)
            .unwrap_or_default();
        let timeouts = ChallengeTimeouts::resolve(page.run.identity.settings(), &session_own);
        let solver = resolve_challenge_solver(page.run.identity.settings(), &session_own);
        let present = PresentSteps {
            solving: solver.is_some(),
            human_paused: resolve_human_pause_present(
                page.run.identity.settings(),
                &session_own,
                page.visibility.is_visible(),
                page.run.engine.has_live_view(),
            ),
            ..PresentSteps::default()
        };
        (
            ChallengeLadder::new(
                initial.block.cause.clone(),
                initial.response.url.clone(),
                initial.response.status,
                present,
                timeouts,
                page.clock,
            ),
            solver,
        )
    }

    /// Runs the Challenge ladder for `initial` on `page_id`, returning the
    /// cleared navigation and its consent-detected flag on pass, or
    /// `challenge_unsolved` (or lifecycle cancellation) on failure.
    #[expect(
        clippy::too_many_arguments,
        reason = "coordinates page identity, navigation destination, initial block, event stream, and caller form across ladder steps"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "orchestrates steps 1, 2, 4, and 6 of the Challenge ladder sequentially with shared CancelTrace and ladder state"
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

        let (mut ladder, solver_name) = self.new_challenge_ladder(page, &initial);
        let mut cancel_trace = CancelTrace::new(page, page_id, &ladder);

        let initial_url = initial.response.url.clone();
        let mut seen_loader = PageEvents::loader_of(&initial.response.request_id).to_owned();
        let mut current_response = initial.response;
        let mut current_rule = initial.block.rule;

        // Step 1 (`detected`): ADR 0047 Filter-list retry when lists blocked a request.
        if initial.touched && page.owner.filter_lists_for(&initial_url) == Lists::On {
            if let Some(cleared) = Box::pin(self.run_filter_retry(
                page_id,
                page,
                FilterRetryTarget {
                    destination,
                    wait_until,
                    initial_url: &initial_url,
                    block: &initial.block,
                },
                events,
                LadderStateRefs {
                    ladder: &mut ladder,
                    seen_loader: &mut seen_loader,
                    current_response: &mut current_response,
                    current_rule: &mut current_rule,
                    cancel_trace: &mut cancel_trace,
                },
            ))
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
                    LadderStateRefs {
                        ladder: &mut ladder,
                        seen_loader: &mut seen_loader,
                        current_response: &mut current_response,
                        current_rule: &mut current_rule,
                        cancel_trace: &mut cancel_trace,
                    },
                )
                .await?;
            if let Some(passed) = outcome {
                cancel_trace.finish();
                return Ok(passed);
            }
        }

        // Step 4 (`solving`): public Challenge solver Plugin / SDK handler
        // seam selected by `challenge.solver` (ADRs 0033, 0104 and 0150; #4400).
        // Unset, `present.solving` is false and Step 4 is skipped cleanly.
        if ladder.state() == LadderState::Solving
            && let Some(solver_name) = solver_name.as_deref()
        {
            cancel_trace.set_step(ChallengeStep::ChallengeSolver, &ladder);
            match Box::pin(self.run_challenge_solver(
                Step4Context {
                    page_id,
                    page,
                    nav: LadderNavTarget {
                        destination,
                        wait_until,
                    },
                    events,
                },
                solver_name,
                ChallengedDocument {
                    response: &mut current_response,
                    rule: &mut current_rule,
                },
                &mut ladder,
            ))
            .await?
            {
                SolverStepOutcome::Passed(navigated, consent) => {
                    cancel_trace.finish();
                    return Ok((navigated, consent));
                }
                SolverStepOutcome::Continue => {}
                SolverStepOutcome::LadderTimedOut => {
                    cancel_trace.finish();
                    page.owner.discard_cached_navigation();
                    return Err(ladder.unsolved_error());
                }
                SolverStepOutcome::LifecycleEnded(error) => {
                    return Err(Self::cancel_step(
                        page_id,
                        page,
                        ChallengeStep::ChallengeSolver,
                        error,
                        &mut ladder,
                        &mut cancel_trace,
                    )
                    .await);
                }
                SolverStepOutcome::Fatal(error) => {
                    cancel_trace.finish();
                    page.owner.discard_cached_navigation();
                    return Err(error);
                }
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
        } = target;
        let LadderStateRefs {
            ladder,
            seen_loader,
            current_response,
            current_rule,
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
                    wait_until,
                },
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
                trace::provenance_with(&page.run.trace, || {
                    ladder.trace_entry(page_id, &page.session, &record)
                })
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
                        *current_response = response;
                        *current_rule = retry_block.rule;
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
                let record = ladder.record_step(
                    ChallengeStep::FilterRetry,
                    ChallengeStepOutcome::NotCleared,
                    reason,
                );
                let _ = ladder.apply(LadderEvent::FilterRetryEnded)?;
                trace::provenance_with(&page.run.trace, || {
                    ladder.trace_entry(page_id, &page.session, &record)
                })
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
                trace::provenance_with(&page.run.trace, || {
                    ladder.trace_entry(page_id, &page.session, &record)
                })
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
                trace::provenance_with(&page.run.trace, || {
                    ladder.trace_entry(page_id, &page.session, &record)
                })
                .await;
                Ok(None)
            }
        }
    }

    /// Runs step 2 (`waiting`): waits for new documents until one passes the
    /// Page check without a challenge Block cause, or the step/ladder deadline
    /// expires, or the page ends.
    async fn run_timed_wait(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        destination: Destination<'_>,
        load_state: LoadState,
        state: LadderStateRefs<'_>,
    ) -> Result<Option<(Navigated, ConsentObserved)>, CallError> {
        let LadderStateRefs {
            ladder,
            seen_loader,
            current_response,
            current_rule,
            cancel_trace,
        } = state;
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
                            ChallengedDocument {
                                response: current_response,
                                rule: current_rule,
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
    #[expect(
        clippy::too_many_arguments,
        reason = "judges one arrived document against block detection, Page check, and ladder state"
    )]
    async fn judge_timed_wait_document(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        destination: Destination<'_>,
        document: TimedWaitDocument<'_>,
        current: ChallengedDocument<'_>,
        ladder: &mut ChallengeLadder,
        cancel_trace: &mut CancelTrace,
    ) -> Result<Option<(Navigated, ConsentObserved)>, CallError> {
        let TimedWaitDocument {
            response: mut new_response,
            loader,
            received,
        } = document;
        let judging = arrival::judging(page, page_id, destination, self.blocks.as_ref());
        let DetectedNavigation {
            block,
            consent_observed,
            read,
        } = match self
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
                *current.response = new_response;
                *current.rule = new_block.rule;
                cancel_trace.set_step(ChallengeStep::TimedWait, ladder);
                return Ok(None);
            }
            cancel_trace.finish();
            page.owner.discard_cached_navigation();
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
            trace::provenance_with(&page.run.trace, || {
                ladder.trace_entry(page_id, &page.session, &record)
            })
            .await;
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
        let record = ladder.record_step(
            ChallengeStep::TimedWait,
            ChallengeStepOutcome::TimedOut,
            reason,
        );
        let _ = ladder.apply(event)?;
        trace::provenance_with(&page.run.trace, || {
            ladder.trace_entry(page_id, &page.session, &record)
        })
        .await;
        Ok(())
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
                let record = ladder.record_step(
                    ChallengeStep::HumanPause,
                    ChallengeStepOutcome::TimedOut,
                    "timeout.human_pause",
                );
                let _ = ladder.apply(LadderEvent::HumanPauseEnded)?;
                trace::provenance_with(&page.run.trace, || {
                    ladder.trace_entry(page_id, &page.session, &record)
                })
                .await;
                Ok(None)
            }
            Err(error) if error.code() == HUMAN_PAUSE_DECLINED.name => {
                let record = ladder.record_step(
                    ChallengeStep::HumanPause,
                    ChallengeStepOutcome::NotCleared,
                    HUMAN_PAUSE_DECLINED.name,
                );
                let _ = ladder.apply(LadderEvent::HumanPauseEnded)?;
                trace::provenance_with(&page.run.trace, || {
                    ladder.trace_entry(page_id, &page.session, &record)
                })
                .await;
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
    async fn rejudge_after_human_pause(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        nav: LadderNavTarget<'_>,
        events: Option<&Events>,
        ladder: &mut ChallengeLadder,
        cancel_trace: &mut CancelTrace,
    ) -> Result<Option<(Navigated, ConsentObserved)>, CallError> {
        match self
            .rejudge_step_document(
                Step4Context {
                    page_id,
                    page,
                    nav,
                    events,
                },
                RejudgeStep {
                    step: ChallengeStep::HumanPause,
                    budget: None,
                    force_origin_reload: false,
                },
                None,
                ladder,
            )
            .await?
        {
            RejudgeOutcome::Passed(navigated, consent) => Ok(Some((navigated, consent))),
            RejudgeOutcome::NotCleared { reason, .. } => {
                let record = ladder.record_step(
                    ChallengeStep::HumanPause,
                    ChallengeStepOutcome::NotCleared,
                    reason,
                );
                let _ = ladder.apply(LadderEvent::HumanPauseEnded)?;
                trace::provenance_with(&page.run.trace, || {
                    ladder.trace_entry(page_id, &page.session, &record)
                })
                .await;
                Ok(None)
            }
            RejudgeOutcome::LadderTimedOut => Ok(None),
            RejudgeOutcome::LifecycleEnded(error) => Err(Self::cancel_step(
                page_id,
                page,
                ChallengeStep::HumanPause,
                error,
                ladder,
                cancel_trace,
            )
            .await),
            RejudgeOutcome::Fatal(error) => {
                cancel_trace.finish();
                page.owner.discard_cached_navigation();
                Err(error)
            }
        }
    }
}
