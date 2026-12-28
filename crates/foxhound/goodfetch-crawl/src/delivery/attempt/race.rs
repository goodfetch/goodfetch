//! An attempt's tier race (`fetch.tier_race`; ADR 0040; the crate's
//! `tier_race` module): its first request on the document tier and a
//! navigation started its race's delay later, the first page that can win
//! handed to the handler, the other cancelled, both counted, the race
//! recorded. The first request leaves from where its Label learned to
//! leave from (#2421): from the own transport of a Session drawn for it
//! beside the attempt's when its Label learned to send its HTTP from
//! there, else through browser-fetch from the hop page of the attempt's
//! Session, which the navigation runs in either way. A request a hidden
//! link reached races with no navigation: a browser tier never follows
//! such a link (ADR 0035).

use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::CallContext;
use goodfetch_engine::CallError;
use goodfetch_engine::admission::SecondCopies;
use goodfetch_fetch_tier::{
    Chosen, FetchTiers, HandOver, HttpTier, Judged, PageFacts, PooledSession, Race, RaceEnd,
    TierChoice, record_race, room_taken, tier_provenance,
};
use goodfetch_protocol::foxhound::crawl::CrawlRequest;
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::hook::CrawlHookStage;
use goodfetch_protocol::page::{PageId, PageResponse};
use goodfetch_protocol::usage::REQUESTS;
use goodfetch_session_pool::SendsFrom;
use tokio::sync::oneshot;

use super::hook_call::{self, BeforeRequestChanges};
use super::tier_driver::{
    AttemptCtx, BROWSER, FETCHED, Found, RecordTierArgs, RunSession, Served, StickyFlags,
    TierOutcome, browser, document, escalated_call, found, judged, reached_through_trap,
    read_by_browser, record_tier, refused_type, sent_from,
};
use super::{Answer, AttemptFailure, BLOCKED, PAGE_CHECK_FAILED, Tiering, Unserved, failed};
use crate::crawl_run::CrawlRun;
use crate::lease::WorkItemLease;
use crate::run_state::Asking;
use crate::tier_race::Raced;

struct RaceAfter<'a> {
    ctx: &'a AttemptCtx<'a>,
    session: RunSession<'a>,
    first: RunSession<'a>,
    permit: &'a mut Option<Asking>,
    before_request: Option<&'a BeforeRequestChanges>,
}

/// A race of the attempt's tiers (`fetch.tier_race`, ADR 0040): its
/// first request at once and a navigation `raced`'s delay later, the
/// first page that can win handed to the handler, the other cancelled
/// (the module's doc). A handler that escalates the first request's
/// page runs again in the browser, in the attempt's Session, as on
/// `http`. Answers its [`TierOutcome`], `raced` with its first request's
/// latency once its document arrived, and whether the attempt's answer
/// is that of a first request sent from a Session's own transport.
pub(super) async fn race(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    tiering: &Tiering,
    http: &HttpTier,
    raced: &Raced,
    permit: &mut Option<Asking>,
) -> (TierOutcome, (Option<(Raced, Duration)>, bool)) {
    let (run, leased, lease) = (ctx.run, ctx.leased, ctx.lease);
    let outcome = |answer, url| {
        let mut out = TierOutcome::from_answer(answer);
        out.rewritten_url = url;
        (out, (None, false))
    };
    let before = hook_call::StageContext::before_tier(&FetchTier::Http);
    let before_request = match ctx
        .ended_in(&[CrawlHookStage::BeforeRequest], before, permit, None)
        .await
    {
        Ok(before) => before,
        Err((answer, rewritten_url)) => return outcome(answer, rewritten_url),
    };
    let rewritten_url = before_request.as_ref().and_then(|c| c.url.clone());
    let tiers = &tiering.tiers;
    let (first, http) = match sent_from(session, tiering, http) {
        Ok(sent_from) => sent_from,
        Err(answer) => return outcome(answer, rewritten_url),
    };
    let started = run.identity().clock().now();
    let (request, _, hand_over) = ctx.effective_request(ctx.hand_over, before_request.as_ref());
    let fetching = first.client(ctx, tiers, http);
    // Provenance names the tier that sent the first request (#2421).
    let sent_on = fetching.sent_on(FetchTier::Http);
    let (cancel, cancelled) = oneshot::channel::<()>();
    let (navigated, mut navigation) = oneshot::channel::<Navigated>();
    let (sending, mut sent) = oneshot::channel::<()>();
    let (nav_hand_over, nav_cancel) = hand_over.with_navigation_cancelled();
    let decoy = reached_through_trap(leased);
    if decoy.is_none() {
        spawn_raced_navigation(
            ctx,
            session,
            tiering,
            nav_hand_over,
            request.into_owned(),
            started + raced.delay,
            NavChannels {
                cancelled,
                sending,
                navigated,
            },
        );
    }
    let document_future = Box::pin(race_document_side(FirstSide {
        ctx,
        first,
        tiering,
        fetching: &fetching,
        hand_over: &hand_over,
        before_request: before_request.as_ref(),
        started,
        agrees: raced.agrees,
    }));
    let ended = first_to_win(
        document_future,
        (&mut navigation, decoy.map(Lost::Decoy)),
        lease,
    )
    .await;
    cancel_losing_navigation(tiers, &ended.won, nav_cancel, cancel, navigation).await;
    ctx.hand_over.attempt_bytes.release_unused_reservation();
    record_race(
        run.trace(),
        &Race {
            request_id: &leased.crawl_request.id,
            label: &leased.crawl_request.label,
            after: raced.delay,
            first_sent_on: sent_on.clone(),
            first: ended.first(),
            navigation: ended.navigation(sent.try_recv().is_ok()),
        },
    )
    .await;
    let latency = ended.latency;
    let first_sticky = ended.first_sticky;
    let mut race_after = RaceAfter {
        ctx,
        session,
        first,
        permit,
        before_request: before_request.as_ref(),
    };
    let (mut outcome, by_first) = Box::pin(after_race(
        &mut race_after,
        (tiers, sent_on, tiering.blocking_off),
        ended,
    ))
    .await;
    if outcome.rewritten_url.is_none() {
        outcome.rewritten_url = rewritten_url;
    }
    outcome = outcome.with_sticky(first_sticky);
    let from_transport = by_first && first.sends_from == SendsFrom::Transport;
    let latency = latency.map(|latency| (raced.clone(), latency));
    (outcome, (latency, from_transport))
}

