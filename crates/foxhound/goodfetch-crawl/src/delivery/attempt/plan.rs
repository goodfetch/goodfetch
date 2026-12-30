//! Multi-run attempt orchestration: dispatches an attempt's [`AttemptPlan`]
//! across single-tier runs, escalations, forced-tier probes/samples, full
//! sample comparisons, tier races, and source fetches, merging explicit
//! [`TierOutcome`] values by committing-run-wins and sticky-OR rules.

mod sample;

use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::response_limits::Limits;
use goodfetch_fetch_tier::{
    Capture, Chosen, HeldPlace, HttpTier, SourceKind, TierChoice, infer_plan, light_browser_unsent,
};
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::session_pool::ServingSession;
use goodfetch_protocol::governor::WorkKind;
use goodfetch_protocol::page::NAVIGATION_FAILED;
use goodfetch_session_pool::SendsFrom;

use super::decoy;
use super::race;
use super::record_stage;
use super::source_fetch;
use super::tier_driver::{
    AttemptCtx, BROWSER, BrowserRunArgs, FETCHED, HttpFetch, REPLAYED, RunSession, TierOutcome,
    TierStep, browser, browser_run, check_browser_start, on_http, open_browser_page, record_block,
    sent_from,
};
use super::{Answer, AttemptFailure, BLOCKED, Tiering, Unserved, failed};
use crate::run_state::{Asking, Escalated, PoolStatus};
use crate::tier_choice::{AttemptPlan, ForcedOutcome, ForcedSample, Replay, Sampled, Weighed};
use crate::tier_race::Raced;

use sample::{browser_could_not_start, is_consent_wall, is_non_consent_block};

/// Complete result of executing an attempt's [`AttemptPlan`].
pub(super) struct PlanOutcome {
    pub(super) outcome: TierOutcome,
    pub(super) sampled: Option<(Sampled, Weighed, bool)>,
    pub(super) forced: Option<(ForcedSample, ForcedOutcome)>,
    pub(super) raced: Option<(Raced, Duration)>,
    pub(super) transport_answered: bool,
}

/// Runs `tiering.plan` for this attempt and passes any handled, unskipped
/// answer through the Record-stage Hooks.
pub(super) async fn run_plan(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    tiering: &Tiering,
    permit: &mut Option<Asking>,
) -> PlanOutcome {
    if tiering.session_flags.status == PoolStatus::Reserved {
        return PlanOutcome {
            outcome: TierOutcome::from_answer(reserved_session(session.session)),
            sampled: None,
            forced: None,
            raced: None,
            transport_answered: false,
        };
    }
    let mut result = dispatch_plan(ctx, session, tiering, permit).await;
    result.outcome.answer = record_stage_once(ctx, result.outcome.answer).await;
    result
}

async fn dispatch_plan(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    tiering: &Tiering,
    permit: &mut Option<Asking>,
) -> PlanOutcome {
    let mut sampled = None;
    let mut forced = None;
    let mut raced = None;
    let mut transport_answered = false;
    let outcome = match (&tiering.plan, &tiering.http) {
        (AttemptPlan::ForcedProbe(sample), Some(http)) => {
            let (outcome, forced_outcome, from_transport) =
                Box::pin(forced_probe(ctx, session, tiering, http, sample, permit)).await;
            forced = forced_outcome;
            transport_answered = from_transport;
            outcome
        }
        (AttemptPlan::ForcedSample(sample), Some(http)) => {
            let (outcome, forced_outcome) =
                Box::pin(forced_sample(ctx, session, tiering, http, sample, permit)).await;
            forced = forced_outcome;
            outcome
        }
        (AttemptPlan::Sample(sample), Some(http)) => {
            let (outcome, weighed) = Box::pin(sample::sample(
                ctx,
                session,
                tiering,
                http,
                sample.browser_fetch,
                permit,
            ))
            .await;
            sampled =
                weighed.map(|(weighed, blocking_off)| (sample.clone(), weighed, blocking_off));
            outcome
        }
        (AttemptPlan::Race(raced_plan), Some(http)) => {
            let (outcome, (race_latency, from_transport)) =
                Box::pin(race::race(ctx, session, tiering, http, raced_plan, permit)).await;
            raced = race_latency;
            transport_answered = from_transport;
            outcome
        }
        _ => dispatch_single_tier(ctx, session, tiering, permit).await,
    };
    PlanOutcome {
        outcome,
        sampled,
        forced,
        raced,
        transport_answered,
    }
}

