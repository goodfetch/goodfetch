//! Step 4 of the Challenge ladder (`challenge.solver`, ADRs 0033, 0104, 0129
//! and 0150; ticket #4400): dispatches `challenge.solve` to the single named
//! installed Challenge solver Plugin or registered SDK handler, enforces the
//! `needs_human` page-identity and challenge-context re-check
//! (`needs_human_refused`), and shares post-step Page-check re-judgement with
//! Human pause.
//!
//! Contains no solving logic, scripted interactive steps, or built-in solver
//! adapters (ADR 0150).

use std::collections::BTreeMap;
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
use goodfetch_protocol::page::challenge::{
    ChallengeStep, ChallengeStepOutcome, ChallengeStepRecord,
};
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
use crate::cdp::driver::{Arrived, ArrivedDocument};
use crate::cdp::{CdpPage, ChildFrameSnapshot, OopifSnapshotTarget, PiercedDomSnapshot};
use crate::challenge_ladder::{
    BoundedWindow, ChallengeGuardDom, ChallengeLadder, ChallengedPageIdentity, ChildFrameIdentity,
    LadderEvent, NeedsHumanCheck, OopifGuardDom, PageMutatorEpochs, PiercedDomIdentity,
    PiercedReloadIdentity, ReCheckedMetadata, ReCheckedPage, RecheckMode,
    urls_match_ignoring_fragment,
};
use crate::page_events::PageEvents;
use crate::page_navigation::{self, Destination};
use crate::page_reads::{self, Reads};
use crate::recovery;
use crate::sessions::{OpenPage, PageEvent};
use crate::sync::{Ordering, StaticAtomicU64};
use crate::trace;

/// Guard-world script that snapshots and re-verifies runtime DOM node
/// preservation, rendered text, and CSSOM stylesheets for Step 4 handover
/// checks (ADR 0033; story:8-86).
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

/// Shared per-step page, navigation, and event context threaded through Step 4
/// and post-step re-judgement.
#[derive(Clone, Copy)]
pub(super) struct Step4Context<'a> {
    pub(super) page_id: &'a PageId,
    pub(super) page: &'a OpenPage,
    pub(super) nav: LadderNavTarget<'a>,
    pub(super) events: Option<&'a Events>,
}

impl<'a> Step4Context<'a> {
    const fn recheck(
        self,
        identity: Option<&'a ChallengedPageIdentity>,
        challenged_response: &'a PageResponse,
    ) -> RecheckContext<'a> {
        RecheckContext {
            ctx: self,
            identity,
            challenged_response,
        }
    }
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
        /// True only when the engine itself reloaded a fixed pre-Step-4 URL
        /// (with no solver-driven navigation) and received a fresh
        /// still-challenged response.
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

/// Context needed to re-verify page identity, frame tree, mutator epochs,
/// pierced DOM, and CSSOM integrity before opening Step 6 (`HumanPaused`).
#[derive(Clone, Copy)]
struct RecheckContext<'a> {
    ctx: Step4Context<'a>,
    identity: Option<&'a ChallengedPageIdentity>,
    challenged_response: &'a PageResponse,
}

