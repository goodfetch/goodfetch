//! Step 4 of the Challenge ladder (`challenge.solver`, ADRs 0033, 0104, 0129
//! and 0150; ticket #4400): dispatches `challenge.solve` to the single named
//! installed Challenge solver Plugin or registered SDK handler, enforces the
//! `needs_human` page-identity and challenge-context re-check
//! (`needs_human_refused`), and shares post-step Page-check re-judgement with
//! Human pause.
//!
//! Contains no solving logic, scripted interactive steps, or built-in solver
//! adapters (ADR 0150).

use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::events::Events;
use goodfetch_engine::plugin_kinds::Failure;
use goodfetch_engine::plugin_kinds::challenge::{self, ChallengeSolverDriver, RunChallengeSolver};
use goodfetch_engine::plugin_kinds::run_plugins::StartError;
use goodfetch_engine::run::accounts::RunAccounts;
use goodfetch_engine::secrets::secret_error;
use goodfetch_engine::settings::RunSettings;
use goodfetch_protocol::connection::{CALL_CANCELLED, CLOSED};
use goodfetch_protocol::page::challenge::{ChallengeStep, ChallengeStepOutcome};
use goodfetch_protocol::page::{Navigated, PAGE_CRASHED, PageId, PageResponse, WaitUntil};
use goodfetch_protocol::plugin::PluginKindName;
use goodfetch_protocol::plugin::kinds::{
    CHALLENGE_SOLVER_UNAVAILABLE, ChallengeSolveParams, ChallengeSolveResult,
};
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_CHALLENGE, TIMEOUT_PLUGIN};
use serde::Serialize;

use super::arrival;
use super::blocked;
use super::{ConsentObserved, DetectedNavigation, Pages};
use crate::cdp::CdpPage;
use crate::cdp::driver::{Arrived, ArrivedDocument};
use crate::challenge_ladder::{
    BoundedWindow, ChallengeDomFingerprint, ChallengeLadder, ChallengedPageIdentity, LadderEvent,
    NeedsHumanCheck, ReCheckedPage, RecheckMode, urls_match_ignoring_fragment,
};
use crate::page_events::PageEvents;
use crate::page_navigation::{self, Destination};
use crate::page_reads::{self, Reads};
use crate::recovery;
use crate::sessions::{OpenPage, PageEvent};
use crate::sync::{Ordering, StaticAtomicU64};
use crate::trace;

/// Guard-world script that snapshots and re-verifies the live document's
/// structural identity for Step 4 handover checks (ADR 0033; story:8-86).
const CHALLENGE_IDENTITY_READ: &str = include_str!("challenge_identity.js");

/// Monotonic token generator for guard-world challenge DOM snapshots.
static NEXT_DOM_TOKEN: StaticAtomicU64 = StaticAtomicU64::new(1);

/// Maximum characters copied from an untrusted solver's optional `reason` into
/// a step record or Run trace entry (ADR 0033).
const MAX_SOLVER_REASON_CHARS: usize = 120;

/// Navigation target threaded through Step 4 (Challenge solver) and Step 6
/// (Human pause) re-judgement.
#[derive(Clone, Copy)]
pub(super) struct LadderNavTarget<'a> {
    pub(super) destination: Destination<'a>,
    pub(super) wait_until: WaitUntil,
}

/// Outcome returned by Step 4 (`run_challenge_solver`) to
/// [`Pages::run_challenge_ladder`], keeping `CancelTrace` ownership in
/// `pages::challenge_ladder`.
pub(super) enum SolverStepOutcome {
    /// Solver cleared the challenge and the Page check confirmed it.
    Passed(Navigated, ConsentObserved),
    /// Step 4 ended and transitioned the ladder (`HumanPaused` or `Unsolved`).
    Continue,
    /// `timeout.challenge` expired; ladder is `Unsolved` and traced.
    LadderTimedOut,
    /// Page ended (`page_crashed`, `closed`, `call_cancelled`) during Step 4.
    LifecycleEnded(CallError),
    /// Hard refusal (`limit_reached`, policy/confinement refusal,
    /// `secret_unavailable`, or non-challenge `blocked`).
    Fatal(CallError),
}