async fn cancel_losing_navigation(
    tiers: &FetchTiers,
    won: &Won<'_>,
    nav_cancel: goodfetch_fetch_tier::NavigationCancel,
    cancel: oneshot::Sender<()>,
    mut navigation: oneshot::Receiver<Navigated>,
) {
    if !matches!(won, Won::Navigation(..)) {
        nav_cancel.cancel();
    }
    drop(cancel);
    if !matches!(won, Won::Navigation(..)) {
        navigation.close();
        if let Ok(Navigated::Opened(page_id, _)) = navigation.try_recv() {
            tiers.close_browser(&page_id).await;
        }
    }
}

struct FirstSide<'a> {
    ctx: &'a AttemptCtx<'a>,
    first: RunSession<'a>,
    tiering: &'a Tiering,
    fetching: &'a HttpTier,
    hand_over: &'a Arc<HandOver>,
    before_request: Option<&'a BeforeRequestChanges>,
    started: tokio::time::Instant,
    agrees: bool,
}

async fn race_document_side(
    side: FirstSide<'_>,
) -> Result<(Served<'_>, PageFacts, Duration, bool, StickyFlags), Unserved> {
    let (served, facts) = document(
        side.ctx,
        side.first,
        side.tiering,
        side.fetching,
        &FETCHED,
        side.hand_over,
        side.before_request,
    )
    .await?;
    let latency = side
        .ctx
        .run
        .identity()
        .clock()
        .now()
        .duration_since(side.started);
    let mut sticky = StickyFlags::default();
    let passed = match found(side.tiering, served.page_id(), &facts).await {
        Found::Unreadable(_) => false,
        Found::Blocked(cause, _) => {
            side.first
                .on_block(&mut sticky, &cause, &FETCHED, Chosen::Raced);
            false
        }
        Found::Readable => matches!(
            judged(side.ctx.run.identity(), side.tiering, served.page_id()).await,
            Some(Judged::Passed) | None
        ),
    };
    Ok((served, facts, latency, passed && side.agrees, sticky))
}

struct NavChannels {
    cancelled: oneshot::Receiver<()>,
    sending: oneshot::Sender<()>,
    navigated: oneshot::Sender<Navigated>,
}