/// Result of snapshotting the challenged page before Step 4 invokes a solver.
enum ChallengedSnapshot {
    /// Live page matches `ladder.url()` and `challenged_response`'s loader with
    /// its captured frame tree, pierced DOM, guard DOM/CSSOM, and mutator epochs.
    Matched(Box<ChallengedPageIdentity>),
    /// Live page moved off `ladder.url()` or superseded `challenged_response`'s
    /// document before Step 4 started.
    Drifted(&'static str),
    /// Non-fatal error prevented capturing a stable baseline (fail-closed on re-check).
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
    /// and failures — re-checking page identity, frame tree, mutator epochs,
    /// pierced DOM, and CSSOM before any transition into `HumanPaused`.
    pub(super) async fn run_challenge_solver(
        &self,
        ctx: Step4Context<'_>,
        solver_name: &str,
        mut doc: ChallengedDocument<'_>,
        ladder: &mut ChallengeLadder,
    ) -> Result<SolverStepOutcome, CallError> {
        let identity = match snapshot_challenged_identity(ctx.page, ladder, doc.response).await {
            Ok(ChallengedSnapshot::Matched(identity)) => Some(*identity),
            Ok(ChallengedSnapshot::Drifted(reason)) => {
                let record = ladder.record_step(
                    ChallengeStep::ChallengeSolver,
                    ChallengeStepOutcome::Skipped,
                    reason,
                );
                ladder.refuse_human_pause();
                let _ = ladder.apply(LadderEvent::SolversEnded)?;
                trace_step(ctx.page_id, ctx.page, ladder, &record).await;
                return Ok(SolverStepOutcome::Continue);
            }
            Ok(ChallengedSnapshot::Unavailable) => None,
            Err(fatal) => return Ok(SolverStepOutcome::LifecycleEnded(fatal)),
        };

        let resolved = match resolve_run_solver(ctx.page_id, ctx.page, solver_name, ladder).await? {
            SolverStart::Ready(solver) => solver,
            SolverStart::Unavailable(code) => {
                return self
                    .finish_solver_not_passed(
                        ctx.recheck(identity.as_ref(), doc.response),
                        ladder,
                        ChallengeStepOutcome::ServiceFailed,
                        code,
                        RecheckMode::StrictSameDocument,
                    )
                    .await;
            }
            SolverStart::Outcome(outcome) => return Ok(outcome),
        };

        self.invoke_resolved_solver(ctx, &resolved, identity.as_ref(), &mut doc, ladder)
            .await
    }

    async fn invoke_resolved_solver(
        &self,
        ctx: Step4Context<'_>,
        resolved: &RunChallengeSolver,
        identity: Option<&ChallengedPageIdentity>,
        doc: &mut ChallengedDocument<'_>,
        ladder: &mut ChallengeLadder,
    ) -> Result<SolverStepOutcome, CallError> {
        let settings = ctx.page.run.identity.settings().map(RunSettings::resolved);
        let plugin_timeout = Deadline::of_resolved(settings, &TIMEOUT_PLUGIN).duration();
        let window = ladder.solver_window(plugin_timeout);
        if window.duration().is_zero() {
            return self
                .finish_solver_timeout(ctx.recheck(identity, doc.response), ladder, window)
                .await;
        }
        let step_deadline = deadline_for_window(window);
        let accounts = RunAccounts {
            identity: &ctx.page.run.identity,
            charging: &ctx.page.run.charging,
            trace: &ctx.page.run.trace,
        };
        let kind = if doc.rule.is_empty() {
            ladder.block_cause().as_str().to_owned()
        } else {
            (*doc.rule).to_owned()
        };
        let params = ChallengeSolveParams {
            url: ladder.url().to_owned(),
            kind,
            session_id: Some(ctx.page.session.0.clone()),
            page_id: Some(ctx.page_id.0.clone()),
            handler: None,
        };

        let driver =
            ChallengeSolverDriver::new(resolved, &accounts, &ctx.page.clock, &step_deadline);
        let solver_scope = resolved
            .sdk_client()
            .map(|client| ctx.page.owner.authorize_challenge_solver(client.clone()));
        let answer = tokio::select! {
            biased;
            ended = ctx.page.life.wait_ended() => {
                drop(solver_scope);
                return Ok(SolverStepOutcome::LifecycleEnded(ended));
            }
            answer = driver.solve(params) => answer,
        };
        drop(solver_scope);

        match answer {
            Ok(result) => {
                self.handle_solver_result(ctx, identity, doc, ladder, result)
                    .await
            }
            Err(Failure::Refused(error)) => Ok(SolverStepOutcome::Fatal(error)),
            Err(Failure::DeadlineExceeded(_)) => {
                self.finish_solver_timeout(ctx.recheck(identity, doc.response), ladder, window)
                    .await
            }
            Err(failure) => {
                self.finish_solver_not_passed(
                    ctx.recheck(identity, doc.response),
                    ladder,
                    ChallengeStepOutcome::ServiceFailed,
                    failure.error().code(),
                    RecheckMode::StrictSameDocument,
                )
                .await
            }
        }
    }

    async fn handle_solver_result(
        &self,
        ctx: Step4Context<'_>,
        identity: Option<&ChallengedPageIdentity>,
        doc: &mut ChallengedDocument<'_>,
        ladder: &mut ChallengeLadder,
        result: ChallengeSolveResult,
    ) -> Result<SolverStepOutcome, CallError> {
        if result.needs_human {
            return self
                .handle_solver_needs_human(ctx.recheck(identity, doc.response), ladder)
                .await;
        }
        if result.solved {
            let pre_solver_response = doc.response.clone();
            let budget = Some(ladder.remaining_budget());
            return match self
                .rejudge_step_document(
                    ctx,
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
                    self.finish_solver_not_passed(
                        ctx.recheck(identity, probe_response),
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
        self.finish_solver_not_passed(
            ctx.recheck(identity, doc.response),
            ladder,
            ChallengeStepOutcome::NotCleared,
            reason,
            RecheckMode::StrictSameDocument,
        )
        .await
    }

    /// Re-checks page identity, challenge context, frame tree, mutator epochs,
    /// pierced DOM, and CSSOM before honouring a solver's `needs_human`
    /// handover (ADR 0033; story:8-86). If any check fails, records
    /// `needs_human_refused` and suppresses Step 6 (`HumanPaused`).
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
                trace_step(recheck.ctx.page_id, recheck.ctx.page, ladder, &record).await;
                Ok(SolverStepOutcome::Continue)
            }
            NeedsHumanCheck::Confirmed => {
                let record = ladder.record_step(
                    ChallengeStep::ChallengeSolver,
                    ChallengeStepOutcome::NotCleared,
                    "needs_human_no_channel",
                );
                let _ = ladder.apply(LadderEvent::SolversEnded)?;
                trace_step(recheck.ctx.page_id, recheck.ctx.page, ladder, &record).await;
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
                trace_step(recheck.ctx.page_id, recheck.ctx.page, ladder, &record).await;
                Ok(SolverStepOutcome::Continue)
            }
        }
    }

    /// Finalizes any non-passing Step 4 exit (`solved: false`, `ServiceFailed`,
    /// `timeout.plugin`, or failed post-solve Page check): whenever the ladder
    /// could transition into Step 6 (`HumanPaused`), re-verifies page identity
    /// and live DOM integrity first, suppressing `HumanPaused` and recording
    /// `needs_human_refused` on any drift or tampering (ADR 0033; story:8-86).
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
        trace_step(recheck.ctx.page_id, recheck.ctx.page, ladder, &record).await;
        if let Some(refused) = refused_reason {
            let refused_record = ladder.record_step(
                ChallengeStep::ChallengeSolver,
                ChallengeStepOutcome::NeedsHumanRefused,
                refused,
            );
            trace_step(
                recheck.ctx.page_id,
                recheck.ctx.page,
                ladder,
                &refused_record,
            )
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
        let page = recheck.ctx.page;
        let gen_before = page.owner.document_generation();
        let epochs_before = read_mutator_epochs(page);
        let snap = match page_reads::challenge_page_snapshot(&CdpPage::of(&page.driver)).await {
            Ok(snap) => snap,
            Err(error) if is_fatal_lifecycle_error(&error) => return Err(error),
            Err(_) => return Ok(NeedsHumanCheck::Refused("page_identity_unavailable")),
        };
        let child_frames = convert_child_frames(snap.child_frames);
        let pierced_dom = convert_pierced_dom(snap.pierced_dom);
        let events_url_before = page.owner.current_url();
        if let refused @ NeedsHumanCheck::Refused(_) = expected.verify_metadata(
            &ReCheckedMetadata {
                live_url: &snap.url,
                live_loader: snap.loader.as_deref(),
                generation: gen_before,
                events_url: events_url_before.as_deref(),
                mutator_epochs: epochs_before,
                child_frames: &child_frames,
            },
            mode,
        ) {
            return Ok(refused);
        }

        let (live_guard_dom, live_oopif_guards) =
            match read_challenge_guards(page, &snap.oopifs, "verify", expected.dom_token).await {
                Ok(Some(guards)) => guards,
                Err(error) if is_fatal_lifecycle_error(&error) => return Err(error),
                Ok(None) | Err(_) => {
                    return Ok(NeedsHumanCheck::Refused("page_identity_unavailable"));
                }
            };

        let mut probe_response = recheck.challenged_response.clone();
        let judging = arrival::judging(
            page,
            recheck.ctx.page_id,
            recheck.ctx.nav.destination,
            self.blocks.as_ref(),
        );
        let detected = match self
            .detect_navigation(
                page,
                &judging,
                &mut probe_response,
                snap.loader.as_deref(),
                false,
            )
            .await
        {
            Ok(detected) => detected,
            Err(error) if is_fatal_lifecycle_error(&error) => return Err(error),
            Err(_) => return Ok(NeedsHumanCheck::Refused("page_identity_unavailable")),
        };
        let gen_after = page.owner.document_generation();
        if gen_after != gen_before {
            return Ok(NeedsHumanCheck::Refused("page_document_changed"));
        }
        let epochs_after = read_mutator_epochs(page);
        if epochs_after != expected.mutator_epochs {
            return Ok(NeedsHumanCheck::Refused("page_dom_tampered"));
        }
        let detected_cause = detected
            .block
            .filter(crate::blocks::Block::checks_the_browser)
            .map(|block| block.cause);
        let observed = ReCheckedPage {
            live_url: snap.url,
            live_loader: snap.loader,
            generation: gen_after,
            events_url: page.owner.current_url(),
            mutator_epochs: epochs_after,
            child_frames,
            detected_cause,
            pierced_dom,
            guard_dom: live_guard_dom,
            oopif_guard_doms: live_oopif_guards,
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
                trace_step(recheck.ctx.page_id, recheck.ctx.page, ladder, &record).await;
                Ok(SolverStepOutcome::LadderTimedOut)
            }
        }
    }