async fn dispatch_single_tier(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    tiering: &Tiering,
    permit: &mut Option<Asking>,
) -> TierOutcome {
    match (&tiering.plan, &tiering.http) {
        (AttemptPlan::Source(kind), Some(http)) => {
            TierOutcome::from_answer(source_fetch::source(ctx, session, http, *kind, permit).await)
        }
        (AttemptPlan::Source(SourceKind::Sitemap), None) => {
            TierOutcome::from_answer(without_http_tier("sitemap"))
        }
        (AttemptPlan::Source(SourceKind::Syndication), None) => {
            TierOutcome::from_answer(without_http_tier("syndication"))
        }
        (AttemptPlan::On(choice), _) if choice.tier == FetchTier::Browser => {
            Box::pin(browser(
                ctx,
                session,
                &tiering.tiers,
                choice,
                Chosen::AsChosen,
                tiering.blocking_off,
                permit,
            ))
            .await
        }
        (AttemptPlan::On(choice), Some(http)) => {
            Box::pin(http_plan(
                ctx,
                session,
                tiering,
                http,
                HttpFetch::plain(served_as(choice)),
                permit,
            ))
            .await
        }
        (AttemptPlan::OnNoWallTest(choice), Some(http)) => {
            Box::pin(http_plan(
                ctx,
                session,
                tiering,
                http,
                HttpFetch::no_wall_test(served_as(choice)),
                permit,
            ))
            .await
        }
        (AttemptPlan::Replayed(replay), Some(http)) => {
            Box::pin(http_plan(
                ctx,
                session,
                tiering,
                http,
                HttpFetch::replayed(&REPLAYED, Some(&replay.plan)),
                permit,
            ))
            .await
        }
        (AttemptPlan::ForcedReplayed(choice, replay), Some(http)) => {
            Box::pin(http_plan(
                ctx,
                session,
                tiering,
                http,
                HttpFetch::replayed(choice, replay.as_ref().map(|replay| &replay.plan)),
                permit,
            ))
            .await
        }
        (AttemptPlan::ForcedWalled(_), _) => {
            record_block(
                ctx.run.trace(),
                ctx.leased,
                session.session,
                &BlockCause::ConsentRequired,
            )
            .await;
            TierOutcome::from_answer(decoy::consent_walled(&ctx.leased.crawl_request.url))
        }
        _ => TierOutcome::from_answer(without_http_tier("request")),
    }
}

/// The Record stage runs once, on the answer that counts: a handled,
/// unskipped one, when the Run has Record-stage Hooks.
async fn record_stage_once(ctx: &AttemptCtx<'_>, answer: Answer) -> Answer {
    match answer {
        Answer::Handled(handled) if handled.skipped.is_none() && ctx.hooks.at_record_stage() => {
            record_stage::passed(ctx.hook_target(), handled).await
        }
        answer => answer,
    }
}

/// The attempt on the `http` tier: its run there ([`on_http`]), escalated to
/// the browser at the first call the tier cannot serve under `auto`, in the
/// same attempt, the first answer discarded ([`escalate`]).
async fn http_plan(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    tiering: &Tiering,
    http: &HttpTier,
    fetch: HttpFetch<'_>,
    permit: &mut Option<Asking>,
) -> TierOutcome {
    let choice = fetch.choice;
    // Lightpanda sends a bodiless `GET` alone: under `auto` any other
    // request goes to the browser before it is sent (issue 2471).
    if choice.tier == FetchTier::LightBrowser
        && choice.forced.is_none()
        && let Some(call) = light_browser_unsent(&ctx.leased.crawl_request)
    {
        return Box::pin(escalate(ctx, session, tiering, choice, call, permit)).await;
    }
    let mut run = match Box::pin(on_http(
        ctx,
        session,
        tiering,
        http,
        fetch,
        Chosen::AsChosen,
        permit,
    ))
    .await
    {
        TierStep::Completed(ran) => ran,
        TierStep::Ended(ended) => return ended,
    };
    let escalated_call = run.escalated;
    match escalated_call {
        // The first answer, whatever it says, is discarded.
        Some(call) if !run.answer.unanswered() => {
            ctx.lease.renew(ctx.lease.length());
            drop(ctx.lease.restage());
            let escalated = Box::pin(escalate(ctx, session, tiering, choice, call, permit)).await;
            escalated.merge_prior(&run)
        }
        // A Challenge the program's code named moves as one the rules
        // found does; an IP block it named on the transport is decided
        // as one they found is, the answer standing.
        None if session.moves(&mut run, choice, Chosen::AsChosen) => {
            ctx.lease.renew(ctx.lease.length());
            drop(ctx.lease.restage());
            let escalated =
                Box::pin(escalate(ctx, session, tiering, choice, BLOCKED, permit)).await;
            escalated.merge_prior(&run)
        }
        _ => {
            ctx.lessons
                .note_if(!run.answer.unanswered(), run.lesson.take().map(|l| *l));
            run
        }
    }
}