/// Outcome of [`Pages::rejudge_step_document`], shared by Step 4
/// (`ChallengeSolver`) and Step 6 (`HumanPause`).
pub(super) enum RejudgeOutcome {
    /// Page check declared the challenge passed.
    Passed(Navigated, ConsentObserved),
    /// Re-judgement did not pass.
    NotCleared {
        reason: String,
        /// True only when the engine itself reloaded a fixed
        /// `Destination::Url` (with no solver-driven navigation) and received
        /// a fresh still-challenged response.
        fresh_engine_reload: bool,
    },
    /// `timeout.challenge` expired while reloading the page.
    LadderTimedOut,
    /// Page or call ended (`page_crashed`, `closed`, `call_cancelled`).
    LifecycleEnded(CallError),
    /// Hard non-challenge `blocked` refusal.
    Fatal(CallError),
}

/// Whether `error` ends the page/call lifecycle rather than failing one ladder
/// step.
pub(super) fn is_fatal_lifecycle_error(error: &CallError) -> bool {
    let code = error.code();
    code == CALL_CANCELLED.name || code == PAGE_CRASHED.name || code == CLOSED.name
}

/// Inputs describing the step whose post-step document is being re-judged.
pub(super) struct RejudgeStep {
    pub(super) step: ChallengeStep,
    pub(super) budget: Option<Duration>,
}

/// Mutable current challenged document metadata updated when re-judgement sees
/// a new challenged document.
pub(super) struct ChallengedDocument<'a> {
    pub(super) response: &'a mut PageResponse,
    pub(super) rule: &'a mut &'static str,
}

/// Context needed to re-verify page identity and live DOM integrity before
/// opening Step 6 (`HumanPaused`).
#[derive(Clone, Copy)]
struct RecheckContext<'a> {
    page_id: &'a PageId,
    page: &'a OpenPage,
    destination: Destination<'a>,
    identity: Option<&'a ChallengedPageIdentity>,
    challenged_response: &'a PageResponse,
}

/// Result of snapshotting the challenged page before Step 4 invokes a solver.
enum ChallengedSnapshot {
    /// Live page matches `ladder.url()` with its captured DOM fingerprint.
    Matched(Box<ChallengedPageIdentity>),
    /// Live page already moved off `ladder.url()` before Step 4 started.
    UrlDrifted,
    /// Non-fatal error prevented capturing the page identity (fail-closed on re-check).
    Unavailable,
}

#[derive(Serialize)]
struct ChallengeIdentityArg {
    mode: &'static str,
    token: u64,
}