fn spawn_raced_navigation(
    ctx: &AttemptCtx<'_>,
    session: RunSession<'_>,
    tiering: &Tiering,
    nav_hand_over: HandOver,
    crawl_request: CrawlRequest,
    at: tokio::time::Instant,
    channels: NavChannels,
) {
    ctx.run.identity().spawn(
        ctx.watch.over(
            Navigation {
                run: Arc::clone(ctx.run),
                tiers: tiering.tiers.clone(),
                hand_over: Arc::new(nav_hand_over),
                pooled: session.in_browser.clone(),
                crawl_request,
                context: ctx.context.clone(),
                second_copies: tiering.second_copies.clone(),
                domain_key: ctx.leased.waiting.key.clone(),
                at,
                blocking_off: tiering.blocking_off,
            }
            .run(channels.cancelled, channels.sending, channels.navigated),
        ),
    );
}

/// The attempt once its race ended as `ended` says: the winner's page
/// handed to the handler, recorded as the race's, its first request
/// as `race.first` sent it on `sent_on`, or how it ended. Answers its
/// [`TierOutcome`] and whether its answer is the first request's own,
/// neither the navigation's nor an escalation's.
async fn after_race(
    race: &mut RaceAfter<'_>,
    (tiers, sent_on, blocking_off): (&FetchTiers, FetchTier, bool),
    ended: RaceEnded<'_>,
) -> (TierOutcome, bool) {
    let (run, leased) = (race.ctx.run, race.ctx.leased);
    match ended.won {
        Won::Ended(unserved) => {
            let mut outcome = TierOutcome::from_answer(unserved.answer);
            outcome.sent_at = unserved.sent_at;
            outcome.revisit_meta = unserved.revisit_meta;
            (outcome, false)
        }
        Won::Neither => {
            let (outcome, by_first) = match ended.navigation_lost {
                Some(Lost::Failed(answer) | Lost::Decoy(answer)) => {
                    (Some(TierOutcome::from_answer(answer)), false)
                }
                _ => (
                    ended.fetch_lost.map(|unserved| {
                        let mut outcome = TierOutcome::from_answer(unserved.answer);
                        outcome.sent_at = unserved.sent_at;
                        outcome.revisit_meta = unserved.revisit_meta;
                        outcome
                    }),
                    true,
                ),
            };
            (
                outcome.expect("invariant: a race neither run won ended with a failure"),
                by_first,
            )
        }
        Won::First(served, facts) => {
            after_race_first(race, (tiers, sent_on, blocking_off), served, facts).await
        }
        Won::Navigation(page_id, response) => {
            let mut outcome = TierOutcome::empty();
            if let Some(refused) = refused_type(tiers, &page_id, run.identity(), leased).await {
                outcome.answer = refused;
                return (outcome, false);
            }
            let encoding = read_by_browser(tiers, &page_id, response.as_ref());
            let certificate_exception = match &response {
                Some(response) => tiers.browser_exception(&page_id, &response.url).await,
                None => None,
            };
            record_tier(RecordTierArgs {
                trace: run.trace(),
                leased,
                lease: race.ctx.lease,
                tier: tier_provenance(&BROWSER, Chosen::Raced),
                no_wall_test: false,
                encoding,
                certificate_exception,
                origin: None,
            })
            .await;
            if let Some(ref resp) = response {
                race.ctx.lease.set_final_url(&resp.url);
            }
            let forwarded = match &response {
                Some(response) => tiers.browser_forwarded(&page_id, response).await,
                None => false,
            };
            let answer = if let Some(ended) =
                race.ctx
                    .status_rejected(response.as_ref(), forwarded, &mut outcome)
            {
                ended
            } else {
                race.ctx
                    .handle(
                        race.session.session,
                        &page_id,
                        FetchTier::Browser,
                        response,
                        race.before_request,
                        &mut outcome,
                    )
                    .await
            };
            tiers
                .release_browser(
                    run.identity(),
                    &page_id,
                    matches!(answer, Answer::Handled(_)),
                )
                .await;
            outcome.answer = answer;
            (outcome, false)
        }
    }
}

