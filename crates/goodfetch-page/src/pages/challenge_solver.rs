//! Step 4 of the Challenge ladder (`challenge.solver`, ADRs 0033, 0104, 0129
//! and 0150; ticket #4400): dispatches `challenge.solve` to the single named
//! installed Challenge solver Plugin or registered SDK handler, enforces the
//! `needs_human` page-identity and challenge-context re-check
//! (`needs_human_refused`), and shares post-step Page-check re-judgement with
//! Human pause.
//!
//! Contains no solving logic, scripted interactive steps, or built-in solver
//! adapters (ADR 0150).

mod identity;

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

use self::identity::{
    ChallengedSnapshot, convert_child_frames, convert_pierced_dom, read_challenge_guards,
    read_mutator_epochs, snapshot_challenged_identity,
};
use super::arrival;
use super::blocked;
use super::{ConsentObserved, DetectedNavigation, Pages};
use crate::cdp::CdpPage;
use crate::cdp::driver::{Arrived, ArrivedDocument};
use crate::challenge_ladder::{
    BoundedWindow, ChallengeLadder, ChallengedPageIdentity, LadderEvent, NeedsHumanCheck,
    ReCheckedMetadata, ReCheckedPage, RecheckMode, urls_match_ignoring_fragment,
};
use crate::page_events::PageEvents;
use crate::page_navigation::{self, Destination};
use crate::page_reads;
use crate::recovery;
use crate::sessions::{OpenPage, PageEvent};
use crate::trace;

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

/// Tracks the resolved SDK solver Connection and whether any route or external
/// CDP driver (`page.lend` / `page.new_cdp_session`) was active on the page or
/// Session before or during Step 4 (ADR 0033; #4400).
#[derive(Clone, Copy, Default)]
struct SolverMutatorAudit<'a> {
    client: Option<&'a goodfetch_engine::client::Client>,
    had_active_route: bool,
    had_active_external_driver: bool,
}

impl<'a> Step4Context<'a> {
    const fn recheck(
        self,
        identity: Option<&'a ChallengedPageIdentity>,
        challenged_response: &'a PageResponse,
        solver_audit: SolverMutatorAudit<'a>,
    ) -> RecheckContext<'a> {
        RecheckContext {
            ctx: self,
            identity,
            challenged_response,
            solver_audit,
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
    /// When `true`, discards any unjudged document committed during Step 4 and
    /// reloads the fixed pre-Step-4 URL directly from the origin after solver
    /// routes are revoked so a solver cannot spoof a `200 OK` unjudged commit.
    pub(super) force_origin_reload: bool,
}

/// Mutable current challenged document metadata updated when re-judgement sees
/// a new challenged document.
pub(super) struct ChallengedDocument<'a> {
    pub(super) response: &'a mut PageResponse,
    pub(super) rule: &'a mut &'static str,
}