impl Pages {
    /// Runs Step 4 (`solving`): snapshots the challenged page's identity,
    /// dispatches `challenge.solve` to `solver_name` (installed Challenge
    /// solver Plugin or registered SDK handler), and handles `needs_human`,
    /// `solved` (verified only by the Page check), non-clearance, timeouts,
    /// and failures — re-checking page identity and live DOM integrity before
    /// any transition into `HumanPaused`.
    #[expect(
        clippy::too_many_arguments,
        reason = "coordinates page identity, solver name, navigation target, event stream, challenged document snapshot, and ladder state"
    )]
    pub(super) async fn run_challenge_solver(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        solver_name: &str,
        nav: LadderNavTarget<'_>,
        events: Option<&Events>,
        mut doc: ChallengedDocument<'_>,
        ladder: &mut ChallengeLadder,
    ) -> Result<SolverStepOutcome, CallError> {
        let identity = match snapshot_challenged_identity(page, ladder).await {
            Ok(ChallengedSnapshot::Matched(identity)) => Some(*identity),
            Ok(ChallengedSnapshot::UrlDrifted) => {
                let record = ladder.record_step(
                    ChallengeStep::ChallengeSolver,
                    ChallengeStepOutcome::Skipped,
                    "page_url_changed",
                );
                ladder.refuse_human_pause();
                let _ = ladder.apply(LadderEvent::SolversEnded)?;
                trace::provenance_with(&page.run.trace, || {
                    ladder.trace_entry(page_id, &page.session, &record)
                })
                .await;
                return Ok(SolverStepOutcome::Continue);
            }
            Ok(ChallengedSnapshot::Unavailable) => None,
            Err(fatal) => return Ok(SolverStepOutcome::LifecycleEnded(fatal)),
        };

        let resolved = match resolve_run_solver(page_id, page, solver_name, ladder).await? {
            SolverStart::Ready(solver) => solver,
            SolverStart::Unavailable(code) => {
                let recheck = RecheckContext {
                    page_id,
                    page,
                    destination: nav.destination,
                    identity: identity.as_ref(),
                    challenged_response: doc.response,
                };
                return self
                    .finish_solver_not_passed(
                        recheck,
                        ladder,
                        ChallengeStepOutcome::ServiceFailed,
                        code,
                        RecheckMode::StrictSameDocument,
                    )
                    .await;
            }
            SolverStart::Outcome(outcome) => return Ok(outcome),
        };

        self.invoke_resolved_solver(
            page_id,
            page,
            &resolved,
            nav,
            events,
            identity.as_ref(),
            &mut doc,
            ladder,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "dispatches the resolved Step 4 solver under its bounded window and routes its outcome with page identity re-check"
    )]
    async fn invoke_resolved_solver(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        resolved: &RunChallengeSolver,
        nav: LadderNavTarget<'_>,
        events: Option<&Events>,
        identity: Option<&ChallengedPageIdentity>,
        doc: &mut ChallengedDocument<'_>,
        ladder: &mut ChallengeLadder,
    ) -> Result<SolverStepOutcome, CallError> {
        let settings = page.run.identity.settings().map(RunSettings::resolved);
        let plugin_timeout = Deadline::of_resolved(settings, &TIMEOUT_PLUGIN).duration();
        let window = ladder.solver_window(plugin_timeout);
        if window.duration().is_zero() {
            let recheck = RecheckContext {
                page_id,
                page,
                destination: nav.destination,
                identity,
                challenged_response: doc.response,
            };
            return self.finish_solver_timeout(recheck, ladder, window).await;
        }
        let step_deadline = deadline_for_window(window);
        let accounts = RunAccounts {
            identity: &page.run.identity,
            charging: &page.run.charging,
            trace: &page.run.trace,
        };
        let kind = if doc.rule.is_empty() {
            ladder.block_cause().as_str().to_owned()
        } else {
            (*doc.rule).to_owned()
        };
        let params = ChallengeSolveParams {
            url: ladder.url().to_owned(),
            kind,
            session_id: Some(page.session.0.clone()),
            page_id: Some(page_id.0.clone()),
            handler: None,
        };

        let driver = ChallengeSolverDriver::new(resolved, &accounts, &page.clock, &step_deadline);
        let solver_scope = resolved
            .sdk_client()
            .map(|client| page.owner.authorize_challenge_solver(client.clone()));
        let answer = tokio::select! {
            biased;
            ended = page.life.wait_ended() => {
                drop(solver_scope);
                return Ok(SolverStepOutcome::LifecycleEnded(ended));
            }
            answer = driver.solve(params) => answer,
        };
        drop(solver_scope);

        match answer {
            Ok(result) => {
                self.handle_solver_result(page_id, page, nav, events, identity, doc, ladder, result)
                    .await
            }
            Err(Failure::Refused(error)) => Ok(SolverStepOutcome::Fatal(error)),
            Err(Failure::DeadlineExceeded(_)) => {
                let recheck = RecheckContext {
                    page_id,
                    page,
                    destination: nav.destination,
                    identity,
                    challenged_response: doc.response,
                };
                self.finish_solver_timeout(recheck, ladder, window).await
            }
            Err(failure) => {
                let recheck = RecheckContext {
                    page_id,
                    page,
                    destination: nav.destination,
                    identity,
                    challenged_response: doc.response,
                };
                self.finish_solver_not_passed(
                    recheck,
                    ladder,
                    ChallengeStepOutcome::ServiceFailed,
                    failure.error().code(),
                    RecheckMode::StrictSameDocument,
                )
                .await
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "dispatches solved, needs_human, and not_cleared outcomes with page re-check and ladder recording"
    )]
    async fn handle_solver_result(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        nav: LadderNavTarget<'_>,
        events: Option<&Events>,
        identity: Option<&ChallengedPageIdentity>,
        doc: &mut ChallengedDocument<'_>,
        ladder: &mut ChallengeLadder,
        result: ChallengeSolveResult,
    ) -> Result<SolverStepOutcome, CallError> {
        if result.needs_human {
            let recheck = RecheckContext {
                page_id,
                page,
                destination: nav.destination,
                identity,
                challenged_response: doc.response,
            };
            return self.handle_solver_needs_human(recheck, ladder).await;
        }
        if result.solved {
            let pre_solver_response = doc.response.clone();
            let budget = Some(ladder.remaining_budget());
            return match self
                .rejudge_step_document(
                    page_id,
                    page,
                    nav,
                    events,
                    RejudgeStep {
                        step: ChallengeStep::ChallengeSolver,
                        budget,
                    },
                    Some(doc),
                    ladder,
                )
                .await?
            {
                RejudgeOutcome::Passed(navigated, consent) => {
                    Ok(SolverStepOutcome::Passed(navigated, consent))
                }
                RejudgeOutcome::NotCleared {
                    reason,
                    fresh_engine_reload,
                } => {
                    let (probe_response, mode) = if fresh_engine_reload {
                        (&*doc.response, RecheckMode::AfterEngineReload)
                    } else {
                        (&pre_solver_response, RecheckMode::StrictSameDocument)
                    };
                    let recheck = RecheckContext {
                        page_id,
                        page,
                        destination: nav.destination,
                        identity,
                        challenged_response: probe_response,
                    };
                    self.finish_solver_not_passed(
                        recheck,
                        ladder,
                        ChallengeStepOutcome::NotCleared,
                        reason,
                        mode,
                    )
                    .await
                }
                RejudgeOutcome::LadderTimedOut => Ok(SolverStepOutcome::LadderTimedOut),
                RejudgeOutcome::LifecycleEnded(error) => {
                    Ok(SolverStepOutcome::LifecycleEnded(error))
                }
                RejudgeOutcome::Fatal(error) => Ok(SolverStepOutcome::Fatal(error)),
            };
        }
        let reason = bounded_reason(result.reason.as_deref(), "not_cleared");
        let recheck = RecheckContext {
            page_id,
            page,
            destination: nav.destination,
            identity,
            challenged_response: doc.response,
        };
        self.finish_solver_not_passed(
            recheck,
            ladder,
            ChallengeStepOutcome::NotCleared,
            reason,
            RecheckMode::StrictSameDocument,
        )
        .await
    }

    /// Re-checks page identity, challenge context, and live DOM integrity
    /// before honouring a solver's `needs_human` handover (ADR 0033;
    /// story:8-86). If the page navigated, reloaded, was tampered with, or is
    /// no longer the challenged page, records `needs_human_refused` and
    /// suppresses Step 6 (`HumanPaused`).
    async fn handle_solver_needs_human(
        &self,
        recheck: RecheckContext<'_>,
        ladder: &mut ChallengeLadder,
    ) -> Result<SolverStepOutcome, CallError> {
        let check = match self
            .recheck_needs_human(recheck, RecheckMode::StrictSameDocument)
            .await
        {
            Ok(check) => check,
            Err(fatal) => return Ok(SolverStepOutcome::LifecycleEnded(fatal)),
        };
        match check {
            NeedsHumanCheck::Confirmed if ladder.human_pause_present() => {
                let record = ladder.record_step(
                    ChallengeStep::ChallengeSolver,
                    ChallengeStepOutcome::NotCleared,
                    "needs_human",
                );
                let _ = ladder.apply(LadderEvent::NeedsHumanConfirmed)?;
                trace::provenance_with(&recheck.page.run.trace, || {
                    ladder.trace_entry(recheck.page_id, &recheck.page.session, &record)
                })
                .await;
                Ok(SolverStepOutcome::Continue)
            }
            NeedsHumanCheck::Confirmed => {
                let record = ladder.record_step(
                    ChallengeStep::ChallengeSolver,
                    ChallengeStepOutcome::NotCleared,
                    "needs_human_no_channel",
                );
                let _ = ladder.apply(LadderEvent::SolversEnded)?;
                trace::provenance_with(&recheck.page.run.trace, || {
                    ladder.trace_entry(recheck.page_id, &recheck.page.session, &record)
                })
                .await;
                Ok(SolverStepOutcome::Continue)
            }
            NeedsHumanCheck::Refused(reason) => {
                let record = ladder.record_step(
                    ChallengeStep::ChallengeSolver,
                    ChallengeStepOutcome::NeedsHumanRefused,
                    reason,
                );
                ladder.refuse_human_pause();
                let _ = ladder.apply(LadderEvent::SolversEnded)?;
                trace::provenance_with(&recheck.page.run.trace, || {
                    ladder.trace_entry(recheck.page_id, &recheck.page.session, &record)
                })
                .await;
                Ok(SolverStepOutcome::Continue)
            }
        }
    }

    /// Finalizes any non-passing Step 4 exit (`solved: false`, `ServiceFailed`,
    /// `timeout.plugin`, or failed post-solve Page check): whenever the ladder
    /// could transition into Step 6 (`HumanPaused`), re-verifies page identity
    /// and live DOM integrity first, suppressing `HumanPaused` and recording
    /// `needs_human_refused` on any navigation, reload, or DOM tampering
    /// (ADR 0033; story:8-86).
    async fn finish_solver_not_passed(
        &self,
        recheck: RecheckContext<'_>,
        ladder: &mut ChallengeLadder,
        outcome: ChallengeStepOutcome,
        reason: impl Into<String>,
        mode: RecheckMode,
    ) -> Result<SolverStepOutcome, CallError> {
        let record = ladder.record_step(ChallengeStep::ChallengeSolver, outcome, reason);
        let refused_reason = if ladder.human_pause_present() {
            match self.recheck_needs_human(recheck, mode).await {
                Ok(NeedsHumanCheck::Confirmed) => None,
                Ok(NeedsHumanCheck::Refused(refused)) => {
                    ladder.refuse_human_pause();
                    Some(refused)
                }
                Err(fatal) => return Ok(SolverStepOutcome::LifecycleEnded(fatal)),
            }
        } else {
            None
        };
        let _ = ladder.apply(LadderEvent::SolversEnded)?;
        trace::provenance_with(&recheck.page.run.trace, || {
            ladder.trace_entry(recheck.page_id, &recheck.page.session, &record)
        })
        .await;
        if let Some(refused) = refused_reason {
            let refused_record = ladder.record_step(
                ChallengeStep::ChallengeSolver,
                ChallengeStepOutcome::NeedsHumanRefused,
                refused,
            );
            trace::provenance_with(&recheck.page.run.trace, || {
                ladder.trace_entry(recheck.page_id, &recheck.page.session, &refused_record)
            })
            .await;
        }
        Ok(SolverStepOutcome::Continue)
    }

    async fn recheck_needs_human(
        &self,
        recheck: RecheckContext<'_>,
        mode: RecheckMode,
    ) -> Result<NeedsHumanCheck, CallError> {
        let Some(expected) = recheck.identity else {
            return Ok(NeedsHumanCheck::Refused("page_identity_unavailable"));
        };
        let live = match page_reads::current_document(&CdpPage::of(&recheck.page.driver)).await {
            Ok(doc) => doc,
            Err(error) if is_fatal_lifecycle_error(&error) => return Err(error),
            Err(_) => return Ok(NeedsHumanCheck::Refused("page_identity_unavailable")),
        };
        let identity_probe = ReCheckedPage {
            live_url: live.url.clone(),
            live_loader: live.loader.clone(),
            generation: recheck.page.owner.document_generation(),
            events_url: recheck.page.owner.current_url(),
            detected_cause: Some(expected.block_cause.clone()),
            dom: expected.dom.clone(),
        };
        if let refused @ NeedsHumanCheck::Refused(_) = expected.verify(&identity_probe, mode) {
            return Ok(refused);
        }

        let live_dom = match read_challenge_dom(recheck.page, "verify", expected.dom_token).await {
            Ok(Some(dom)) => dom,
            Err(error) if is_fatal_lifecycle_error(&error) => return Err(error),
            Ok(None) | Err(_) => return Ok(NeedsHumanCheck::Refused("page_identity_unavailable")),
        };

        let mut probe_response = recheck.challenged_response.clone();
        let judging = arrival::judging(
            recheck.page,
            recheck.page_id,
            recheck.destination,
            self.blocks.as_ref(),
        );
        let detected = match self
            .detect_navigation(
                recheck.page,
                &judging,
                &mut probe_response,
                live.loader.as_deref(),
                false,
            )
            .await
        {
            Ok(detected) => detected,
            Err(error) if is_fatal_lifecycle_error(&error) => return Err(error),
            Err(_) => return Ok(NeedsHumanCheck::Refused("page_identity_unavailable")),
        };
        let detected_cause = detected
            .block
            .filter(crate::blocks::Block::checks_the_browser)
            .map(|block| block.cause);
        let observed = ReCheckedPage {
            live_url: live.url,
            live_loader: live.loader,
            generation: recheck.page.owner.document_generation(),
            events_url: recheck.page.owner.current_url(),
            detected_cause,
            dom: live_dom,
        };
        Ok(expected.verify(&observed, mode))
    }

    async fn finish_solver_timeout(
        &self,
        recheck: RecheckContext<'_>,
        ladder: &mut ChallengeLadder,
        window: BoundedWindow,
    ) -> Result<SolverStepOutcome, CallError> {
        match window {
            BoundedWindow::Step(_) => {
                self.finish_solver_not_passed(
                    recheck,
                    ladder,
                    ChallengeStepOutcome::TimedOut,
                    "timeout.plugin",
                    RecheckMode::StrictSameDocument,
                )
                .await
            }
            BoundedWindow::Ladder(_) => {
                let record = ladder.record_step(
                    ChallengeStep::ChallengeSolver,
                    ChallengeStepOutcome::TimedOut,
                    "timeout.challenge",
                );
                let _ = ladder.apply(LadderEvent::LadderDeadline)?;
                trace::provenance_with(&recheck.page.run.trace, || {
                    ladder.trace_entry(recheck.page_id, &recheck.page.session, &record)
                })
                .await;
                Ok(SolverStepOutcome::LadderTimedOut)
            }
        }
    }

    /// Re-judges the page after a solver (`ChallengeStep::ChallengeSolver`) or
    /// person (`ChallengeStep::HumanPause`) reports clearance: only the Page
    /// check declares a Challenge passed (ADRs 0006 and 0033; #1067, #4400).
    #[expect(
        clippy::too_many_arguments,
        reason = "shared post-step re-judgement for Step 4 (ChallengeSolver) and Step 6 (HumanPause)"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "handles unjudged document or bounded reload plus block detection, Page check, and ladder state transition in one canonical path"
    )]
    pub(super) async fn rejudge_step_document(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        nav: LadderNavTarget<'_>,
        events: Option<&Events>,
        step: RejudgeStep,
        doc: Option<&mut ChallengedDocument<'_>>,
        ladder: &mut ChallengeLadder,
    ) -> Result<RejudgeOutcome, CallError> {
        let LadderNavTarget {
            destination,
            wait_until,
        } = nav;
        let (mut response, loader, received, read_encoding, from_unjudged) =
            if let Some((response, received, _requested)) = page.owner.take_unjudged_document() {
                let loader = Some(PageEvents::loader_of(&response.request_id).to_owned());
                (response, loader, received, true, true)
            } else {
                let again = match destination {
                    Destination::Url(url) => Destination::Url(url),
                    Destination::Reload | Destination::Back | Destination::Forward => {
                        Destination::Reload
                    }
                };
                let navigate = page.life.call(
                    PageEvent::Goto,
                    page_navigation::navigate(
                        &page.owner,
                        page.driver.clone(),
                        again,
                        wait_until,
                        None,
                    ),
                );
                let arrived = match step.budget {
                    Some(budget) => {
                        tokio::select! {
                            biased;
                            ended = page.life.wait_ended() => {
                                return Ok(RejudgeOutcome::LifecycleEnded(ended));
                            }
                            () = page.clock.sleep(budget) => {
                                let record = ladder.record_step(
                                    step.step,
                                    ChallengeStepOutcome::TimedOut,
                                    "timeout.challenge",
                                );
                                let _ = ladder.apply(LadderEvent::LadderDeadline)?;
                                trace::provenance_with(&page.run.trace, || {
                                    ladder.trace_entry(page_id, &page.session, &record)
                                })
                                .await;
                                return Ok(RejudgeOutcome::LadderTimedOut);
                            }
                            arrived = navigate => arrived,
                        }
                    }
                    None => navigate.await,
                };
                let page_navigation::NavigationArrived {
                    arrived,
                    read_encoding,
                } = match arrived {
                    Ok(arrived) => arrived,
                    Err(error) if is_fatal_lifecycle_error(&error) => {
                        return Ok(RejudgeOutcome::LifecycleEnded(error));
                    }
                    Err(error) => {
                        return Ok(RejudgeOutcome::NotCleared {
                            reason: error.code().to_owned(),
                            fresh_engine_reload: false,
                        });
                    }
                };
                let arrived_doc = match events {
                    Some(events) => arrival::arrived(page_id, arrived, events).await,
                    None => match arrived {
                        Arrived::Document(doc) => doc.map(|doc| *doc),
                        Arrived::Download { .. } => None,
                    },
                };
                let Some(ArrivedDocument { response, loader }) = arrived_doc else {
                    return Ok(RejudgeOutcome::NotCleared {
                        reason: "no_document".to_owned(),
                        fresh_engine_reload: false,
                    });
                };
                page.owner.mark_document_judged(&response.request_id);
                let received = page
                    .owner
                    .response_answered_at(&response.request_id)
                    .unwrap_or_else(|| page.clock.wall());
                (response, loader, received, read_encoding, false)
            };

        super::record_navigation_observation(
            page,
            loader
                .as_deref()
                .or_else(|| Some(PageEvents::loader_of(&response.request_id))),
        );
        let judging = arrival::judging(page, page_id, destination, self.blocks.as_ref());
        let DetectedNavigation {
            block,
            consent_observed,
            read,
        } = match self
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
            Err(error) => return Ok(RejudgeOutcome::LifecycleEnded(error)),
        };
        if let Some(new_block) = block {
            if new_block.checks_the_browser() {
                let cause_name = new_block.cause.as_str().to_owned();
                let fresh_engine_reload =
                    !from_unjudged && matches!(destination, Destination::Url(_));
                if fresh_engine_reload || urls_match_ignoring_fragment(&response.url, ladder.url())
                {
                    ladder.update_document(new_block.cause, response.url.clone(), response.status);
                    if let Some(doc) = doc {
                        *doc.response = response;
                        *doc.rule = new_block.rule;
                    }
                }
                return Ok(RejudgeOutcome::NotCleared {
                    reason: format!("still_{cause_name}"),
                    fresh_engine_reload,
                });
            }
            return Ok(RejudgeOutcome::Fatal(blocked::blocked(
                new_block, &response, received,
            )));
        }

        match recovery::judge_with_read(&judging, &response, read).await {
            Ok(()) => {
                let record = ladder.record_step(
                    step.step,
                    ChallengeStepOutcome::Passed,
                    "page_check_passed",
                );
                let _ = ladder.apply(LadderEvent::PageCheckPassed)?;
                trace::provenance_with(&page.run.trace, || {
                    ladder.trace_entry(page_id, &page.session, &record)
                })
                .await;
                Ok(RejudgeOutcome::Passed(
                    Navigated {
                        response: Some(response),
                    },
                    consent_observed,
                ))
            }
            Err(error) => Ok(RejudgeOutcome::NotCleared {
                reason: format!("page_check_{}", error.code()),
                fresh_engine_reload: false,
            }),
        }
    }
}