/// Handles the `Won::First` outcome of [`after_race`], committing
/// cache/lesson state and escalating to the browser if the handler or
/// Block classification moved the attempt.
async fn after_race_first(
    race: &mut RaceAfter<'_>,
    (tiers, sent_on, blocking_off): (&FetchTiers, FetchTier, bool),
    served: Served<'_>,
    facts: Box<PageFacts>,
) -> (TierOutcome, bool) {
    let (run, leased) = (race.ctx.run, race.ctx.leased);
    let mut outcome = TierOutcome::empty();
    outcome.discovered_feeds = facts
        .discovered_feeds
        .iter()
        .map(ToString::to_string)
        .collect();
    let page_id = served.page_id();
    if let Some(ended) =
        race.ctx
            .status_rejected(facts.response.as_ref(), facts.forwarded, &mut outcome)
    {
        let _ = served.close();
        outcome.answer = ended;
        return (outcome, true);
    }
    tiers.commit_cached(page_id).await;
    if matches!(
        facts.origin,
        Some(goodfetch_protocol::foxhound::provenance::ResponseOrigin::ResponseCache { .. })
    ) {
        let _ = run.charging().reclassify_request_as_cache_hit().await;
    }
    let lesson = if leased.is_revisit {
        None
    } else {
        race.ctx
            .lessons
            .read(tiers, page_id, &leased.crawl_request)
            .await
    };
    record_tier(RecordTierArgs {
        trace: run.trace(),
        leased,
        lease: race.ctx.lease,
        tier: tier_provenance(
            &TierChoice {
                tier: sent_on,
                forced: None,
            },
            Chosen::Raced,
        ),
        no_wall_test: false,
        encoding: facts.encoding,
        certificate_exception: facts.certificate_exception,
        origin: facts.origin,
    })
    .await;
    if let Some(ref resp) = facts.response {
        race.ctx.lease.set_final_url(&resp.url);
    }
    let answer = race
        .ctx
        .handle(
            race.first.session,
            page_id,
            FetchTier::Http,
            facts.response,
            race.before_request,
            &mut outcome,
        )
        .await;
    outcome.answer = answer;
    let escalated = escalated_call(&mut outcome, served.close());
    match escalated {
        Some(call) if !outcome.answer.unanswered() => (
            escalate_race_first(race, tiers, call, blocking_off, outcome).await,
            false,
        ),
        None if race.session.moves(&mut outcome, &FETCHED, Chosen::Raced) => (
            escalate_race_first(race, tiers, BLOCKED, blocking_off, outcome).await,
            false,
        ),
        _ => {
            race.ctx
                .lessons
                .note_if(!outcome.answer.unanswered(), lesson);
            (outcome, true)
        }
    }
}

async fn escalate_race_first(
    race: &mut RaceAfter<'_>,
    tiers: &FetchTiers,
    call: &'static str,
    blocking_off: bool,
    prior: TierOutcome,
) -> TierOutcome {
    race.ctx.lease.renew(race.ctx.lease.length());
    race.ctx.lease.restage();
    if let Some(ended) = race.ctx.reserve_for_escalation().await {
        return TierOutcome::from_answer(ended).merge_prior(&prior);
    }
    let esc = browser(
        race.ctx,
        race.session,
        tiers,
        &BROWSER,
        Chosen::Escalated(call),
        blocking_off,
        race.permit,
    )
    .await;
    esc.merge_prior(&prior)
}

/// How a tier race ended: which run won, and how each that lost did.
struct RaceEnded<'t> {
    won: Won<'t>,
    latency: Option<Duration>,
    fetch_lost: Option<Unserved>,
    navigation_lost: Option<Lost>,
    first_sticky: StickyFlags,
}

enum Lost {
    Failed(Answer),
    NotSent,
    Decoy(Answer),
}

impl RaceEnded<'_> {
    fn first(&self) -> RaceEnd {
        match (&self.won, &self.fetch_lost) {
            (Won::First(..), _) => RaceEnd::Won,
            (_, Some(_)) => RaceEnd::Failed,
            _ => RaceEnd::Cancelled,
        }
    }

    fn navigation(&self, sent: bool) -> RaceEnd {
        match (&self.won, &self.navigation_lost) {
            (Won::Navigation(..), _) => RaceEnd::Won,
            (_, Some(Lost::Failed(_))) => RaceEnd::Failed,
            (_, Some(Lost::NotSent | Lost::Decoy(_))) => RaceEnd::NotSent,
            _ if sent => RaceEnd::Cancelled,
            _ => RaceEnd::NotSent,
        }
    }
}