/// Context needed to re-verify page identity, frame tree, mutator epochs,
/// pierced DOM, CSSOM, Web Animations, and visual integrity before opening
/// Step 6 (`HumanPaused`).
#[derive(Clone, Copy)]
struct RecheckContext<'a> {
    ctx: Step4Context<'a>,
    identity: Option<&'a ChallengedPageIdentity>,
    challenged_response: &'a PageResponse,
    solver_audit: SolverMutatorAudit<'a>,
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
                        ctx.recheck(
                            identity.as_ref(),
                            doc.response,
                            SolverMutatorAudit::default(),
                        ),
                        ladder,
                        ChallengeStepOutcome::ServiceFailed,
                        code,
                        RecheckMode::StrictSameDocument,
                    )
                    .await;
            }
            SolverStart::Outcome(outcome) => return Ok(outcome),
        };

        Box::pin(self.invoke_resolved_solver(ctx, &resolved, identity.as_ref(), &mut doc, ladder))
            .await
    }

    fn has_live_solver_mutator(&self, page: &OpenPage, audit: SolverMutatorAudit<'_>) -> bool {
        audit
            .client
            .is_some_and(|client| page.owner.has_routes_for_client(client))
            || self.has_active_external_drivers(&page.session)
    }

    async fn invoke_resolved_solver(
        &self,
        ctx: Step4Context<'_>,
        resolved: &RunChallengeSolver,
        identity: Option<&ChallengedPageIdentity>,
        doc: &mut ChallengedDocument<'_>,
        ladder: &mut ChallengeLadder,
    ) -> Result<SolverStepOutcome, CallError> {
        let solver_client = resolved.sdk_client().cloned();
        let pre_existing_solver_route = solver_client
            .as_ref()
            .is_some_and(|client| ctx.page.owner.has_routes_for_client(client));
        let pre_existing_external_driver = self.has_active_external_drivers(&ctx.page.session);
        let settings = ctx.page.run.identity.settings().map(RunSettings::resolved);
        let plugin_timeout = Deadline::of_resolved(settings, &TIMEOUT_PLUGIN).duration();
        let window = ladder.solver_window(plugin_timeout);
        if window.duration().is_zero() {
            let solver_audit = SolverMutatorAudit {
                client: solver_client.as_ref(),
                had_active_route: pre_existing_solver_route,
                had_active_external_driver: pre_existing_external_driver,
            };
            return self
                .finish_solver_timeout(
                    ctx.recheck(identity, doc.response, solver_audit),
                    ladder,
                    window,
                )
                .await;
        }
        let step_deadline = deadline_for_window(window);
        let accounts = RunAccounts {
            identity: &ctx.page.run.identity,
            charging: &ctx.page.run.charging,
            trace: &ctx.page.run.trace,
        };
        let params = build_solve_params(ctx, doc, ladder);
        let driver =
            ChallengeSolverDriver::new(resolved, &accounts, &ctx.page.clock, &step_deadline);
        let solver_scope = solver_client
            .as_ref()
            .map(|client| ctx.page.owner.authorize_challenge_solver(client.clone()));
        let mut external_driver_guard = solver_client.as_ref().map(|client| {
            self.guard_solver_external_drivers(ctx.page.session.clone(), client.clone())
        });
        let revoked_routes = solver_scope
            .as_ref()
            .map(crate::page_owner::ChallengeSolverGuard::revoked_routes_counter);
        let answer = tokio::select! {
            biased;
            ended = ctx.page.life.wait_ended() => {
                drop(solver_scope);
                return Ok(SolverStepOutcome::LifecycleEnded(ended));
            }
            answer = driver.solve(params) => answer,
        };
        drop(solver_scope);
        let revoked_external_drivers = self
            .revoke_solver_external_drivers(&ctx.page.session, solver_client.as_ref())
            .await;
        if let Some(guard) = &mut external_driver_guard {
            guard.disarm();
        }
        let solver_audit = SolverMutatorAudit {
            client: solver_client.as_ref(),
            had_active_route: pre_existing_solver_route
                || revoked_routes
                    .is_some_and(|count| count.load(std::sync::atomic::Ordering::Acquire) > 0),
            had_active_external_driver: pre_existing_external_driver
                || revoked_external_drivers > 0
                || self.has_active_external_drivers(&ctx.page.session),
        };
        match answer {
            Ok(result) => {
                self.handle_solver_result(ctx, identity, doc, ladder, solver_audit, result)
                    .await
            }
            Err(Failure::Refused(error)) => Ok(SolverStepOutcome::Fatal(error)),
            Err(Failure::DeadlineExceeded(_)) => {
                self.finish_solver_timeout(
                    ctx.recheck(identity, doc.response, solver_audit),
                    ladder,
                    window,
                )
                .await
            }
            Err(failure) => {
                self.finish_solver_not_passed(
                    ctx.recheck(identity, doc.response, solver_audit),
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
        solver_audit: SolverMutatorAudit<'_>,
        result: ChallengeSolveResult,
    ) -> Result<SolverStepOutcome, CallError> {
        if result.needs_human {
            return self
                .handle_solver_needs_human(
                    ctx.recheck(identity, doc.response, solver_audit),
                    ladder,
                )
                .await;
        }
        if result.solved {
            let pre_solver_response = doc.response.clone();
            let budget = Some(ladder.remaining_budget());
            let force_origin_reload = solver_audit.had_active_route
                || solver_audit.had_active_external_driver
                || self.has_live_solver_mutator(ctx.page, solver_audit)
                || identity.is_none_or(|id| {
                    let epochs = read_mutator_epochs(ctx.page);
                    epochs.routes != id.mutator_epochs.routes
                        || epochs.external_drivers != id.mutator_epochs.external_drivers
                });
            return match self
                .rejudge_step_document(
                    ctx,
                    RejudgeStep {
                        step: ChallengeStep::ChallengeSolver,
                        budget,
                        force_origin_reload,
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
                        ctx.recheck(identity, probe_response, solver_audit),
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
            ctx.recheck(identity, doc.response, solver_audit),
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
        if recheck.solver_audit.had_active_route
            || recheck.solver_audit.had_active_external_driver
            || self.has_live_solver_mutator(page, recheck.solver_audit)
        {
            return Ok(NeedsHumanCheck::Refused("page_dom_tampered"));
        }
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

        let (live_guard_dom, live_frame_guards) =
            match read_challenge_guards(page, &snap.guard_frames, "verify", expected.dom_token)
                .await
            {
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
        if epochs_after != expected.mutator_epochs
            || self.has_live_solver_mutator(page, recheck.solver_audit)
        {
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
            frame_guard_doms: live_frame_guards,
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
        let unjudged = if step.force_origin_reload {
            let _ = page.owner.take_unjudged_document();
            None
        } else {
            page.owner.take_unjudged_document()
        };
        let (mut response, loader, received, read_encoding, from_unjudged) =
            if let Some((response, received, _requested)) = unjudged {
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

fn build_solve_params(
    ctx: Step4Context<'_>,
    doc: &ChallengedDocument<'_>,
    ladder: &ChallengeLadder,
) -> ChallengeSolveParams {
    let kind = if doc.rule.is_empty() {
        ladder.block_cause().as_str().to_owned()
    } else {
        (*doc.rule).to_owned()
    };
    ChallengeSolveParams {
        url: ladder.url().to_owned(),
        kind,
        session_id: Some(ctx.page.session.0.clone()),
        page_id: Some(ctx.page_id.0.clone()),
        handler: None,
    }
}

fn bounded_reason(raw: Option<&str>, fallback: &str) -> String {
    match raw.map(str::trim).filter(|text| !text.is_empty()) {
        Some(text) => text.chars().take(MAX_SOLVER_REASON_CHARS).collect(),
        None => fallback.to_owned(),
    }
}