/// The request run again on the browser, escalated at `call` from a run as
/// `choice` says: in the attempt's Session when it sends from its browser,
/// else in a Session whose client is its browser, drawn for it from its
/// Label's pool and stored in [`AttemptCtx::escalated_to`] (#2416).
async fn escalate(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    tiering: &Tiering,
    choice: &TierChoice,
    call: &'static str,
    permit: &mut Option<Asking>,
) -> TierOutcome {
    if let Some(ended) = ctx.reserve_for_escalation().await {
        return TierOutcome::from_answer(ended);
    }
    let how = Chosen::Escalated(call);
    let escalating = match &tiering.escalating {
        Some(escalating) if session.sends_from == SendsFrom::Transport => escalating,
        _ => {
            return browser(
                ctx,
                session,
                &tiering.tiers,
                choice,
                how,
                tiering.blocking_off,
                permit,
            )
            .await;
        }
    };
    ctx.in_flight.lock().await.session_open_began(
        ctx.run,
        &ctx.leased.crawl_request.id,
        &ctx.leased.waiting.key,
    );
    let place = ctx
        .run
        .governor()
        .share()
        .admit(WorkKind::BrowserPage)
        .await;
    let drawn = escalating
        .asking
        .escalated(Escalated {
            attempt: ctx.leased.attempt_key().owned(),
            labels: Arc::clone(&escalating.labels),
            pool: escalating.pool.clone(),
            domain_key: ctx.leased.waiting.key.clone(),
            host: goodfetch_frontier::host_of(&ctx.leased.crawl_request.url).to_owned(),
            settings: escalating.settings,
            now: ctx.run.identity().clock().wall(),
            place: HeldPlace::holding(place),
        })
        .await;
    ctx.in_flight
        .lock()
        .await
        .session_open_ended(ctx.run, &ctx.leased.crawl_request.id);
    let Ok(drawn) = drawn else {
        return TierOutcome::from_answer(Answer::failed(AttemptFailure::named(
            NAVIGATION_FAILED.name,
            true,
            "The crawl ended before a browser Session was drawn for the escalated request, so it was not fetched again."
                .to_owned(),
        )));
    };
    let exempt = drawn.status == PoolStatus::Exempt;
    let holds_login = drawn.holds_login;
    let (esc_session, esc_in_browser) = ctx.escalated_to.store(drawn.session, drawn.in_browser);
    if drawn.status == PoolStatus::Reserved {
        return TierOutcome::from_answer(reserved_session(esc_session));
    }
    let escalated_session = RunSession {
        session: esc_session,
        in_browser: esc_in_browser,
        http: ctx.http,
        sends_from: SendsFrom::Browser,
        exempt,
        holds_login,
    };
    browser(
        ctx,
        escalated_session,
        &tiering.tiers,
        choice,
        how,
        tiering.blocking_off,
        permit,
    )
    .await
}

/// One-shot blocking-off browser wall probe for a forced `http`,
/// `browser_fetch` or `light_browser` tier (ADR 0048; issue 1638).
async fn forced_probe(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    tiering: &Tiering,
    http: &HttpTier,
    sample: &ForcedSample,
    permit: &mut Option<Asking>,
) -> (TierOutcome, Option<(ForcedSample, ForcedOutcome)>, bool) {
    if sample.choice.tier == FetchTier::LightBrowser
        && light_browser_unsent(&ctx.leased.crawl_request).is_some()
    {
        let (sender, sent_on) = match sent_from(session, tiering, http) {
            Ok(sender) => sender,
            Err(answer) => return (TierOutcome::from_answer(answer), None, false),
        };
        let outcome = Box::pin(http_plan(
            ctx,
            sender,
            tiering,
            sent_on,
            HttpFetch {
                choice: served_as(&sample.choice),
                plan: None,
                no_wall_test: false,
            },
            permit,
        ))
        .await;
        return (outcome, None, tiering.transport.is_some());
    }
    if let Err(answer) = check_browser_start(ctx, session, None).await {
        return (TierOutcome::from_answer(answer), None, false);
    }
    let opened = open_browser_page(
        ctx,
        session,
        &tiering.tiers,
        ctx.hand_over,
        &ctx.leased.crawl_request,
        true,
        None,
    )
    .await;
    let (outcome, no_wall_test) = match opened {
        Ok((page_id, _)) => {
            tiering.tiers.close_browser(&page_id).await;
            (
                Some((sample.clone(), ForcedOutcome::Clear { replay: None })),
                false,
            )
        }
        Err(Unserved {
            answer,
            sent_at,
            revisit_meta,
            ..
        }) if is_consent_wall(&answer) => {
            if ctx.wall_allowed() {
                (
                    Some((sample.clone(), ForcedOutcome::Clear { replay: None })),
                    false,
                )
            } else {
                let mut ended = TierOutcome::from_answer(answer);
                ended.sent_at = sent_at;
                ended.revisit_meta = revisit_meta;
                return (ended, Some((sample.clone(), ForcedOutcome::Walled)), false);
            }
        }
        Err(Unserved { answer, .. })
            if browser_could_not_start(&answer) || is_non_consent_block(&answer) =>
        {
            (None, true)
        }
        Err(Unserved {
            answer,
            sent_at,
            revisit_meta,
            ..
        }) => {
            let mut ended = TierOutcome::from_answer(answer);
            ended.sent_at = sent_at;
            ended.revisit_meta = revisit_meta;
            return (ended, None, false);
        }
    };
    ctx.lease.renew(ctx.lease.length());
    let (sender, sent_on) = match sent_from(session, tiering, http) {
        Ok(sender) => sender,
        Err(answer) => return (TierOutcome::from_answer(answer), outcome, false),
    };
    let result = Box::pin(http_plan(
        ctx,
        sender,
        tiering,
        sent_on,
        HttpFetch {
            choice: served_as(&sample.choice),
            plan: None,
            no_wall_test,
        },
        permit,
    ))
    .await;
    (result, outcome, tiering.transport.is_some())
}