enum SolverStart {
    Ready(RunChallengeSolver),
    Unavailable(&'static str),
    Outcome(SolverStepOutcome),
}

async fn resolve_run_solver(
    page_id: &PageId,
    page: &OpenPage,
    solver_name: &str,
    ladder: &mut ChallengeLadder,
) -> Result<SolverStart, CallError> {
    let settings = page.run.identity.settings().map(RunSettings::resolved);
    let remaining = ladder.remaining_budget();
    let started = tokio::select! {
        biased;
        ended = page.life.wait_ended() => {
            return Ok(SolverStart::Outcome(SolverStepOutcome::LifecycleEnded(ended)));
        }
        () = page.clock.sleep(remaining) => {
            let record = ladder.record_step(
                ChallengeStep::ChallengeSolver,
                ChallengeStepOutcome::TimedOut,
                "timeout.challenge",
            );
            let _ = ladder.apply(LadderEvent::LadderDeadline)?;
            trace::provenance_with(&page.run.trace, || {
                ladder.trace_entry(page_id, &page.session, &record)
            })
            .await;
            return Ok(SolverStart::Outcome(SolverStepOutcome::LadderTimedOut));
        }
        started = page.run.plugins.plugin_of_kind_for_run(
            solver_name,
            &PluginKindName::CHALLENGE,
            settings,
            page.run.keys.secrets(),
            challenge::unavailable,
        ) => started,
    };
    match started {
        Ok(resolved) => Ok(SolverStart::Ready(RunChallengeSolver::from_resolved(
            solver_name.to_owned(),
            resolved,
        ))),
        Err(StartError::Secret(error)) => Ok(SolverStart::Outcome(SolverStepOutcome::Fatal(
            secret_error(&error),
        ))),
        Err(StartError::Refused(error)) if error.code() == CHALLENGE_SOLVER_UNAVAILABLE.name => {
            Ok(SolverStart::Unavailable(error.code()))
        }
        Err(StartError::Refused(error)) => {
            Ok(SolverStart::Outcome(SolverStepOutcome::Fatal(error)))
        }
    }
}

async fn read_challenge_dom(
    page: &OpenPage,
    mode: &'static str,
    token: u64,
) -> Result<Option<ChallengeDomFingerprint>, CallError> {
    Reads::of(CdpPage::of(&page.driver))
        .in_page_typed::<_, ChallengeDomFingerprint>(
            CHALLENGE_IDENTITY_READ,
            ChallengeIdentityArg { mode, token },
            "challenge_identity",
        )
        .await
}

async fn snapshot_challenged_identity(
    page: &OpenPage,
    ladder: &ChallengeLadder,
) -> Result<ChallengedSnapshot, CallError> {
    let generation = page.owner.document_generation();
    let live = match page_reads::current_document(&CdpPage::of(&page.driver)).await {
        Ok(doc) => doc,
        Err(error) if is_fatal_lifecycle_error(&error) => return Err(error),
        Err(_) => return Ok(ChallengedSnapshot::Unavailable),
    };
    if !urls_match_ignoring_fragment(&live.url, ladder.url()) {
        return Ok(ChallengedSnapshot::UrlDrifted);
    }
    let dom_token = NEXT_DOM_TOKEN.fetch_add(1, Ordering::Relaxed);
    let dom = match read_challenge_dom(page, "snapshot", dom_token).await {
        Ok(Some(dom)) => dom,
        Err(error) if is_fatal_lifecycle_error(&error) => return Err(error),
        Ok(None) | Err(_) => return Ok(ChallengedSnapshot::Unavailable),
    };
    Ok(ChallengedSnapshot::Matched(Box::new(
        ChallengedPageIdentity {
            url: live.url,
            loader: live.loader,
            generation,
            block_cause: ladder.block_cause().clone(),
            dom_token,
            dom,
        },
    )))
}

fn deadline_for_window(window: BoundedWindow) -> Deadline {
    let setting = match window {
        BoundedWindow::Step(_) => &TIMEOUT_PLUGIN,
        BoundedWindow::Ladder(_) => &TIMEOUT_CHALLENGE,
    };
    let millis = u64::try_from(window.duration().as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    Deadline::given(setting, millis, SettingsLayer::Default)
}

fn bounded_reason(raw: Option<&str>, fallback: &str) -> String {
    match raw.map(str::trim).filter(|text| !text.is_empty()) {
        Some(text) => text.chars().take(MAX_SOLVER_REASON_CHARS).collect(),
        None => fallback.to_owned(),
    }
}