    /// Re-judges the page after a solver (`ChallengeStep::ChallengeSolver`) or
    /// person (`ChallengeStep::HumanPause`) reports clearance: only the Page
    /// check declares a Challenge passed (ADRs 0006 and 0033; #1067, #4400).
    #[expect(
        clippy::too_many_lines,
        reason = "handles unjudged document or bounded reload plus block detection, Page check, and ladder state transition in one canonical path"
    )]
    pub(super) async fn rejudge_step_document(
        &self,
        ctx: Step4Context<'_>,
        step: RejudgeStep,
        doc: Option<&mut ChallengedDocument<'_>>,
        ladder: &mut ChallengeLadder,
    ) -> Result<RejudgeOutcome, CallError> {
        let Step4Context {
            page_id,
            page,
            nav:
                LadderNavTarget {
                    destination,
                    wait_until,
                },
            events,
        } = ctx;
        let fixed_url = ladder.url().to_owned();
        let (mut response, loader, received, read_encoding, from_unjudged) =
            if let Some((response, received, _requested)) = page.owner.take_unjudged_document() {
                let loader = Some(PageEvents::loader_of(&response.request_id).to_owned());
                (response, loader, received, true, true)
            } else {
                let again = match (step.step, destination) {
                    (_, Destination::Url(url)) => Destination::Url(url),
                    (
                        ChallengeStep::ChallengeSolver,
                        Destination::Reload | Destination::Back | Destination::Forward,
                    ) => Destination::Url(&fixed_url),
                    (_, Destination::Reload | Destination::Back | Destination::Forward) => {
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
                                trace_step(page_id, page, ladder, &record).await;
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
                let fresh_engine_reload = !from_unjudged
                    && (step.step == ChallengeStep::ChallengeSolver
                        || matches!(destination, Destination::Url(_)));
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
                trace_step(page_id, page, ladder, &record).await;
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
            trace_step(page_id, page, ladder, &record).await;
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

fn read_mutator_epochs(page: &OpenPage) -> PageMutatorEpochs {
    PageMutatorEpochs {
        init_scripts: page.owner.init_script_generation(),
        routes: page.owner.route_generation(),
        external_drivers: page.driver.other_code_generation(),
    }
}

fn convert_child_frames(
    frames: BTreeMap<String, ChildFrameSnapshot>,
) -> BTreeMap<String, ChildFrameIdentity> {
    frames
        .into_iter()
        .map(|(id, frame)| {
            (
                id,
                ChildFrameIdentity {
                    frame_id: frame.frame_id,
                    parent_id: frame.parent_id,
                    url: frame.url,
                    loader: frame.loader,
                },
            )
        })
        .collect()
}

fn convert_pierced_dom(dom: PiercedDomSnapshot) -> PiercedDomIdentity {
    PiercedDomIdentity {
        exact_digest: dom.exact_digest,
        reload_structure: PiercedReloadIdentity {
            closed_shadow_roots: dom.reload_structure.closed_shadow_roots,
            open_shadow_roots: dom.reload_structure.open_shadow_roots,
            password_inputs: dom.reload_structure.password_inputs,
            forms: dom.reload_structure.forms,
            editable_inputs: dom.reload_structure.editable_inputs,
            embed_owners: dom.reload_structure.embed_owners,
            headings: dom.reload_structure.headings,
            links: dom.reload_structure.links,
            body_landmarks: dom.reload_structure.body_landmarks,
            normalized_text_digest: dom.reload_structure.normalized_text_digest,
        },
    }
}

async fn trace_step(
    page_id: &PageId,
    page: &OpenPage,
    ladder: &ChallengeLadder,
    record: &ChallengeStepRecord,
) {
    trace::provenance_with(&page.run.trace, || {
        ladder.trace_entry(page_id, &page.session, record)
    })
    .await;
}

async fn read_challenge_guards(
    page: &OpenPage,
    oopifs: &[OopifSnapshotTarget],
    mode: &'static str,
    token: u64,
) -> Result<Option<(ChallengeGuardDom, Vec<OopifGuardDom>)>, CallError> {
    let reads = Reads::of(CdpPage::of(&page.driver));
    let arg = ChallengeIdentityArg { mode, token };
    let Some(main) = reads
        .in_page_typed::<_, ChallengeGuardDom>(CHALLENGE_IDENTITY_READ, &arg, "challenge_identity")
        .await?
    else {
        return Ok(None);
    };
    let mut per_oopif = Vec::with_capacity(oopifs.len());
    for oopif in oopifs {
        let Some((_, guard_dom)) = reads
            .in_target_frame_typed::<_, ChallengeGuardDom>(
                (&oopif.session, &oopif.frame_id),
                CHALLENGE_IDENTITY_READ,
                &arg,
                "challenge_identity",
            )
            .await?
        else {
            return Ok(None);
        };
        per_oopif.push(OopifGuardDom {
            frame_id: oopif.frame_id.clone(),
            base_url: oopif.base_url.clone(),
            guard_dom,
        });
    }
    Ok(Some((main, per_oopif)))
}

async fn snapshot_challenged_identity(
    page: &OpenPage,
    ladder: &ChallengeLadder,
    challenged_response: &PageResponse,
) -> Result<ChallengedSnapshot, CallError> {
    let expected_loader = PageEvents::loader_of(&challenged_response.request_id);
    for _attempt in 0..2 {
        let gen_before = page.owner.document_generation();
        let snap = match page_reads::challenge_page_snapshot(&CdpPage::of(&page.driver)).await {
            Ok(snap) => snap,
            Err(error) if is_fatal_lifecycle_error(&error) => return Err(error),
            Err(_) => return Ok(ChallengedSnapshot::Unavailable),
        };
        if !urls_match_ignoring_fragment(&snap.url, ladder.url())
            || page
                .owner
                .current_url()
                .as_deref()
                .is_some_and(|url| !urls_match_ignoring_fragment(url, ladder.url()))
        {
            return Ok(ChallengedSnapshot::Drifted("page_url_changed"));
        }
        if snap.loader.as_deref() != Some(expected_loader) {
            return Ok(ChallengedSnapshot::Drifted("page_document_changed"));
        }
        let mutator_epochs = read_mutator_epochs(page);
        let dom_token = NEXT_DOM_TOKEN.fetch_add(1, Ordering::Relaxed);
        let (guard_dom, oopif_guard_doms) =
            match read_challenge_guards(page, &snap.oopifs, "snapshot", dom_token).await {
                Ok(Some(guards)) => guards,
                Err(error) if is_fatal_lifecycle_error(&error) => return Err(error),
                Ok(None) | Err(_) => return Ok(ChallengedSnapshot::Unavailable),
            };
        let gen_after = page.owner.document_generation();
        if gen_after != gen_before {
            continue;
        }
        let epochs_after = read_mutator_epochs(page);
        if epochs_after != mutator_epochs {
            continue;
        }
        return Ok(ChallengedSnapshot::Matched(Box::new(
            ChallengedPageIdentity {
                url: snap.url,
                loader: snap.loader,
                generation: gen_after,
                block_cause: ladder.block_cause().clone(),
                dom_token,
                mutator_epochs: epochs_after,
                child_frames: convert_child_frames(snap.child_frames),
                pierced_dom: convert_pierced_dom(snap.pierced_dom),
                guard_dom,
                oopif_guard_doms,
            },
        )));
    }
    Ok(ChallengedSnapshot::Unavailable)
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