/// One-shot blocking-off browser sample for a forced `discovered_api`
/// tier (ADRs 0020 and 0048; issue 1638).
async fn forced_sample(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    tiering: &Tiering,
    http: &HttpTier,
    sample: &ForcedSample,
    permit: &mut Option<Asking>,
) -> (TierOutcome, Option<(ForcedSample, ForcedOutcome)>) {
    let limits = Limits::of_run(ctx.run.identity().settings());
    let capture = Capture::under(limits);
    let browser = browser_run(
        ctx,
        session,
        BrowserRunArgs {
            tiers: &tiering.tiers,
            choice: &BROWSER,
            how: Chosen::Sample(None),
            capture: Some(&capture),
            filter_lists_off: true,
        },
        permit,
    )
    .await;
    if is_consent_wall(&browser.answer) {
        if ctx.wall_allowed() {
            ctx.lease.renew(ctx.lease.length());
            drop(ctx.lease.restage());
            let result = Box::pin(http_plan(
                ctx,
                session,
                tiering,
                http,
                HttpFetch {
                    choice: &sample.choice,
                    plan: None,
                    no_wall_test: false,
                },
                permit,
            ))
            .await;
            return (
                result.merge_prior(&browser),
                Some((sample.clone(), ForcedOutcome::Clear { replay: None })),
            );
        }
        return (browser, Some((sample.clone(), ForcedOutcome::Walled)));
    }
    if browser.answer.unanswered() {
        return (browser, None);
    }
    let replay = ctx
        .leased
        .parsed_url(ctx.run.identity().metrics().counted_work())
        .and_then(|document| {
            let calls = capture.calls();
            let plan = infer_plan(document.as_url(), &calls);
            tracing::debug!(
                run_id = %ctx.run.identity().id(),
                work_item = %ctx.leased.crawl_request.id,
                calls = calls.len(),
                ?plan,
                "a forced discovered_api browser sample's calls were read as a plan"
            );
            plan
        })
        .map(|plan| Replay {
            plan,
            from: crate::tier_choice::sends_from(&sample.choice, session.holds_login),
        });
    (
        browser,
        Some((sample.clone(), ForcedOutcome::Clear { replay })),
    )
}

/// The answer of an attempt that needs the crawl's HTTP tier, which could
/// not be built: its `what` was not fetched, retried as a failed
/// navigation.
fn without_http_tier(what: &str) -> Answer {
    Answer::failed(AttemptFailure::named(
        NAVIGATION_FAILED.name,
        true,
        format!("The crawl's HTTP tier could not be built, so the {what} was not fetched."),
    ))
}

/// The choice a request on `choice` is served under: a Label learned onto
/// `browser_fetch` is served as `http` from its Session's browser (#2417).
fn served_as(choice: &TierChoice) -> &TierChoice {
    match choice {
        TierChoice {
            tier: FetchTier::BrowserFetch,
            forced: None,
        } => &FETCHED,
        choice => choice,
    }
}

/// A pinned browser cannot rotate after an attach. Refuse the new work
/// before sending a request or handing a page to the handler.
fn reserved_session(session: &ServingSession) -> Answer {
    failed(&CallError::new(
        &goodfetch_protocol::page::lend::SESSION_RESERVED,
        "A lent Session cannot serve another work item.",
        &goodfetch_protocol::page::lend::SessionReservedDetails {
            session_id: session.id.clone(),
        },
    ))
}