async fn first_to_win<'t>(
    mut document: std::pin::Pin<
        Box<
            impl Future<Output = Result<(Served<'t>, PageFacts, Duration, bool, StickyFlags), Unserved>>,
        >,
    >,
    (navigation, lost): (&mut oneshot::Receiver<Navigated>, Option<Lost>),
    lease: &WorkItemLease,
) -> RaceEnded<'t> {
    let mut ended = RaceEnded {
        won: Won::Neither,
        latency: None,
        fetch_lost: None,
        navigation_lost: lost,
        first_sticky: StickyFlags::default(),
    };
    ended.won = loop {
        tokio::select! {
            biased;
            _ = lease.ended() => break Won::Ended(Answer::LeaseEnded.into()),
            fetched = &mut document, if ended.fetch_lost.is_none() => match fetched {
                Ok((served, facts, took, true, sticky)) => {
                    ended.latency = Some(took);
                    ended.first_sticky.absorb(sticky);
                    break Won::First(served, Box::new(facts));
                }
                Ok((served, _, took, false, sticky)) => {
                    ended.latency = Some(took);
                    ended.first_sticky.absorb(sticky);
                    drop(served);
                    ended.fetch_lost = Some(Answer::failed(AttemptFailure::named(
                        PAGE_CHECK_FAILED,
                        false,
                        "The page the race's first request served failed its expected page or its Label's comparison, and the race's navigation passed no page either.".to_owned(),
                    )).into());
                }
                Err(unserved) if matches!(unserved.answer, Answer::Failed(_)) => {
                    ended.fetch_lost = Some(unserved);
                }
                Err(unserved) => break Won::Ended(unserved),
            },
            answered = &mut *navigation, if ended.navigation_lost.is_none() => match answered {
                Ok(Navigated::Opened(page_id, response)) => break Won::Navigation(page_id, response),
                Ok(Navigated::Failed(error)) => ended.navigation_lost = Some(Lost::Failed(failed(&error))),
                Ok(Navigated::NotSent) | Err(_) => ended.navigation_lost = Some(Lost::NotSent),
            },
        }
        if ended.fetch_lost.is_some() && ended.navigation_lost.is_some() {
            break Won::Neither;
        }
    };
    ended
}

enum Won<'t> {
    First(Served<'t>, Box<PageFacts>),
    Navigation(PageId, Option<PageResponse>),
    Neither,
    Ended(Unserved),
}

enum Navigated {
    Opened(PageId, Option<PageResponse>),
    Failed(CallError),
    NotSent,
}

struct Navigation {
    run: Arc<CrawlRun>,
    tiers: FetchTiers,
    hand_over: Arc<HandOver>,
    pooled: PooledSession,
    crawl_request: CrawlRequest,
    context: CallContext,
    second_copies: SecondCopies,
    domain_key: String,
    at: tokio::time::Instant,
    blocking_off: bool,
}

impl Navigation {
    async fn run(
        self,
        mut cancelled: oneshot::Receiver<()>,
        sending: oneshot::Sender<()>,
        navigated: oneshot::Sender<Navigated>,
    ) {
        let clock = self.run.identity().clock();
        let mut until = self.at;
        let copy = loop {
            tokio::select! {
                biased;
                _ = &mut cancelled => return,
                () = clock.sleep_until(until) => {}
            }
            let room = self.second_copies.take(&self.domain_key, clock.now()).await;
            match room_taken(room, clock.now()) {
                Ok(copy) => break copy,
                Err(at) => until = at,
            }
        };
        if !matches!(
            cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ) {
            self.second_copies.give_back(copy).await;
            let _ = navigated.send(Navigated::NotSent);
            return;
        }
        let Ok(reservation) = self.run.charging().reserve(REQUESTS, None, 1).await else {
            self.second_copies.give_back(copy).await;
            let _ = navigated.send(Navigated::NotSent);
            return;
        };
        if !matches!(
            cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ) {
            let _ = self.run.charging().settle(reservation, 0).await;
            self.second_copies.give_back(copy).await;
            let _ = navigated.send(Navigated::NotSent);
            return;
        }
        let _ = sending.send(());
        let opened = tokio::select! {
            biased;
            opened = self.tiers.browser_raced(&self.hand_over, &self.pooled, &self.crawl_request, &self.context, self.blocking_off) => Some(opened),
            _ = &mut cancelled => None,
        };
        self.second_copies.give_back(copy).await;
        let Some(opened) = opened else {
            return;
        };
        match opened {
            Ok((page_id, answered)) => {
                if let Err(Navigated::Opened(page_id, _)) =
                    navigated.send(Navigated::Opened(page_id, answered.response))
                {
                    self.tiers.close_browser(&page_id).await;
                }
            }
            Err(error) => {
                let _ = navigated.send(Navigated::Failed(error));
            }
        }
    }
}
