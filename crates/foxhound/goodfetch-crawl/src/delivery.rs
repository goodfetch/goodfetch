//! A crawl's delivery (ADRs 0003, 0004, 0024 and 0093): the Run's driver,
//! which admits pending work items through the Run's admission, the
//! per-domain queues Foxhound's composition passes in as the gate in
//! admission under the Run's rate cap, and leases them to the handler of
//! each Connection serving the crawl (the one that started it, and each
//! `workers=N` handler process that joined it with `crawl.serve`), at most
//! `crawl.handler.concurrency` at once on each, each lease committed in run
//! state before its `crawl_request.handle` request is sent, served by a
//! Session the crawl's Session pool draws, which the attempt's ending then
//! scores (ADRs 0006 and 0021); commits an answered attempt's Records once,
//! through its lease, while the lease holds; and ends an attempt whose
//! handler failed, or that got no answer before its lease ended, with
//! nothing committed, its work item retried under the Run's policy, which
//! each admission point reads again from the Run's settings; a handler's
//! skip ends its work item `skipped`, and a failure with the Error code
//! `blocked` ends it `blocked`. Each ending's outcome is committed with it.
//! When a lease ends first, the attempt's request is cancelled with
//! `$/cancel`, and an answer that still comes is a late commit, refused
//! with `lease_lost`. An attempt whose Connection ended is `client_gone`,
//! never the handler's own `handler_failed`, and is retried on a Connection
//! still serving. A request the program gives back, answering
//! `call_cancelled` by the program with nothing closed under it, is its own
//! stop (ADR 0102): its work item returns to pending with no attempt
//! counted, no retry spent and no outcome, and is delivered again. Each
//! admission also takes a Permit of its domain key from
//! the Politeness the Run shares with the other runs of its user, given
//! back once its attempt ended, with what the attempt met: a site that did
//! not answer in time backs the domain off, and a handler failing with
//! `blocked` for a `rate_limit` (a 429) halves its concurrency, for every
//! sharing run (ADR 0053), as one failing with `response_unavailable` for a
//! 502, 503 or 504 backs it off; the time a failure's `retry_after` names
//! holds the domain until then (ADR 0118). The site's own answer to the
//! request's document, which the engine fetched on any tier, does the same
//! whatever the handler made of the page, as does a fetch the site refused,
//! timed out or reset with `ENHANCE_YOUR_CALM` (frontier's
//! `backoff_classes`); a proxy's own answer backs no domain off (ADR 0053).
//! A domain the Politeness holds for want of room waits for the wake of a
//! Permit given back. When that time is further away than the Run waits
//! (`politeness.retry_after.max`), the request whose response asked ends
//! `failed` with no retry spent, and each request of the domain admitted
//! meanwhile ends `failed` with `response_unavailable`, unsent: no handler
//! request goes for it. That time is measured from when the request's
//! handler request went out, and the Run refuses the domain until then, so
//! however late the failure arrives, nothing waits for it. Once every work
//! item is done, it finishes the Run; with `crawl.keep_alive` (RT-12) it
//! waits for new work instead until `run.finish` lets the Run finish, so
//! its idle time counts toward its `timeout.run`. A seed added to the
//! running crawl (`run.add_seed`, `run.add_seeds`) is admitted by it, idle
//! or not, as every other task's question of the crawl's Run state is
//! answered by it (ADR 0142; `run_state`), and queued under its domain as
//! it is written. When the Run is asked to stop at its next safe point,
//! such as once its `timeout.run` passed, it admits nothing new, lets each
//! attempt in flight commit or be abandoned under its lease, and then stops
//! the Run. When the Run stops at once, by an abort, the attempts in flight
//! are abandoned and their work items return to pending without counting;
//! when no Connection serves the crawl any more, the driver delivers
//! nothing more and waits for the Run to stop or a Connection to join. Each
//! attempt counts in `goodfetch.work_item.leased` until it ends, and each
//! retry in `goodfetch.work_item.retried`, on the meter the Run hands out
//! (ADR 0050). A pending work item a rule the Frontier learned later, at
//! the end of a batch the run state's writer commits (#2169), merged leaves
//! its domain's queue, and one the gate already took gives its turn back
//! unsent; one that rule's stop made pending again joins its domain's queue
//! as that queue is filled again. Each attempt runs on the tier the crawl's
//! tier choice plans for its Label on its domain (`tier_choice`); a
//! sample's outcome is classified, and the choice written in the run file,
//! as its attempt settles, before the next admission.
//!
//! Size: one delivery loop, the admission, leases, attempts and settling it
//! drives, kept whole so every work item's way from pending to its ending
//! passes through one loop.

use std::collections::{BTreeMap, BTreeSet};
use std::pin::Pin;
use std::time::{Duration, SystemTime};

use futures_util::StreamExt as _;
use futures_util::future::join_all;
use futures_util::stream::FuturesUnordered;
use goodfetch_dataset::Datasets;
use goodfetch_engine::CallContext;
use goodfetch_engine::admission::{Admission, Ended, SecondCopies, Waiting, Wakes};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::governor::Permit;
use goodfetch_engine::ledger::{ChargeError, Refusal, UnjournaledCharges};
use goodfetch_engine::local_addresses::{BlockSizes, LocalAddresses, Rotation, System};
use goodfetch_engine::metrics::Level;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::runs::Ending;
use goodfetch_engine::runs::outcome::record_outcome;
use goodfetch_engine::settings::{Resolved, RunSettings};
use goodfetch_fetch_tier::{
    ContentTypes, FetchAdmission, FetchTiers, HandOver, HopChecks, HttpFrom, HttpTier, LocalSource,
    ReservedSend, RunHandOver, SetTier, TierChoice, UntouchedDemand, UntouchedReaders,
};
use goodfetch_frontier::Bounds;
use goodfetch_protocol::catalog::Setting;
use goodfetch_protocol::egress::EGRESS_LOCAL_ADDRESSES;
use goodfetch_protocol::foxhound::crawl::{
    CLIENT_GONE, CRAWL_CONTENT_TYPES, CRAWL_KEEP_ALIVE, CrawlRequestHandled, HANDLER_LOST,
    LEASE_LOST, TIMEOUT_HANDLER, WORK_ITEM_QUEUED, WORK_ITEM_RETRIED,
};
use goodfetch_protocol::foxhound::fetch::{
    FETCH_ENCODING, FETCH_SAMPLE_COUNT, FETCH_SAMPLE_REFRESH_AFTER, FETCH_TIER_RACE, FetchTier,
    SampleRefresh,
};
use goodfetch_protocol::foxhound::frontier::FRONTIER_LEARNING;
use goodfetch_protocol::foxhound::hook::CrawlHookDeclaration;
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::foxhound::report::{
    BLOCK_CLASSIFICATION_OFF, LEARNING_OFF, LOCAL_ADDRESS_ROTATED_WITHIN_BLOCK, PROVENANCE_OFF,
    RECORDS_OFF, TRAP_LINKS_OFF,
};
use goodfetch_protocol::foxhound::session_pool::{ESCALATION_PROXY_KINDS, ServingSession};
use goodfetch_protocol::foxhound::settings::{
    DATASET_RECORDS, FETCH_BLOCK_CLASSIFICATION, PROVENANCE_LOG,
};
use goodfetch_protocol::governor::WorkKind;
use goodfetch_protocol::page::SITE_PREFERENCES_REFUSED;
use goodfetch_protocol::page::proxy::{PROXY_KIND, ProxyKind};
use goodfetch_protocol::run::{
    EndingError, NothingDone, RUN_STATE_UNAVAILABLE, RunDetails, RunWarning, StopReason,
};
use goodfetch_protocol::settings::page_check::PageCheck;
use goodfetch_protocol::usage::REQUESTS;
use goodfetch_session_pool::{
    Changes, Effect, Ladder, LadderRung, LocalAddressing, PoolSettings, Rotated, SendsFrom,
    SessionPool, SettleOutcome,
};
use serde_json::{Map, Value};
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::attempt_outcome::{self, Outcome, Refusing};
use crate::code_free::{self, CodeFree};
use crate::crawl_run::CrawlRun;
use crate::hooks::Hooks;
use crate::invariants::Invariants;
use crate::labels;
use crate::lease::{CommitError, Leases, WorkItemLease};
use crate::partition::DomainHandoffSnapshot;
use crate::policy::{CrawlPolicy, resumed_domain_policy};
use crate::progress::{self, InFlight, Room, SharedInFlight};
use crate::run_state::{
    Asking, Chosen, Drawing, Drawn, DrawnSession, Local, Message, Opening, PartitionCommand,
    PermitAsk, QueuedEnd, Ran, RunState, StateError, Stored, Unkeyed, Within,
};
use crate::serving::{Crawls, Opened, Server};
use crate::tier_choice::{self, AttemptPlan, Sampling, TierChoices, Unit};
use crate::tier_race::Raced;
use crate::work_items::{self, Again, AttemptKey, Changed, Failure, Leased, Unsuccessful};
use goodfetch_protocol::foxhound::progress::{HELD_DOMAINS, InFlightPhase, InFlightRequest};

mod attempt;
mod document_answer;
mod failure;
mod merged;

use failure::{AttemptFailure, RETRY_AFTER_FIX, Why, kept_failure, retried_or_failed};
mod pages;
mod politeness;
mod watch;

use attempt::{
    Answer, Attempt, Escalating, Handling, Lessons, Tiering, TransportSession, effect,
    handler_lease, leased_count, run_hand_over,
};
use merged::merged;
use pages::{Pages, Start};
use politeness::{domain_ending, end_unsent, held_past_bound};
use watch::Watch;

/// A Connection serving the crawl's handler requests, as the delivery
/// keeps it.
struct Serving {
    /// The context of the call that joined it, whose Connection's Client
    /// its handler requests go to.
    context: CallContext,
    /// Closed once it takes no new work item; `None` for the Connection
    /// that started the crawl, which serves until it ends.
    left: Option<oneshot::Receiver<()>>,
    /// Its attempts in flight.
    in_flight: usize,
    /// Whether its Connection ended.
    gone: bool,
}

impl Serving {
    /// A handler process that joined the crawl with `crawl.serve`.
    fn joined(server: Server) -> Self {
        Self {
            context: server.context,
            left: Some(server.left),
            in_flight: 0,
            gone: false,
        }
    }

    /// Whether it takes new work items.
    fn serves(&mut self) -> bool {
        !self.gone
            && self.left.as_mut().is_none_or(|left| {
                matches!(left.try_recv(), Err(oneshot::error::TryRecvError::Empty))
            })
    }
}

/// Drives `run`'s work items to the handler of `client`, and of each
/// Connection that `arrivals` brings, keying the seeds added since whenever
/// it says so, until each is done or the Run stops; then closes the crawl
/// in `crawls`.
///
/// # Cancel safety
///
/// Run it as one of the Run's tasks to its end: dropped, it leaves its
/// leases to the next writer, which counts them as lost.
pub(crate) async fn drive(
    run: std::sync::Arc<CrawlRun>,
    context: CallContext,
    mut arrivals: Opened,
    crawls: Crawls,
    settings: RunSettings,
    (tiers, labels, choices, (code_free, hooks)): (
        FetchTiers,
        labels::Declared,
        TierChoices,
        (Option<CodeFree>, Vec<CrawlHookDeclaration>),
    ),
) {
    // Each stage's chain is built once, as the Run opens (ADR 0104).
    let hooks = std::sync::Arc::new(Hooks::of(hooks, settings.resolved(), &labels.settings));
    let mut servers = vec![Serving {
        context,
        left: None,
        in_flight: 0,
        gone: false,
    }];
    // Its pages' formats find their Filter lists loaded, or loading, at
    // its first document (#2688); a code-free crawl that reads no format
    // never loads them for its pages (#2573). A program's handler may read
    // any format of any page.
    if code_free.as_ref().is_none_or(CodeFree::reads_formats) {
        tiers.prepare_served_formats(&run.browser);
    }
    let run_tier = FetchTiers::run_tier(settings.resolved());
    let races: bool = settings.resolved().get(&FETCH_TIER_RACE);
    // One HTTP tier for the Run, so its hops share connections (#763); the
    // navigation gate fetches robots.txt on it too, from the first
    // Session's local addresses under `egress.local_addresses` (ADR 0044).
    let interface = local_interface(settings.resolved());
    let built = match run_source(settings.resolved(), interface.as_ref()) {
        Ok(local) => {
            let engine = servers[0].context.engine();
            tiers
                .built(&run.browser, engine, settings.resolved(), local)
                .await
        }
        Err(error) => Err(error),
    };
    let http = match built {
        Ok(http) => Some(http),
        // Every request may take the `http` tier, forced or by the engine's
        // choice: the Run cannot go on.
        Err(error) => {
            tracing::error!(%error, run_id = %run.identity.id(), "the crawl's HTTP tier could not be built");
            run.end(failed(&run.identity, &error)).await;
            crawls.close(run.identity.id()).await;
            return;
        }
    };
    let untouched = Untouched::of(&run, &labels, code_free.as_ref());
    let fetching = Fetching {
        tiers: &tiers,
        http: http.as_ref(),
        interface,
        labels: std::sync::Arc::new(labels),
        run_tier,
        http_from: HttpFrom::of_run(settings.resolved()),
        run_encoding: settings
            .resolved()
            .get::<Option<&str>>(&FETCH_ENCODING)
            .map(str::to_owned),
        // Its shape was checked when the crawl started.
        run_content_types: ContentTypes::of(settings.resolved().value(&CRAWL_CONTENT_TYPES))
            .unwrap_or_default(),
        races,
        light: FetchTiers::light_allowed(settings.resolved()),
        in_flight: std::sync::Arc::new(tokio::sync::Mutex::new(InFlight::default())),
        untouched,
        code_free: code_free.map(std::sync::Arc::new),
        hooks,
        asking: arrivals.asking.clone(),
    };
    for (setting, code, message) in SWITCHED_OFF {
        if !settings.resolved().get::<bool>(setting) {
            warn_switched_off(&run, code, message).await;
        }
    }
    if labels::TrapLinksAvoidance::of(settings.resolved(), &fetching.labels.settings).any_off() {
        warn_switched_off(
            &run,
            TRAP_LINKS_OFF,
            "`crawl.trap_links.avoid` is off: the Frontier did not judge or filter trap links, so hidden links may have been fetched.",
        )
        .await;
    }
    arrivals
        .invariants
        .prepare((&run.identity, &run.state), &work_items::SITEMAP_READ)
        .await;
    // What every attempt hands over alike, built once (ADR 0138), with
    // how its redirect hops ask the loop (ADR 0142).
    let hops: std::sync::Arc<dyn HopChecks> = std::sync::Arc::new(arrivals.asking.clone());
    let handing = run_hand_over(
        &run,
        settings.resolved(),
        fetching.http,
        (&arrivals.egress, hops),
    )
    .await;
    let fetching = (&fetching, &handing);
    let choices = choices.sampled_as(sampling(settings.resolved()));
    deliver(
        &run,
        &mut servers,
        &mut arrivals,
        (&settings, choices),
        fetching,
    )
    .await;
    crawls.close(run.identity.id()).await;
}

/// Each per-page feature a crawl switches off with its warning (ADR 0138):
/// its key, the warning's code and its message, so an empty result is not
/// misread.
const SWITCHED_OFF: [(&Setting, &str, &str); 4] = [
    (
        &FRONTIER_LEARNING,
        LEARNING_OFF,
        "`frontier.learning` is off: the Frontier signed no page and learned no URL rule, so `learned_rules` lists none.",
    ),
    (
        &PROVENANCE_LOG,
        PROVENANCE_OFF,
        "`provenance.log` is off: the Run trace holds no Provenance log; each Record still carries its own Provenance.",
    ),
    (
        &DATASET_RECORDS,
        RECORDS_OFF,
        "`dataset.records` is off: the crawl kept no Record, so its Datasets hold none.",
    ),
    (
        &FETCH_BLOCK_CLASSIFICATION,
        BLOCK_CLASSIFICATION_OFF,
        "`fetch.block_classification` is off: no document was read for a Challenge or a captcha, so a page a site blocked may be among the successes.",
    ),
];

/// Hands the Run's report, once, the warning `code` with `message`, of a
/// per-page feature its settings switch off (ADR 0138), in the open batch:
/// the crawl hands it over again each time it opens (ADR 0142).
async fn warn_switched_off(run: &CrawlRun, code: &str, message: &str) {
    let warning = RunWarning {
        code: code.to_owned(),
        message: message.to_owned(),
        sessions: Vec::new(),
        folder: None,
    };
    if let Err(error) = run.warnings.warn_once_deferred(warning).await {
        tracing::warn!(%error, run_id = %run.identity.id(), code, "the warning of a feature switched off was not kept");
    }
}

/// How the Run samples its tier choices: `fetch.sample.count` and
/// `fetch.sample.refresh_after`, the built-in where a value no longer
/// reads (the settings checked both at the start).
fn sampling(resolved: &Resolved) -> Sampling {
    let built_in = Sampling::default();
    let refresh = SampleRefresh::read(resolved.value(&FETCH_SAMPLE_REFRESH_AFTER)).ok();
    Sampling {
        count: usize::try_from(resolved.get::<u64>(&FETCH_SAMPLE_COUNT)).unwrap_or(built_in.count),
        requests: refresh.map_or(built_in.requests, |refresh| refresh.requests),
        after_ms: refresh.map_or(built_in.after_ms, |refresh| refresh.after),
    }
}

/// Milliseconds since the Unix epoch at `run`'s wall clock.
fn wall_ms(run: &RunIdentity) -> u64 {
    run.clock()
        .wall()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Where `run`'s leases are granted, each attempt staging in the crawl's
/// staging, and its commit keying the work items it adds as `admission`'s
/// gate keys them; each handler call sent under a lease waits under the
/// Run's `timeout.handler`, resolved once here.
fn leases_of(run: &CrawlRun, arrivals: &Opened, admission: &Admission) -> Leases {
    let handler_timeout = Deadline::of_resolved(
        run.identity.settings().map(RunSettings::resolved),
        &TIMEOUT_HANDLER,
    );
    Leases::new(
        run.identity.clock(),
        run.identity.id().as_str(),
        run.state.epoch(),
    )
    .handled_under(handler_timeout)
    .staging_in(arrivals.staging.clone())
    .checking_against(arrivals.datasets.clone())
    .counting_on(run.identity.metrics().counted_work().clone())
    .keyed_by(admission.keys())
}

/// What the delivery's loop reads of the Run's settings, resolved once as
/// the Run opened: no admission, lease or settlement reads them again (ADR
/// 0138).
#[derive(Clone, Copy)]
struct Read {
    /// How its attempts are bounded and retried.
    policy: CrawlPolicy,
    /// The bounds its Session pool draws and scores under.
    pool: PoolSettings,
    /// The longest wait a response may ask of its domain.
    longest_wait: Option<Duration>,
}

impl Read {
    /// What `resolved` gives the loop.
    fn of(resolved: &Resolved) -> Self {
        Self {
            policy: CrawlPolicy::of(resolved),
            pool: PoolSettings::of(resolved),
            longest_wait: goodfetch_frontier::longest_wait(resolved),
        }
    }
}

/// Why the delivery loop stops admitting work and ends once nothing is in
/// flight.
enum Halt {
    /// A stop requested of the Run (pause, abort, limit, timeout, drain).
    Stop(StopReason),
    /// A Sink failed under `crawl.on_sink_failure: stop` (ADR 0026).
    SinkFailed(String),
}

/// What the delivery's loop does once no page is open and no settlement
/// is being written.
enum Idled {
    /// The Run ended: the loop returns.
    Ended,
    /// The loop looks for work again, stopping for the reason it holds.
    Again(Option<Halt>),
    /// The loop waits for its next event.
    Waits,
}

/// Pending fenced domain drain waiting until in-flight requests for every
/// moving domain have ended and settled (ADR 0054).
struct PendingDomainDrain {
    domains: Vec<String>,
    answer: oneshot::Sender<Result<Vec<DomainHandoffSnapshot>, StateError>>,
}

/// Partition handoff state owned by the delivery loop: domains held fenced
/// while waiting for incoming handoffs, and pending outbound domain drains.
#[derive(Default)]
struct PartitionHandoffs {
    held_incoming: BTreeSet<String>,
    pending_drains: Vec<PendingDomainDrain>,
}

impl PartitionHandoffs {
    fn open(admission: &mut Admission, initial_held: Vec<String>) -> Self {
        let mut handoffs = Self::default();
        for domain in initial_held {
            admission.fence_key(&domain);
            handoffs.held_incoming.insert(domain);
        }
        handoffs
    }

    fn is_busy(&self) -> bool {
        !self.held_incoming.is_empty() || !self.pending_drains.is_empty()
    }

    async fn resolve_ready_drains(
        &mut self,
        run: &CrawlRun,
        admission: &mut Admission,
        state: &mut RunState,
        in_flight: &SharedInFlight,
    ) {
        let mut remaining = Vec::new();
        for drain in std::mem::take(&mut self.pending_drains) {
            let ready = drain
                .domains
                .iter()
                .all(|d| admission.in_flight(d) == 0 && !state.has_undrawn_for(d));
            if !ready {
                remaining.push(drain);
                continue;
            }
            // Write the current Run-state batch first before reading/removing
            // moving domain state (2026-11-07 Foxhound refactor amendment,
            // story 45, ADR 0142).
            let result = match state.seal().await {
                Ok(()) => match state
                    .stored()
                    .export_and_remove_domains(drain.domains.clone())
                    .await
                {
                    Ok((snapshots, tally)) => {
                        for d in &drain.domains {
                            admission.remove_key(d);
                            state.remove_domain_pending(d);
                            self.held_incoming.remove(d);
                        }
                        state.replace_tally(tally);
                        show_counted(run, state, in_flight, []).await;
                        Ok(snapshots)
                    }
                    Err(error) => {
                        tracing::error!(
                            %error,
                            run_id = %run.identity.id(),
                            domains = ?drain.domains,
                            "exporting moving domains during Partition handoff failed"
                        );
                        for d in &drain.domains {
                            admission.unfence_key(d);
                        }
                        Err(error)
                    }
                },
                Err(error) => {
                    tracing::error!(
                        %error,
                        run_id = %run.identity.id(),
                        domains = ?drain.domains,
                        "sealing Run state before Partition handoff failed"
                    );
                    for d in &drain.domains {
                        admission.unfence_key(d);
                    }
                    Err(error)
                }
            };
            let _ = drain.answer.send(result);
        }
        self.pending_drains = remaining;
    }
}

/// The delivery loop's turn once nothing is in flight: it ends a stopped
/// Run, waits for a Connection while none serves, and otherwise asks the
/// work items whether to admit more, wait, or drain the Run.
async fn idled(
    (run, resolved): (&CrawlRun, &Resolved),
    (admission, state, handoffs): (&mut Admission, &mut RunState, &mut PartitionHandoffs),
    (servers, arrivals, in_flight): (&mut Vec<Serving>, &mut Opened, &SharedInFlight),
    (halt, starved): (Option<Halt>, bool),
) -> Idled {
    handoffs
        .resolve_ready_drains(run, admission, state, in_flight)
        .await;
    match halt {
        Some(Halt::Stop(reason)) => {
            end(run, admission, Ending::Stopped(reason)).await;
            return Idled::Ended;
        }
        Some(Halt::SinkFailed(reason)) => {
            end(run, admission, failed(&run.identity, &reason)).await;
            return Idled::Ended;
        }
        None => {}
    }
    let again = |waited| match waited {
        Waited::Ended => Idled::Ended,
        Waited::Stop(reason) => Idled::Again(Some(Halt::Stop(reason))),
        Waited::Again => Idled::Again(None),
    };
    if !servers.iter_mut().any(Serving::serves) {
        let state = (admission, state, handoffs);
        return again(waited(run, state, servers, arrivals, in_flight, false).await);
    }
    if handoffs.is_busy() {
        return Idled::Waits;
    }
    match when_idle(run, admission, state).await {
        Ok(Idle::Admit) if !starved => Idled::Again(None),
        Ok(Idle::Admit | Idle::Wait) => Idled::Waits,
        Ok(Idle::Done) => {
            let state = (admission, state, handoffs);
            again(drained(run, resolved, state, servers, arrivals, in_flight).await)
        }
        Err(error) => {
            tracing::error!(%error, run_id = %run.identity.id(), "the crawl's work items could not be read");
            end(run, admission, failed(&run.identity, &error)).await;
            Idled::Ended
        }
    }
}

/// The delivery's loop, which returns once the Run ended or stopped, each
/// attempt it starts handing over `handing` with its own part. It owns the
/// crawl's Run state, which starts from the Session pool the run file
/// holds and from `choices`, and answers what every other task asks of it
/// (ADR 0142).
async fn deliver(
    run: &std::sync::Arc<CrawlRun>,
    servers: &mut Vec<Serving>,
    arrivals: &mut Opened,
    (settings, choices): (&RunSettings, TierChoices),
    (fetching, handing): (&Fetching<'_>, &std::sync::Arc<RunHandOver>),
) {
    let Some((mut admission, mut state)) = opened(run, settings, choices, arrivals).await else {
        return;
    };
    let mut handoffs = PartitionHandoffs::open(
        &mut admission,
        std::mem::take(&mut arrivals.initial_held_domains),
    );
    // Its before-request Hooks run before each request's Permit is taken
    // (#2905, the owner's decision of 2026-11-07 on #1546).
    if fetching.hooks.before_request() {
        admission.permit_after_hooks();
    }
    let (in_flight, mut halt) = (
        &fetching.in_flight,
        run.sink_failure_reason().map(Halt::SinkFailed),
    );
    show_counted(run, &state, in_flight, []).await;
    let run_leases = leases_of(run, arrivals, &admission);
    let mut wakes = admission.wakes();
    let mut queued = run.identity.metrics().level(&WORK_ITEM_QUEUED);
    let lessons = Lessons::of(&run.identity, state.stored().frontier());
    let mut pages = Pages::new(run, in_flight, lessons);
    let (taught, mut settling) = (state.stored().taught(), Settlements::new());
    // Resolved once, as the Run opened: no turn reads the settings again
    // (ADR 0138).
    let (resolved, read) = (settings.resolved(), Read::of(settings.resolved()));
    loop {
        if halt.is_none()
            && let Err(error) = lease_to_servers(
                run,
                &run_leases,
                read.policy,
                Pooled::of(&mut state, read.pool, (fetching, handing)),
                &mut admission,
                servers,
                &mut pages,
            )
            .await
        {
            tracing::error!(%error, run_id = %run.identity.id(), "the crawl's work items could not be leased");
            end(run, &mut admission, failed(&run.identity, &error)).await;
            return;
        }
        let starved = run.governor.share().waits(WorkKind::Http);
        pages.dismiss();
        count_queued(&state, servers, &mut queued);
        // A work item leased whose Session waits to be drawn keeps the
        // crawl from idling, unless it stops: then it goes back to pending
        // uncounted, as the program's own stop counts nothing (#2178).
        let undrawn = state.undrawn() > 0;
        if pages.idle() && settling.is_empty() && (halt.is_some() || !undrawn) {
            if undrawn {
                release(run, state.stored()).await;
            }
            let state = (&mut admission, &mut state, &mut handoffs);
            let serving = (&mut *servers, &mut *arrivals, in_flight);
            match idled((run, resolved), state, serving, (halt.take(), starved)).await {
                Idled::Ended => return,
                Idled::Again(reason) => {
                    halt = reason;
                    continue;
                }
                Idled::Waits => {}
            }
        }
        let free = halt.is_none() && has_room(servers, read.policy);
        let wake = (free && !starved)
            .then(|| admission.ready_at(run.identity.clock().now()))
            .flatten();
        let shown = (resolved, read.policy);
        let room = [halt.is_some(), free, starved];
        show(run, &mut admission, shown, servers, room, &state, in_flight).await;
        let settles = !settling.is_empty();
        tokio::select! {
            biased;
            () = run.identity.owner().cancelled() => {
                pages.shutdown().await;
                abandoned(&mut settling).await;
                admission.close().await;
                release(run, state.stored()).await;
                return;
            }
            reason = run.identity.stopping(), if halt.is_none() => halt = Some(Halt::Stop(reason)),
            reason = run.sink_failed(), if halt.is_none() => halt = Some(Halt::SinkFailed(reason)),
            Some(server) = arrivals.joined.recv() => servers.push(Serving::joined(server)),
            Some(ask) = arrivals.asked.next() => {
                answered(run, (&mut admission, &mut state, &mut handoffs), in_flight, ask).await;
            }
            () = admission.serve_politeness() => {}
            Some(written) = settling.next(), if settles => {
                completed(run, (&mut admission, servers.as_mut_slice()), (&mut state, fetching), written).await;
                handoffs.resolve_ready_drains(run, &mut admission, &mut state, in_flight).await;
            }
            moved = taught.taken() => merged(run, (&mut admission, &mut state), in_flight, moved).await,
            ended = pages.ended() => {
                let settlement = settled(run, read, (&mut state, fetching), servers, ended).await;
                settling.push(settlement);
            }
            () = sleep_until(run.identity.clock(), wake), if wake.is_some() => {}
            () = run.governor.share().turn(WorkKind::Http), if free && starved => {}
            // With no attempt running, nothing else settles a Session of
            // the browser client: a browser-page place given to the Run is
            // what draws the work items that wait. While one runs, a page's
            // own admission may wait for that turn, so the loop leaves it
            // to the page and draws again as an attempt ends (#2178).
            () = run.governor.share().turn(WorkKind::BrowserPage), if undrawn && pages.idle() => {}
            key = next_wake(wakes.as_mut()) => admission.wake(key.as_deref()),
        }
    }
}

/// Whether one of `servers` serves with fewer attempts in flight than
/// `policy`'s handler concurrency.
fn has_room(servers: &mut [Serving], policy: CrawlPolicy) -> bool {
    servers
        .iter_mut()
        .any(|server| server.serves() && server.in_flight < policy.handler_concurrency)
}

/// Sets the crawl's live parts of its Run's progress (ADR 0102) as its
/// `servers` stand, given whether it stops, whether a serving Connection
/// has room and whether the governor starves it, with its admission's rate
/// cap.
async fn show(
    run: &CrawlRun,
    admission: &mut Admission,
    (resolved, policy): (&Resolved, CrawlPolicy),
    servers: &mut [Serving],
    [stopping, free, starved]: [bool; 3],
    state: &RunState,
    in_flight: &SharedInFlight,
) {
    let serving = servers.iter_mut().any(Serving::serves);
    let handlers = servers.iter().map(|server| server.in_flight).sum();
    let now = run.identity.clock().now();
    let rate = admission.rate_held(now);
    let room = progress::room(stopping || !serving, free, starved, rate);
    let concurrency = policy.handler_concurrency;
    let queued = admission.queued(now, HELD_DOMAINS);
    let waiting_for_session = state.undrawn_domains();
    progress::show(
        run,
        (&queued, now),
        resolved,
        room,
        (handlers, concurrency),
        &waiting_for_session,
        in_flight,
    )
    .await;
}

/// Sets `count`, the crawl's `goodfetch.work_item.queued`, to the
/// Frontier's whole depth (ADR 0050's note of 2026-11-23): the work items
/// its Run state `state` has pending, as its progress counts them, those
/// leased to the attempts its `servers` hold left out.
fn count_queued(state: &RunState, servers: &[Serving], count: &mut Level) {
    let leased = servers.iter().map(|server| server.in_flight).sum();
    count.set(usize::try_from(state.tally().pending(leased)).unwrap_or(usize::MAX));
}

/// Shows the crawl's requests by state as its Run state `state` counts
/// them now and, in the same change of the Run's progress, that the
/// attempts of the work items `ended` left the requests `in_flight`, their
/// outcomes written (ADR 0102; #2167).
async fn show_counted<'a>(
    run: &CrawlRun,
    state: &RunState,
    in_flight: &SharedInFlight,
    ended: impl IntoIterator<Item = &'a str>,
) {
    in_flight.lock().await.settled(run, ended, state.tally());
}

/// Answers `ask`, what another task asks of the crawl's Run state. When
/// the loop waited for its write itself, a seed, a batch of seeds or a
/// re-admission, it offers their domains' queues the work items the write
/// added, shows what it changed of the crawl's requests by state, with
/// the requests `in_flight`, and answers that the crawl may have new work.
/// A request's Permit, its admission answers (#2905).
async fn answered(
    run: &CrawlRun,
    (admission, state, handoffs): (&mut Admission, &mut RunState, &mut PartitionHandoffs),
    in_flight: &SharedInFlight,
    ask: Message,
) -> bool {
    let question = match ask {
        Message::Question(question) => question,
        Message::Permit(PermitAsk { id, key, answer }) => {
            let permit = admission
                .permit(&id, &key, run.identity.clock().now())
                .await;
            // The attempt no longer waits for it: its end gives back what
            // was taken.
            let _ = answer.send(permit);
            return false;
        }
        Message::Partition(command) => {
            return handle_partition_command(run, (admission, state, handoffs), in_flight, command)
                .await;
        }
    };
    let Some(added) = state.answer(question).await else {
        return false;
    };
    for waiting in added {
        admission.enqueue(waiting);
    }
    show_counted(run, state, in_flight, []).await;
    true
}

async fn handle_partition_command(
    run: &CrawlRun,
    (admission, state, handoffs): (&mut Admission, &mut RunState, &mut PartitionHandoffs),
    in_flight: &SharedInFlight,
    command: PartitionCommand,
) -> bool {
    match command {
        PartitionCommand::FenceDomains { domains, answer } => {
            for d in &domains {
                admission.fence_key(d);
            }
            let _ = answer.send(Ok(()));
            false
        }
        PartitionCommand::FenceAndDrain { domains, answer } => {
            for d in &domains {
                admission.fence_key(d);
            }
            handoffs
                .pending_drains
                .push(PendingDomainDrain { domains, answer });
            handoffs
                .resolve_ready_drains(run, admission, state, in_flight)
                .await;
            true
        }
        PartitionCommand::HoldIncoming { domains, answer } => {
            for d in domains {
                admission.fence_key(&d);
                handoffs.held_incoming.insert(d);
            }
            let _ = answer.send(Ok(()));
            false
        }
        PartitionCommand::InstallHandoff { snapshot, answer } => {
            admission.fence_key(&snapshot.domain_key);
            handoffs.held_incoming.insert(snapshot.domain_key.clone());
            match state.stored().install_domain_handoff(*snapshot).await {
                Ok((added, changed)) => {
                    let count = added.len();
                    state.changed(changed);
                    let committed = state.stored().commits();
                    for waiting in state.added(added, committed) {
                        admission.enqueue(waiting);
                    }
                    show_counted(run, state, in_flight, []).await;
                    let _ = answer.send(Ok(count));
                    false
                }
                Err(error) => {
                    let _ = answer.send(Err(error));
                    false
                }
            }
        }
        PartitionCommand::Unfence { domains, answer } => {
            for d in &domains {
                handoffs.held_incoming.remove(d);
                admission.unfence_key(d);
            }
            let _ = answer.send(Ok(()));
            true
        }
        PartitionCommand::SealAndListDomains { answer } => {
            let result = match state.seal().await {
                Ok(()) => state.stored().distinct_domains().await.map(|persisted| {
                    let mut all: BTreeSet<String> = persisted.into_iter().collect();
                    all.extend(admission.known_keys());
                    all.extend(state.undrawn_domains());
                    all.into_iter().collect()
                }),
                Err(error) => Err(error),
            };
            let _ = answer.send(result);
            false
        }
    }
}

/// The ending of a crawl whose state or admission failed with `error`, or
/// whose start could not give it its Limits: `failed`, its ending calls
/// raising `run_state_unavailable` (ADR 0102).
pub(crate) fn failed(run: &RunIdentity, error: &dyn std::fmt::Display) -> Ending {
    let details = RunDetails {
        run_id: run.id().clone(),
        path: Some(run.folder().display().to_string()),
    };
    Ending::Failed(EndingError {
        code: RUN_STATE_UNAVAILABLE.name.to_owned(),
        message: format!("The crawl `{}` failed: {error}", run.id()),
        details: match serde_json::to_value(details) {
            Ok(Value::Object(details)) => details,
            _ => Map::new(),
        },
    })
}

/// Ends the Run as `ending` says, once its admission gave back what it held.
async fn end(run: &CrawlRun, admission: &mut Admission, ending: Ending) {
    admission.close().await;
    run.end(ending).await;
}

/// The next key of the Run that a Permit given back woke, `None` for every
/// held key; never, when the Run shares no Politeness.
async fn next_wake(wakes: Option<&mut Wakes>) -> Option<String> {
    match wakes {
        Some(wakes) => wakes.next().await,
        None => std::future::pending().await,
    }
}

/// Drives a resumed crawl (ADRs 0002 and 0102), its bounds recorded again
/// from its settings (an unreadable path budget fails it) and its Labels'
/// tier choices read again from its run file: each attempt its
/// committed state shows in flight, whose engine stopped without settling
/// it, counts as `handler_lost` against `crawl.retry.max` and is retried or
/// failed, then delivery goes on from the committed state, so the work
/// since that state is redone. Its domain policy is read again from its
/// settings; one that cannot be read admits no seed or enqueue. Its Hooks
/// in code are `hooks`, those the start that resumed it declared, never
/// kept in its run file (ADR 0104).
///
/// # Cancel safety
///
/// As [`drive`]'s.
pub(crate) async fn resume(
    run: std::sync::Arc<CrawlRun>,
    context: CallContext,
    settings: RunSettings,
    (crawls, tiers): (Crawls, FetchTiers),
    hooks: Vec<CrawlHookDeclaration>,
) {
    let policy = CrawlPolicy::of(settings.resolved());
    let retry_max = policy.retry_max;
    let bounds = Bounds::of_settings(settings.resolved());
    let resolved = settings.resolved().clone();
    let lost = Failure::new(HANDLER_LOST.name, HANDLER_LOST.description);
    let resumed_at = run.identity.point_in_time();
    let left = run
        .state
        .write(move |connection| {
            bounds.record(connection)?;
            goodfetch_frontier::payload::record_max_size(connection, &resolved)?;
            // The crawl's Run state opens after this job, and counts its
            // requests on from what the run file then holds.
            let recovered = &mut Changed::default();
            let recovered_leases =
                work_items::recover_leases(connection, &lost, retry_max, resumed_at, recovered)?;
            let fragments = labels::Fragments::read(connection)?;
            let invariants = Invariants::read(connection, fragments.clone())?;
            Ok((
                work_items::left(connection)?,
                recovered_leases,
                labels::read(connection)?,
                fragments,
                tier_choice::read(connection)?,
                (
                    code_free::read(connection)?,
                    Datasets::read(connection)?,
                    invariants,
                ),
            ))
        })
        .await;
    let left = left.map(
        |(left, recovered_leases, declared, fragments, choices, (code_free, datasets, invariants))| {
            let labels = labels::Declared::of(&declared, fragments, settings.resolved())
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, run_id = %run.identity.id(), "the resumed crawl's Labels no longer read; its requests take the Run's tier and pool");
                    labels::Declared::none(settings.resolved())
                });
            let invariants = invariants.with_avoid_trap_links(labels::TrapLinksAvoidance::of(
                settings.resolved(),
                &labels.settings,
            ));
            (
                left,
                recovered_leases,
                (labels, choices, (code_free, datasets, invariants)),
            )
        },
    );
    let (labels, choices, (code_free, datasets, invariants)) = match left {
        Err(error) => {
            tracing::error!(%error, run_id = %run.identity.id(), "the resumed crawl's work items could not be recovered");
            run.end(failed(&run.identity, &error)).await;
            return;
        }
        Ok((left, recovered_leases, parts)) => {
            if recovered_leases > 0
                && let Err(error) = run
                    .warnings
                    .record_redone(goodfetch_protocol::run::RedoneReport {
                        attempts: recovered_leases,
                        batch_writes: 0,
                    })
                    .await
            {
                tracing::warn!(%error, run_id = %run.identity.id(), "the resumed crawl's redone count was not kept");
            }
            if left == 0
                && let Err(error) = run.warnings.nothing_done(NothingDone::NothingPending).await
            {
                tracing::warn!(%error, run_id = %run.identity.id(), "the resumed crawl's `nothingDone` was not kept");
            }
            parts
        }
    };
    let egress = resumed_domain_policy(settings.resolved(), run.identity.id());
    let invariants = invariants.with_partition_router(crawls.router(run.identity.id()));
    let opened = crawls.open(&run, egress, invariants, datasets).await;
    let code_free = CodeFree::of(code_free, &crawls, &tiers, &run.identity);
    Box::pin(drive(
        run,
        context,
        opened,
        crawls,
        settings,
        (tiers, labels, choices, (code_free, hooks)),
    ))
    .await;
}

/// The tiers a Run's crawl requests are fetched on: its HTTP tier, and the
/// browser's pages through `tiers`, each request on the tier its Label and
/// the Run's `fetch.tier` choose.
struct Fetching<'a> {
    tiers: &'a FetchTiers,
    http: Option<&'a HttpTier>,
    /// The interface `egress.local_addresses` names, whose device each
    /// Session's sockets bind (ADR 0044).
    interface: Option<String>,
    /// The Labels the crawl declares: their settings and their pools.
    labels: std::sync::Arc<labels::Declared>,
    /// The tier the Run's own `fetch.tier` forces.
    run_tier: SetTier,
    /// The Run's own `fetch.http_from`.
    http_from: HttpFrom,
    /// The Run's own `fetch.encoding`, a WHATWG Encoding label.
    run_encoding: Option<String>,
    /// The Run's own `crawl.content_types`.
    run_content_types: ContentTypes,
    /// Whether the Run races its requests' tiers (`fetch.tier_race`).
    races: bool,
    /// Whether the Run allows the `light_browser` tier, which its samples
    /// then also run on (`fetch.light_browser`, ADR 0020).
    light: bool,
    /// What a code-free crawl handles its requests with; none when its
    /// program does.
    code_free: Option<std::sync::Arc<CodeFree>>,
    /// The crawl's Hooks in code, each stage's chain built once.
    hooks: std::sync::Arc<Hooks>,
    /// The requests in flight, as the Run's progress shows them.
    in_flight: SharedInFlight,
    /// The readers of the untouched page of each Label, built once.
    untouched: Untouched,
    /// What an attempt that escalates from a Session's own transport asks
    /// the crawl's Run state through, for the Session it runs again in
    /// (#2416).
    asking: Asking,
}

/// The readers of the untouched page a Run's documents are read by (ADR
/// 0138), built once as its crawl starts: those of the Labels that declare
/// a Page check of their own or that a declared crawl plans, and the
/// Run's, for every other Label.
struct Untouched {
    run: std::sync::Arc<UntouchedReaders>,
    labels: BTreeMap<String, std::sync::Arc<UntouchedReaders>>,
}

impl Untouched {
    /// `run`'s readers, of its Labels `labels`: a code-free crawl's
    /// `code_free` links and fields, each Label's own, else the Run's, each
    /// Label's Page check, else the Run's, and the Page signature while the
    /// Run learns; a program's keep each page's tree for its handler.
    fn of(run: &CrawlRun, labels: &labels::Declared, code_free: Option<&CodeFree>) -> Self {
        let work = run.identity.metrics().counted_work();
        goodfetch_fetch_tier::compile_served_call_selectors(work);
        let demands = code_free.map(CodeFree::untouched).unwrap_or_default();
        let demand =
            |(links, fields): &code_free::Demand, page_check: Option<PageCheck>| UntouchedDemand {
                links: links.clone(),
                fields: fields.clone(),
                page_check,
                signs: attempt::learns(&run.identity),
                // A program's handler reads its pages: each keeps its untouched
                // tree for the handler's calls (spec #1577's #1918).
                keeps: code_free.is_none(),
                // A code-free crawl's formats are read ahead in each document's
                // hand-off to the CPU pool (issue 2189).
                formats: code_free.map(CodeFree::formats).unwrap_or_default(),
            };
        let readers = |own, page_check| {
            std::sync::Arc::new(UntouchedReaders::of(demand(own, page_check), work))
        };
        let run_check = attempt::run_page_check(&run.identity);
        let checks: BTreeMap<&str, &PageCheck> = labels.settings.page_checks().collect();
        let own: BTreeSet<&str> = checks
            .keys()
            .copied()
            .chain(demands.labels.keys().map(String::as_str))
            .collect();
        Self {
            labels: own
                .into_iter()
                .map(|label| {
                    let check = checks
                        .get(label)
                        .map(|&check| check.clone())
                        .or_else(|| run_check.clone());
                    let own = demands.labels.get(label).unwrap_or(&demands.run);
                    (label.to_owned(), readers(own, check))
                })
                .collect(),
            run: readers(&demands.run, run_check),
        }
    }

    /// The readers of a request of `label`.
    fn of_label(&self, label: &str) -> &std::sync::Arc<UntouchedReaders> {
        self.labels.get(label).unwrap_or(&self.run)
    }
}

impl Fetching<'_> {
    /// What an attempt that hands `hand_over` over is handled with: the
    /// crawl's code-free handling, if any, and its Hooks in code.
    fn handling(&self, hand_over: std::sync::Arc<HandOver>) -> Handling {
        let hooks = std::sync::Arc::clone(&self.hooks);
        (hand_over, self.code_free.clone(), hooks)
    }

    /// What the attempt of `leased` of the crawl's live Run `run`, holding
    /// `lease` and watched by `watch`, hands over with its Run's pages,
    /// built once as it is leased: `of_run`, what every attempt of the Run
    /// hands over alike,
    /// with its own room beside the Run's requests, `second_copies`, its
    /// HTTP admission, the send its Permit's grant reserved, what its
    /// request's Label declares, and the tier of
    /// the Session that reads its site files, `site_files`.
    fn hand_over(
        &self,
        (run, of_run): (&std::sync::Arc<CrawlRun>, &std::sync::Arc<RunHandOver>),
        (leased, lease, watch): (&Leased, &WorkItemLease, &Watch),
        (second_copies, fetch_admission, reserved_send): (
            SecondCopies,
            FetchAdmission,
            ReservedSend,
        ),
        site_files: Option<&HttpTier>,
    ) -> std::sync::Arc<HandOver> {
        let label = leased.crawl_request.label.as_str();
        std::sync::Arc::new(HandOver {
            of_run: std::sync::Arc::clone(of_run),
            crawl_request: leased.crawl_request.id.clone(),
            domain_key: leased.waiting.key.clone(),
            second_copies,
            lease: handler_lease(run, (leased, lease, watch), &self.in_flight),
            fetch_admission,
            reserved_send,
            page_check: self.labels.settings.page_check(label).cloned(),
            extractor: self.labels.settings.extractor(label),
            encoding: self
                .labels
                .settings
                .encoding(label, self.run_encoding.as_deref()),
            content_types: self
                .labels
                .settings
                .content_types(label, &self.run_content_types),
            untouched: std::sync::Arc::clone(self.untouched.of_label(label)),
            capture: None,
            site_files: site_files.map(HttpTier::robots_txt_fetch),
            label_settings: self.labels.settings.session_values(label),
            secret_headers: BTreeMap::new(),
        })
    }

    /// How `leased`'s attempt runs in the pool Session `session`, sending
    /// from `sends_from`, as `chosen` (its Label and the Run's `fetch.tier`
    /// chose it as its Session was drawn): a race is timed by the
    /// latencies of its Label on its domain's first requests; and what it
    /// fetches its document with, a sample's `http` run or a race's first
    /// request on `transport`'s Session when one was drawn for it (#2421);
    /// and the tier its site files are read on, from the own transport of
    /// the first of its Sessions that sends from one, the attempt's,
    /// `transport` or `site_files`, else of the attempt's Session, keeping
    /// that Session's cookies (#2422); it asks for its Permit once its
    /// before-request Hooks ran when `permits_after_hooks` (#2905).
    fn served(
        &self,
        state: &RunState,
        leased: &Leased,
        ((session, local, sends_from), chosen): ((&ServingSession, Local, SendsFrom), Chosen),
        (transport, site_files): (Option<DrawnSession>, Option<DrawnSession>),
        (second_copies, settings, permits_after_hooks): (&SecondCopies, PoolSettings, bool),
    ) -> (Tiering, Option<HttpTier>) {
        let request = &leased.crawl_request;
        let plan = match chosen {
            Chosen::Planned(plan) => plan,
            // Until the sample comparison weighs a race's runs (#768), a
            // race learns nothing: a Label on its domain due a sample takes
            // it, so a racing Run learns its choice as any other (ADR
            // 0040's #945 note).
            Chosen::Racing(sample @ AttemptPlan::Sample(_)) => sample,
            Chosen::Racing(learned) => AttemptPlan::Race(Raced {
                label: request.label.clone(),
                domain_key: leased.waiting.key.clone(),
                delay: state.race_delay(&request.label, &leased.waiting.key),
                agrees: !matches!(
                    learned,
                    AttemptPlan::On(TierChoice {
                        tier: FetchTier::Browser,
                        ..
                    })
                ),
            }),
        };
        let http = self.session_tier(session, local);
        let transport = transport.map(|drawn| TransportSession {
            http: self.session_tier(&drawn.session, drawn.local),
            session: drawn.session,
            in_browser: drawn.in_browser,
        });
        let site_files = site_files.map(|drawn| {
            let http = self.session_tier(&drawn.session, drawn.local);
            (drawn.session, http)
        });
        let reader = match (sends_from, &transport, &site_files) {
            (SendsFrom::Browser, Some(sample), _) => {
                sample.http.as_ref().map(|http| (&sample.session.id, http))
            }
            (SendsFrom::Browser, None, Some((drawn, http))) => {
                http.as_ref().map(|http| (&drawn.id, http))
            }
            (SendsFrom::Transport, _, _) | (SendsFrom::Browser, None, None) => {
                http.as_ref().map(|http| (&session.id, http))
            }
        }
        .map(|(session, http)| http.keeping_cookies_of(session));
        let tiering = Tiering::of(
            self.tiers,
            http.as_ref(),
            (plan, self.light),
            self.labels.settings.page_check(&request.label).cloned(),
            second_copies,
        )
        .sending(sends_from, transport)
        .reading_site_files(site_files.map(|(drawn, _)| drawn))
        .escalating((sends_from == SendsFrom::Transport).then(|| {
            let pool = self.labels.pools.pool(&request.label);
            Escalating {
                asking: self.asking.clone(),
                labels: std::sync::Arc::clone(&self.labels),
                pool,
                settings,
            }
        }))
        // Its Permit is asked once its before-request Hooks ran (#2905).
        .permitting(permits_after_hooks.then(|| self.asking.clone()));
        (tiering, reader)
    }

    /// The Run's HTTP tier as the pool Session `session`, holding `local`,
    /// sends on it (ADR 0044), through the Session's own proxy when the Run
    /// sets one (#1640): `None`, which fails the attempt's fetch, when the
    /// Session's addresses are no longer held or its transport cannot be
    /// built, rather than sending from an address the OS chooses.
    fn session_tier(&self, session: &ServingSession, local: Local) -> Option<HttpTier> {
        let http = self.http?;
        let source = match local {
            None => None,
            Some(Ok(addresses)) => Some(LocalSource::new(addresses, self.interface.clone())),
            Some(Err(unavailable)) => {
                tracing::warn!(entry = %unavailable.entry, "a Session's local addresses are no longer held; its HTTP fetches fail");
                return None;
            }
        };
        http.of_session(&session.id, session.proxy_tier.kind(), source.as_ref())
            .inspect_err(|error| tracing::warn!(%error, "a Session's HTTP transport could not be built; its HTTP fetches fail"))
            .ok()
    }

    /// Closes the browser contexts of the retired Sessions of `pool` no
    /// attempt holds any more, for the call `context`.
    async fn retire(&self, run: &RunIdentity, pool: &mut SessionPool, context: &CallContext) {
        for session in pool.closable() {
            if let Some(http) = self.http {
                http.forget_session(&session).await;
            }
            if let Err(error) = self.tiers.retire_browser(run.id(), &session, context).await {
                tracing::error!(%error, run_id = %run.id(), session_id = %session.0, "a retired Session's browser context did not close");
            }
        }
    }
}

/// What each attempt is given: a Session drawn from the crawl's Session
/// pool under the Run's settings now, the tier that fetches its request's
/// document, and what every attempt of the Run hands over alike.
struct Pooled<'a> {
    state: &'a mut RunState,
    settings: PoolSettings,
    fetching: &'a Fetching<'a>,
    handing: &'a std::sync::Arc<RunHandOver>,
}

impl<'a> Pooled<'a> {
    /// Draws from `state`'s pool under `settings`, fetching on `fetching`,
    /// each attempt handing over `handing` with its own part.
    fn of(
        state: &'a mut RunState,
        settings: PoolSettings,
        (fetching, handing): (&'a Fetching<'a>, &'a std::sync::Arc<RunHandOver>),
    ) -> Self {
        Self {
            state,
            settings,
            fetching,
            handing,
        }
    }
}

/// Admits work items up to each serving Connection's room and the HTTP
/// admissions the engine's Resource governor gives the Run now, leases
/// them and draws the Session of the pool that serves each in one write of
/// run state, committed before any handler request is sent, and starts an
/// attempt for each on that Connection, which holds its admission until it
/// ends (ADR 0040). A Run the governor gave none waits for its turn. While
/// a work item leased waits for its Session of the browser client to be
/// drawn, the Run draws those again first, in their turn, and admits no
/// other work item, so no more wait than its Connections have room for
async fn record_in_flight_start(
    run: &std::sync::Arc<CrawlRun>,
    pooled: &Pooled<'_>,
    leased: &crate::work_items::Leased,
    fetches: Option<FetchTier>,
) {
    pooled.fetching.in_flight.lock().await.began(
        run,
        InFlightRequest {
            request_id: leased.crawl_request.id.clone(),
            url: leased.crawl_request.url.clone(),
            phase: if fetches.is_some() {
                InFlightPhase::Fetching
            } else {
                InFlightPhase::Handling
            },
            tier: fetches.map(|tier| tier.as_str().to_owned()),
            attempt: leased.attempt,
            started_at: run.identity.point_in_time(),
        },
    );
    if let Some(router) = pooled.state.stored().partition_router() {
        router.on_start_fetch(&leased.waiting.key);
    }
}

/// Leases ready work items to every handler server with room, up to
/// `handler_concurrency`, and starts each attempt on `pages`.
/// (#2178).
async fn lease_to_servers(
    run: &std::sync::Arc<CrawlRun>,
    run_leases: &Leases,
    policy: CrawlPolicy,
    mut pooled: Pooled<'_>,
    admission: &mut Admission,
    servers: &mut [Serving],
    pages: &mut Pages,
) -> Result<(), StateError> {
    for (place, server) in servers.iter_mut().enumerate() {
        if !server.serves() || server.in_flight >= policy.handler_concurrency {
            continue;
        }
        // A Run with no work item ready asks the governor for nothing, and
        // passes any turn it waits for to the Runs that wait.
        let now = run.identity.clock().now();
        let undrawn = pooled.state.undrawn();
        if undrawn == 0 && admission.ready_at(now).is_none_or(|ready| ready > now) {
            run.governor.share().pass(WorkKind::Http);
            return Ok(());
        }
        let room = policy.handler_concurrency - server.in_flight;
        let mut permits = http_admissions(run, room, undrawn);
        if permits.is_empty() {
            return Ok(());
        }
        let served = served(run, admission, permits.len(), &mut pooled).await?;
        let pool = pooled.state.pool();
        for rotated in pool.rotated_within_block() {
            warn_rotated(run, rotated).await;
        }
        pooled
            .fetching
            .retire(&run.identity, pool, &server.context)
            .await;
        for drawn in served {
            let Drawn {
                leased,
                session:
                    DrawnSession {
                        session,
                        in_browser,
                        local,
                        sends_from,
                    },
                chosen,
                transport,
                site_files,
            } = drawn;
            let lease = run_leases.grant(
                crate::lease::request_ref(&leased.crawl_request),
                leased.lease_epoch,
                policy.lease_length(),
            );
            server.in_flight += 1;
            let copies = admission.second_copies();
            let reserved_send = ReservedSend::at(admission.reserved_send(&leased.crawl_request.id));
            let fetching = &pooled.fetching;
            let (tiering, reader) = fetching.served(
                pooled.state,
                &leased,
                ((&session, local, sends_from), chosen),
                (transport, site_files),
                (&copies, pooled.settings, admission.permits_after_hooks()),
            );
            let admission = FetchAdmission::holding(
                permits
                    .pop()
                    .expect("invariant: one admission per work item admitted"),
            );
            let watch = Watch::new(run.identity.metrics());
            let hand_over = fetching.hand_over(
                (run, pooled.handing),
                (&leased, &lease, &watch),
                (copies, admission.clone(), reserved_send),
                reader.as_ref(),
            );
            let fetches = tiering.tier().or(leased.sitemap.then_some(FetchTier::Http));
            record_in_flight_start(run, &pooled, &leased, fetches).await;
            pages.start(Box::new(Start {
                server: (place, server.context.clone()),
                leased: (leased, (session, in_browser), leased_count(&run.identity)),
                lease,
                watch,
                fetching: (tiering, fetching.handling(hand_over)),
                admission,
            }));
        }
        // Fewer were ready than the governor admitted: each admission left
        // goes back, and the Run's turn to the Runs that wait.
        if !permits.is_empty() {
            drop(permits);
            run.governor.share().pass(WorkKind::Http);
            return Ok(());
        }
    }
    Ok(())
}

/// What a crawl with nothing to deliver now does next.
enum Waited {
    /// It ended the Run, or the Run stopped at once.
    Ended,
    /// The Run is asked to stop at its next safe point.
    Stop(StopReason),
    /// `run.finish` let it finish, a Connection joined to serve it, or a
    /// seed was added: look for work once more.
    Again,
}

/// Finishes a crawl with no work item left, with what its bounds and caps
/// cut as its Completeness reasons, unless `crawl.keep_alive`, one of the
/// settings the Run resolved as it opened, holds it until `run.finish` lets
/// it finish: until then it waits for new work, as the Run's own timeout
/// and a stop still end it (RT-12). Before it finishes, it closes its
/// intake in a job of the Run state's writer that looks once more for a
/// pending work item: a re-admission or a seed added since its last look is
/// delivered, and one coming later is refused (#914, #1005). That job first
/// gives back each work item still leased, whose attempt ended with its
/// outcome unwritten: retried, it is delivered, and the crawl does not
/// finish over it. That job, or a batch of its own while the crawl is kept
/// alive, also writes the tier choices' counts `state` holds that the run
/// file has not heard of: no lease follows the last draws to carry them
/// (ADR 0142). A crawl kept alive seals the open batch before it waits, so
/// what it did is in the file while it waits (ADR 0142). What that job
/// changed of the crawl's requests by state is counted and shown with the
/// requests `in_flight`.
async fn drained(
    run: &CrawlRun,
    resolved: &Resolved,
    (admission, state, handoffs): (&mut Admission, &mut RunState, &mut PartitionHandoffs),
    servers: &mut Vec<Serving>,
    arrivals: &mut Opened,
    in_flight: &SharedInFlight,
) -> Waited {
    let keeps_alive: bool = resolved.get(&CRAWL_KEEP_ALIVE);
    let counted = state.counted();
    if keeps_alive && !run.end.is_let_finish() {
        if !counted.is_empty()
            && let Err(error) = state.stored().count(counted).await
        {
            tracing::warn!(%error, run_id = %run.identity.id(), "the tier choices' counts were not written");
        }
        // It waits for new work, for as long as none comes: what it did is
        // sealed into the file first, so a reader sees it now rather than
        // once the open batch's interval passed (ADR 0142).
        if let Err(error) = state.seal().await {
            tracing::warn!(%error, run_id = %run.identity.id(), "the open batch was not sealed");
        }
    } else {
        let lost = AttemptFailure::outcome_not_written("its attempt ended and left it leased");
        let unwritten = Failure {
            code: lost.code,
            message: lost.message,
            details: lost.details,
        };
        let retry_max = CrawlPolicy::of(resolved).retry_max;
        let ended_at = run.identity.point_in_time();
        // Its answer promises nothing outside (#2117): the Run's end, which
        // follows it, syncs, and so does a later call's refusal, as its own
        // write commits after the close.
        let closed = state
            .stored()
            .close_if_drained(counted, (unwritten, retry_max), ended_at)
            .await;
        let ending = match closed {
            Ok((short, changed)) => {
                state.changed(changed);
                show_counted(run, state, in_flight, []).await;
                match short {
                    Some(reasons) => Ending::Finished(reasons),
                    // A work item it gave back is pending in a batch the
                    // next reads must see (ADR 0142), and memory missed it.
                    None => match state.spill().seal().await {
                        Ok(()) => return Waited::Again,
                        Err(error) => failed(&run.identity, &error),
                    },
                }
            }
            Err(error) => {
                tracing::error!(%error, run_id = %run.identity.id(), "the crawl's work items could not be read");
                failed(&run.identity, &error)
            }
        };
        end(run, admission, ending).await;
        return Waited::Ended;
    }
    progress::show_waits(
        run,
        &[],
        resolved,
        run.identity.clock().now(),
        Room::None,
        &[],
        in_flight,
    )
    .await;
    progress::show_idle(run, true);
    waited(
        run,
        (admission, state, handoffs),
        servers,
        arrivals,
        in_flight,
        true,
    )
    .await
}

/// Waits, with nothing to deliver now, until the Run stops at once, is
/// asked to stop at its next safe point, a Connection joins to serve it, a
/// seed is added or failures are re-admitted or, `until_finish`,
/// `run.finish` lets it finish; meanwhile it answers what other tasks ask
/// of the crawl's Run state, `state`, serves what they send its
/// admission's Politeness, and shows what a write it waited
/// for changed of the crawl's requests by state, with the requests
/// `in_flight`.
async fn waited(
    run: &CrawlRun,
    (admission, state, handoffs): (&mut Admission, &mut RunState, &mut PartitionHandoffs),
    servers: &mut Vec<Serving>,
    arrivals: &mut Opened,
    in_flight: &SharedInFlight,
    until_finish: bool,
) -> Waited {
    loop {
        tokio::select! {
            biased;
            () = run.identity.owner().cancelled() => {
                admission.close().await;
                release(run, state.stored()).await;
                return Waited::Ended;
            }
            reason = run.identity.stopping() => return Waited::Stop(reason),
            () = run.end.let_finish(), if until_finish => return Waited::Again,
            Some(server) = arrivals.joined.recv() => {
                servers.push(Serving::joined(server));
                return Waited::Again;
            }
            Some(ask) = arrivals.asked.next() => {
                if answered(run, (&mut *admission, &mut *state, &mut *handoffs), in_flight, ask).await {
                    return Waited::Again;
                }
            }
            () = admission.serve_politeness() => {}
        }
    }
}

/// What a crawl with no attempt in flight does next.
enum Idle {
    /// Admit the work items its queues now hold.
    Admit,
    /// Wait until its admission is ready or the Run stops.
    Wait,
    /// Finish: no work item is pending.
    Done,
}

/// What a crawl with no attempt in flight does next: its queues filled
/// again from the pending work items when they hold none ready, once any
/// work item an admission left with no domain key is keyed, which lets
/// the pending work items go from memory (#2169). Its reads decide with no
/// seal, knowing in memory each change of the open batch (ADR 0142).
async fn when_idle(
    run: &CrawlRun,
    admission: &mut Admission,
    state: &mut RunState,
) -> Result<Idle, StateError> {
    if admission.ready_at(run.identity.clock().now()).is_some() {
        return Ok(Idle::Wait);
    }
    if key_new(state.stored(), admission, Unkeyed::Running).await? {
        state.spill();
    }
    fill(state, admission, None).await?;
    if admission.ready_at(run.identity.clock().now()).is_some() {
        return Ok(Idle::Admit);
    }
    Ok(if state.any_pending().await? {
        Idle::Wait
    } else {
        Idle::Done
    })
}

/// What settling one ended attempt keeps of it once its Session is scored,
/// for its Connection's place, its domain's turn and queue after its
/// outcome is written.
struct Settling {
    server: usize,
    waiting: Waiting,
    domain: Ended,
    held: Option<SystemTime>,
}

/// What one ended attempt's outcome writes beside its work item's end:
/// what its Session's score changed, and its tier choice once its sample
/// was classified.
struct Scored {
    changes: Changes,
    chosen: Option<(String, String, Unit)>,
    escalate_retry: bool,
    resample_release: bool,
}

/// The settlements whose outcomes the run state's writer has yet to
/// answer, which the delivery loop polls beside its other work and never
/// waits for alone (#2168).
type Settlements = FuturesUnordered<Settlement>;

/// A group of ended attempts whose outcomes are queued with the run
/// state's writer: once each is answered, what each one's settling keeps
/// and what its outcome left the delivery to do, in their order.
type Settlement = Pin<Box<dyn Future<Output = (Vec<Settling>, Vec<Finished>)> + Send>>;

/// Settles the attempts that ended, `ended`, in the order they ended,
/// under the Run's policy and pool settings, resolved as it opened (ADR
/// 0138): scores each one's Session; queues each one's outcome as one job of the run state's
/// writer, in their order, so the writer takes them in one group rather
/// than the loop waiting for each in turn (#1765), and each one's failure
/// rolls back its own alone (ADR 0138). It answers the group's
/// settlement, which the loop polls beside its other work rather than
/// waiting for it (#2168): at `batch` an outcome rides the writer's open
/// batch, and no page waits for the writer. [`completed`] finishes it.
async fn settled(
    run: &std::sync::Arc<CrawlRun>,
    read: Read,
    (state, fetching): (&mut RunState, &Fetching<'_>),
    servers: &mut [Serving],
    ended: Vec<Attempt>,
) -> Settlement {
    let (attempts, settlings, scores) = scored(run, read, &mut *state, servers, ended);
    for attempt in &attempts {
        fetching
            .retire(
                &run.identity,
                state.pool(),
                &servers[attempt.server].context,
            )
            .await;
    }
    let mut queued = Vec::with_capacity(attempts.len());
    for ((attempt, settling), scored) in attempts.into_iter().zip(&settlings).zip(scores) {
        let held = settling.held.is_some();
        let on = (run, state.stored());
        // A Label's own `crawl.retry.handler_failed` replaces the Run's
        // for its requests' handler and Hooks (ADR 0104).
        let policy = read.policy.under_label(
            fetching
                .labels
                .settings
                .retries_handler_failed(&attempt.leased.crawl_request.label),
        );
        queued.push(queue_outcome(on, policy, held, attempt, scored).await);
    }
    let stored = state.stored().clone();
    Box::pin(async move {
        let finished = join_all(queued.into_iter().map(|queued| queued.finished(&stored))).await;
        (settlings, finished)
    })
}

/// Finishes a settlement once its outcomes were written: frees each
/// attempt's place on its Connection, which its page holds until then so
/// that a Connection's handler concurrency counts the pages it has not
/// settled and a retried work item goes back before its place is leased
/// again; counts what they changed of the crawl's requests by state and
/// shows it with the attempts out of the requests in flight, as one change
/// of the Run's progress (#2167); then returns each one's domain turn and
/// puts each retried work item back in its queue, in their order, offers
/// its domain's queue each work item an outcome added, keyed as it was
/// added, and journals what the queues changed.
async fn completed(
    run: &CrawlRun,
    (admission, servers): (&mut Admission, &mut [Serving]),
    (state, fetching): (&mut RunState, &Fetching<'_>),
    (settlings, finished): (Vec<Settling>, Vec<Finished>),
) {
    let mut again = Vec::with_capacity(finished.len());
    let mut keyed = Vec::new();
    for (outcome, settling) in finished.into_iter().zip(&settlings) {
        servers[settling.server].in_flight -= 1;
        state.settled(outcome.leased, outcome.again, outcome.commits);
        keyed.extend(state.added(outcome.keyed, outcome.commits));
        again.push(outcome.again);
        state.changed(outcome.changed);
    }
    if let Some(router) = state.stored().partition_router() {
        for settling in &settlings {
            router.on_finish_fetch(&settling.waiting.key);
        }
    }
    let ended = settlings
        .iter()
        .map(|settling| settling.waiting.id.as_str());
    show_counted(run, state, &fetching.in_flight, ended).await;
    returned(run, admission, settlings.into_iter().zip(again)).await;
    for waiting in keyed {
        admission.enqueue(waiting);
    }
    journal(run, state.stored(), admission).await;
}

/// Waits for every settlement in `settling`, finishing none: the crawl was
/// cancelled, and its leases are released next.
async fn abandoned(settling: &mut Settlements) {
    while settling.next().await.is_some() {}
}

/// Marks the Connection of each attempt of `ended` gone when its client
/// went, and scores its Session in `state`'s pool under what the loop
/// `read`, in their order, answering them with what each one's settling
/// keeps and what its outcome writes of its score and tier choice. Each
/// stays among the requests in flight its Run's progress shows until its
/// outcome is written.
fn scored(
    run: &CrawlRun,
    read: Read,
    state: &mut RunState,
    servers: &mut [Serving],
    ended: Vec<Attempt>,
) -> (Vec<Attempt>, Vec<Settling>, Vec<Scored>) {
    let mut attempts = Vec::with_capacity(ended.len());
    let mut settlings = Vec::with_capacity(ended.len());
    let mut scores = Vec::with_capacity(ended.len());
    for mut attempt in ended {
        let mut chosen = attempt.sampled.take().map(|(sampled, weighed)| {
            let unit = state.classify(&sampled, weighed, wall_ms(&run.identity));
            (sampled.label, sampled.domain_key, unit)
        });
        // A refusal of the transport drops its Label's choice on the
        // domain, which its outcome writes (#2419): never a sample's.
        if attempt.refused {
            let (label, domain_key) = (
                &attempt.leased.crawl_request.label,
                &attempt.leased.waiting.key,
            );
            chosen = state
                .invalidate(label, domain_key)
                .map(|unit| (label.clone(), domain_key.clone(), unit));
        }
        if let Some((raced, latency)) = attempt.raced.take() {
            state.time(&raced.label, &raced.domain_key, latency);
        }
        let pool = state.pool();
        if let Answer::ClientGone = attempt.answer {
            servers[attempt.server].gone = true;
        }
        let waiting = attempt.leased.waiting.clone();
        let replaying = run
            .browser
            .engine
            .recordings()
            .is_replaying(run.identity.id());
        let domain = if replaying {
            goodfetch_engine::admission::Ended::Done
        } else {
            domain_ending(
                &attempt.answer,
                attempt.document.as_ref(),
                run.identity.clock().now(),
                run.identity.clock().wall(),
            )
        };
        if attempt.moved {
            pool.moved_to_browser(&waiting.key);
        }
        // An attempt that escalated from its Session's own transport ran
        // again in a Session of the browser, whose answer is the attempt's:
        // the first met what only a browser serves, which says nothing of
        // how its client fares. One its site refused on the transport
        // retires its Session and moves no proxy tier (#2419).
        let effect = if attempt.refused {
            Effect::TransportRefused
        } else {
            effect(&attempt.answer)
        };
        // The Session whose run answered takes the score, and every other
        // one the attempt drew none: a sample's `http` run sent from a
        // Session of its own, whose attempt's answer is its browser run's,
        // or a race's first request sent from one, unless its answer is
        // the attempt's (#2421).
        let now = run.identity.clock().wall();
        let (changes, escalate_retry) =
            settle_sessions(state, &attempt, &waiting, effect, &read.pool, now);
        let resample_release = if attempt.refused {
            state.record_transport_refusal(&waiting.id)
        } else {
            state.clear_transport_refusal(&waiting.id);
            false
        };
        let held = if replaying {
            None
        } else {
            held_past_bound(
                &attempt.answer,
                attempt
                    .handed_at
                    .unwrap_or_else(|| run.identity.clock().wall()),
                read.longest_wait,
            )
        };
        settlings.push(Settling {
            server: attempt.server,
            waiting,
            domain,
            held,
        });
        scores.push(Scored {
            changes,
            chosen,
            escalate_retry,
            resample_release,
        });
        attempts.push(attempt);
    }
    (attempts, settlings, scores)
}

/// Settles every Session an attempt held and answers the pool's changes and
/// whether the request should be re-admitted on the replacement Session
/// without spending `crawl.retry.max` (ADR 0021; spec #600).
fn settle_sessions(
    state: &mut RunState,
    attempt: &Attempt,
    waiting: &Waiting,
    effect: Effect,
    pool_settings: &PoolSettings,
    now: SystemTime,
) -> (Changes, bool) {
    let pool = state.pool();
    let (escalated_outcome, on_session, on_transport) = match &attempt.escalated {
        Some(escalated) => (
            Some(pool.settle(escalated, &waiting.key, effect, pool_settings, now)),
            Effect::Neutral,
            Effect::Neutral,
        ),
        None if attempt.transport_answered => (None, Effect::Neutral, effect),
        None => (None, effect, Effect::Neutral),
    };
    let session_outcome = pool.settle(
        &attempt.session,
        &waiting.key,
        on_session,
        pool_settings,
        now,
    );
    let transport_outcome = attempt
        .transport
        .as_ref()
        .map_or(SettleOutcome::Unchanged, |transport| {
            pool.settle(transport, &waiting.key, on_transport, pool_settings, now)
        });
    // The Session drawn only to read the attempt's site files: what they
    // answer says nothing of how its client fares (#2422).
    if let Some(reader) = &attempt.site_files {
        let _ = pool.settle(reader, &waiting.key, Effect::Neutral, pool_settings, now);
    }
    let changes = pool.changes();
    let settle_outcome = match escalated_outcome {
        Some(outcome) => outcome,
        None if session_outcome == SettleOutcome::Unchanged => transport_outcome,
        None => session_outcome,
    };
    let escalate_retry = if settle_outcome.should_re_admit(state.escalations_used(&waiting.id)) {
        state.record_escalation(&waiting.id);
        true
    } else {
        state.clear_escalations(&waiting.id);
        false
    };
    (changes, escalate_retry)
}

/// Returns, in their order, each settled attempt's domain turn to
/// `admission`, holding its domain first until the time its response asked
/// past the Run's longest wait, and puts its work item back in its queue
/// when it waits again, counting a retry but not a release.
async fn returned(
    run: &CrawlRun,
    admission: &mut Admission,
    settled: impl Iterator<Item = (Settling, Again)>,
) {
    for (settling, again) in settled {
        let Settling {
            waiting,
            domain,
            held,
            ..
        } = settling;
        if let Some(asked) = held {
            let clock = run.identity.clock();
            if let Ok(wait) = asked.duration_since(clock.wall()) {
                admission.refuse(&waiting.key, clock.now() + wait, asked);
            }
        }
        admission
            .ended(
                &waiting.id,
                &waiting.key,
                run.identity.clock().now(),
                domain,
            )
            .await;
        if again == Again::Retried {
            count_retry(&run.identity);
        }
        if again.waits() {
            admission.enqueue(waiting);
        }
    }
}

/// Opens the Run's admission and its Run state, which starts from the
/// Session pool the run file holds and from `choices`, and admits within
/// what `arrivals` opened the crawl with, or ends the Run as failed when
/// they could not open.
async fn opened(
    run: &CrawlRun,
    settings: &RunSettings,
    choices: TierChoices,
    arrivals: &Opened,
) -> Option<(Admission, RunState)> {
    match open(run, settings, arrivals).await {
        Ok((admission, (pool, opening), stored)) => {
            Some((admission, RunState::new(pool, choices, opening, stored)))
        }
        Err(error) => {
            tracing::error!(%error, run_id = %run.identity.id(), "the crawl's admission could not open");
            run.end(failed(&run.identity, &error)).await;
            None
        }
    }
}

/// Opens the Run's admission, the gate Foxhound's composition passes in,
/// and what its Run state reads and writes of the run file, each work
/// item it adds with no attempt keyed as that gate keys it; keys the work
/// items not keyed yet and fills each domain's queue; and opens its
/// Session pool from the run file, on an `Entropy` of its own, with what
/// else its Run state starts from ([`Opening`]).
async fn open(
    run: &CrawlRun,
    settings: &RunSettings,
    arrivals: &Opened,
) -> Result<(Admission, (SessionPool, Opening), Stored), String> {
    let resolved = settings.resolved();
    let mut admission = run
        .admission(resolved)
        .await
        .map_err(|error| error.to_string())?
        .ok_or("the composition passes in no gate in admission")?;
    let within = Within {
        egress: std::sync::Arc::clone(&arrivals.egress),
        invariants: arrivals.invariants.clone(),
        staging: arrivals.staging.clone(),
        intake: arrivals.intake.clone(),
    };
    let stored = Stored::new(
        run.state.clone(),
        within,
        (admission.keys(), run.identity.clock()),
        run.identity.metrics(),
    )
    .with_recorder(run.browser.engine.recordings().recorder(run.identity.id()));
    stored
        .fill_memory()
        .await
        .map_err(|error| error.to_string())?;
    key_new(&stored, &mut admission, Unkeyed::Opening)
        .await
        .map_err(|error| error.to_string())?;
    // As the crawl opens it has claimed nothing: the run file holds every
    // pending work item.
    for waiting in stored
        .waiting(None, admission.bound())
        .await
        .map_err(|error| error.to_string())?
    {
        admission.enqueue(waiting);
    }
    let (pool, opening) = stored
        .open(run.entropy.fork().await)
        .await
        .map_err(|error| error.to_string())?;
    let pool = match Rotation::of(resolved) {
        Some(rotation) => pool.with_local_addresses(LocalAddressing::new(
            rotation,
            BlockSizes::of(resolved),
            std::sync::Arc::new(System),
            // No Session's every request leaves through the Run's proxy
            // yet: the HTTP tiers send direct from its addresses, so a block
            // always blocks the address the site saw (ADR 0044's #682 note).
            false,
        )),
        None => pool,
    };
    let ladder = proxy_ladder(resolved)?;
    let pool = pool.with_ladder(ladder);
    Ok((admission, (pool, opening), stored))
}

/// The Run's proxy-tier escalation ladder from its configured `proxy.provider`,
/// `proxy.kind` and `escalation.proxy_kinds` (ADR 0021; spec #600).
fn proxy_ladder(resolved: &Resolved) -> Result<Ladder, String> {
    let offered =
        goodfetch_fetch_tier::offered_proxy_kinds(resolved).map_err(|error| error.to_string())?;
    let rungs: Vec<LadderRung> = offered
        .into_iter()
        .map(|entry| LadderRung {
            kind: entry.kind,
            rotatable: entry.rotatable,
        })
        .collect();
    let initial = resolved
        .get::<Option<&str>>(&PROXY_KIND)
        .and_then(ProxyKind::named);
    let narrowed: Option<Vec<ProxyKind>> =
        resolved
            .value(&ESCALATION_PROXY_KINDS)
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().and_then(ProxyKind::named))
                    .collect()
            });
    Ok(Ladder::build(&rungs, initial, narrowed.as_deref()))
}

/// The interface `egress.local_addresses` names, if it names one.
fn local_interface(resolved: &Resolved) -> Option<String> {
    match LocalAddresses::parse(resolved.value(&EGRESS_LOCAL_ADDRESSES)) {
        Ok(LocalAddresses::Interface(name)) => Some(name),
        _ => None,
    }
}

/// What the Run's own fetches, robots.txt's and sitemaps', send from under
/// `egress.local_addresses`: the addresses of the rotation's first
/// position, which the Run's first Session takes (ADR 0044).
///
/// # Errors
///
/// A message when the host no longer holds them.
fn run_source(
    resolved: &Resolved,
    interface: Option<&String>,
) -> Result<Option<LocalSource>, String> {
    let Some(rotation) = Rotation::of(resolved) else {
        return Ok(None);
    };
    let addresses = rotation
        .session(&System, 0)
        .map_err(|unavailable| goodfetch_engine::CallError::from(unavailable).to_string())?;
    Ok(Some(LocalSource::new(addresses, interface.cloned())))
}

/// Hands the Run's report the warning that `rotated` took an address within
/// a block blocked on its domain (ADR 0044).
async fn warn_rotated(run: &CrawlRun, rotated: Rotated) {
    let warning = RunWarning {
        code: LOCAL_ADDRESS_ROTATED_WITHIN_BLOCK.to_owned(),
        message: format!(
            "Every block of `egress.local_addresses` was blocked on {} during the run, so the Session that replaced a blocked one took an address within a blocked block.",
            rotated.domain_key
        ),
        sessions: vec![rotated.session.0],
        folder: None,
    };
    if let Err(error) = run.warnings.warn(warning).await {
        tracing::warn!(%error, run_id = %run.identity.id(), "the warning of a Session rotating within a block was not kept");
    }
}

/// How many work items not keyed yet [`key_new`] reads at a time, so the
/// seeds of a start never sit in memory whole.
const KEYED_AT_ONCE: usize = 1024;

/// Keys each work item not keyed yet, `found` as the crawl opens or once
/// it is idle, and answers whether it keyed any. A start keys its seeds in
/// the write that adds them, as its gate keys them (#2168), and every work
/// item added once the crawl runs is keyed in the write that adds it, a
/// seed, a re-admission, an attempt's links and a sitemap's entries
/// (#2167), so a crawl finds none unless a start ran with no gate; one an
/// admission left so would wait outside every domain's queue for ever, and
/// is keyed here, in a write the Run state counts. It offers each to its
/// domain's queue, which takes it unless full; one it refuses waits in run
/// state until its queue fills again. At a level that batches attempts a
/// round's keys ride the open batch, which the next read would not see, so
/// each round that keyed any seals it (ADR 0142): later reads see them.
async fn key_new(
    stored: &Stored,
    admission: &mut Admission,
    found: Unkeyed,
) -> Result<bool, StateError> {
    let mut keyed = false;
    loop {
        let unkeyed = stored.unkeyed(KEYED_AT_ONCE).await?;
        let read = unkeyed.len();
        if read > 0 {
            key(stored, admission, unkeyed, found).await?;
            stored.seal().await?;
            keyed = true;
        }
        if read < KEYED_AT_ONCE {
            return Ok(keyed);
        }
    }
}

/// Keys each of `unkeyed`, as [`key_new`] does.
async fn key(
    stored: &Stored,
    admission: &mut Admission,
    unkeyed: Vec<(String, Waiting)>,
    found: Unkeyed,
) -> Result<(), StateError> {
    if unkeyed.is_empty() {
        return Ok(());
    }
    let keyed: Vec<Waiting> = unkeyed
        .into_iter()
        .map(|(url, waiting)| Waiting {
            key: admission.key(&url),
            ..waiting
        })
        .collect();
    let keys: Vec<(String, String)> = keyed
        .iter()
        .map(|waiting| (waiting.id.clone(), waiting.key.clone()))
        .collect();
    stored.key(keys, found).await?;
    for waiting in keyed {
        admission.enqueue(waiting);
    }
    Ok(())
}

/// Fills the queue of `key`, or of every key when `None`, from the pending
/// work items `state` reads, at most its bound.
async fn fill(
    state: &mut RunState,
    admission: &mut Admission,
    key: Option<String>,
) -> Result<(), StateError> {
    for waiting in state.waiting(key, admission.bound()).await? {
        admission.enqueue(waiting);
    }
    Ok(())
}

/// Admits up to `room` work items ready now, leases them and draws their
/// Sessions, then fills again each domain's queue that drained. Each one
/// first charges the request it is against the Limits that hold the Run
/// (ADR 0041): once one has nothing left, or one the engine cannot
/// evaluate covers it, the Run is asked to stop at its next safe point and
/// nothing more is admitted.
async fn admit(
    run: &CrawlRun,
    admission: &mut Admission,
    room: usize,
    pooled: &mut Pooled<'_>,
) -> Result<Vec<Drawn>, StateError> {
    let now = run.identity.clock().now();
    let mut ids = Vec::new();
    let mut keys = Vec::new();
    let mut drained = Vec::new();
    let mut refused = Vec::new();
    let mut charges = UnjournaledCharges::default();
    while ids.len() < room {
        let Some(admitted) = admission.admit(now).await else {
            break;
        };
        if let Some(until) = admitted.refused_until {
            if admitted.drained {
                drained.push(admitted.key.clone());
            }
            refused.push((admitted, until));
            continue;
        }
        match run
            .charging
            .charge_unjournaled(&mut charges, REQUESTS, 1)
            .await
        {
            Ok(()) => {}
            Err(ChargeError::Refused(Refusal::Reached(_) | Refusal::NotUnderstood(_))) => break,
            Err(error) => return Err(error.into()),
        }
        if admitted.drained {
            drained.push(admitted.key.clone());
        }
        ids.push(admitted.id);
        keys.push(admitted.key);
    }
    if !refused.is_empty() {
        // Each ended in a batch a read may not see yet.
        let unsent: Vec<String> = refused
            .iter()
            .map(|(admitted, _)| admitted.id.clone())
            .collect();
        let ran = end_unsent(&run.identity, pooled.state.stored(), admission, refused).await?;
        pooled.state.changed(ran.answer);
        pooled
            .state
            .gone(unsent.into_iter().map(|id| (id, ran.commits)));
        show_counted(run, pooled.state, &pooled.fetching.in_flight, []).await;
    }
    let asked: Vec<(String, String)> = ids.into_iter().zip(keys).collect();
    let drawn = if asked.is_empty() {
        Vec::new()
    } else {
        leased_and_drawn(run, charges, asked.clone(), pooled).await?
    };
    // A work item a rule learned later merged after the gate took it is
    // no longer pending: it gives its domain's turn back unsent.
    for (id, key) in &asked {
        if !drawn
            .iter()
            .any(|drawn| drawn.leased.crawl_request.id == *id)
            && !pooled.state.waits_to_draw(id)
        {
            admission.ended(id, key, now, Ended::Done).await;
        }
    }
    for key in drained {
        fill(pooled.state, admission, Some(key)).await?;
    }
    Ok(drawn)
}

/// Leases each pending work item of `asked`, by ID with its domain key, in
/// `pooled`'s Run state, whose claim journals `charges`, and draws the
/// Session that serves each and how its tier is chosen (ADR 0142); one
/// whose request needs the browser and finds no Session of that client
/// with room nor a browser-page place waits in the Run state (#2178).
async fn leased_and_drawn(
    run: &CrawlRun,
    charges: UnjournaledCharges,
    asked: Vec<(String, String)>,
    pooled: &mut Pooled<'_>,
) -> Result<Vec<Drawn>, StateError> {
    let drawing = drawing(run, pooled);
    pooled
        .state
        .lease(&run.charging, charges, asked, &drawing)
        .await
}

/// The HTTP admissions the Run's share gives now, at most `room`, and no
/// more than the `undrawn` work items that wait to be drawn while any does
/// (#2178).
fn http_admissions(run: &CrawlRun, room: usize, undrawn: usize) -> Vec<Permit> {
    let room = if undrawn == 0 {
        room
    } else {
        room.min(undrawn)
    };
    std::iter::from_fn(|| run.governor.share().try_admit(WorkKind::Http))
        .take(room)
        .collect()
}

/// At most `room` work items to start now, each with its Sessions drawn:
/// while any leased waits for a Session of the browser client to have
/// room or for a browser-page place, those drawn again, in their turn;
/// else those [`admit`] admits now (#2178).
async fn served(
    run: &CrawlRun,
    admission: &mut Admission,
    room: usize,
    pooled: &mut Pooled<'_>,
) -> Result<Vec<Drawn>, StateError> {
    if pooled.state.undrawn() == 0 {
        return admit(run, admission, room, pooled).await;
    }
    let drawing = drawing(run, pooled);
    Ok(pooled.state.redraw(&drawing, room))
}

/// What the Run's settings say of a draw in `pooled`, at the Run's wall
/// clock now.
fn drawing<'a>(run: &'a CrawlRun, pooled: &Pooled<'a>) -> Drawing<'a> {
    let fetching = pooled.fetching;
    Drawing {
        labels: &fetching.labels,
        settings: pooled.settings,
        run_tier: fetching.run_tier,
        http_from: fetching.http_from,
        races: fetching.races,
        hooks: &fetching.hooks,
        reads_site_files: fetching.http.is_some()
            && pooled
                .handing
                .site_preferences
                .reads_robots_txt(goodfetch_fetch_tier::Request::CrawlRequest),
        wall: (run.identity.clock().wall(), wall_ms(&run.identity)),
        places: run.governor.share(),
    }
}

/// Writes what the gate changed into the run file.
async fn journal(run: &CrawlRun, stored: &Stored, admission: &mut Admission) {
    let clock = run.identity.clock();
    if let Some(journal) = admission.journal(clock.wall(), clock.now())
        && let Err(error) = stored.journal(journal).await
    {
        tracing::warn!(%error, run_id = %run.identity.id(), "the crawl's per-domain queues were not journaled");
    }
}

/// Sleeps until `moment`, if any.
async fn sleep_until(clock: Clock, moment: Option<Instant>) {
    if let Some(moment) = moment {
        clock.sleep_until(moment).await;
    }
}

/// One more retry in `goodfetch.work_item.retried`.
fn count_retry(run: &RunIdentity) {
    run.metrics()
        .meter()
        .u64_counter(WORK_ITEM_RETRIED.name)
        .with_description(WORK_ITEM_RETRIED.description)
        .with_unit(WORK_ITEM_RETRIED.unit)
        .build()
        .add(1, &[]);
}

/// An ended attempt's outcome, queued as one job of the run state's
/// writer, and what finishing it needs once that job answers.
struct QueuedOutcome {
    leased: Leased,
    lease: WorkItemLease,
    run: std::sync::Arc<CrawlRun>,
    /// The retry rule its attempt ends under when its job fails.
    policy: CrawlPolicy,
    /// Whether it commits its answer.
    commits: bool,
    written: QueuedEnd,
}

/// What an attempt's outcome left the delivery to do once it was written:
/// its work item as its lease took it, each work item it added keyed, in
/// order, as its first lease takes it, whether its work item waits again,
/// for a retry or released, and what its job changed of the crawl's
/// requests by state, with the commits the writer had acknowledged when
/// that job ran (#2679).
struct Finished {
    leased: Leased,
    keyed: Vec<Leased>,
    again: Again,
    changed: Changed,
    commits: u64,
}

/// Queues `attempt`'s outcome as one job of the run state's writer (ADR
/// 0138), with what its Session's score changed and its tier choice,
/// `scored`: its Records committed once while its lease holds, its
/// links admitted and keyed, or its handler's skip, its block, or its work
/// item retried or failed, under `policy`, its Label's own, with no retry when its
/// failure's site asked for a time further away than the Run waits
/// (`held`), or its sitemap's entries admitted and keyed, the fetch ended
/// with no outcome (ADR 0093).
async fn queue_outcome(
    (run, file): (&std::sync::Arc<CrawlRun>, &Stored),
    policy: CrawlPolicy,
    held: bool,
    attempt: Attempt,
    scored: Scored,
) -> QueuedOutcome {
    let Attempt {
        leased,
        lease,
        answer,
        refused: transport_refused,
        ..
    } = attempt;
    let (work_item, lease_epoch) = (leased.crawl_request.id.clone(), leased.lease_epoch);
    let masks = run.keys.secrets().mask().masks().clone();
    let tries = leased.tries;
    let on = (run, file, policy);
    let failure = move |failure, why: &Why, retryable| {
        retried_or_failed(policy, tries, failure, why, retryable)
    };
    let mut commits = false;
    let unsuccessful = match answer {
        Answer::Handled(CrawlRequestHandled {
            skipped: Some(skip),
            ..
        }) => Unsuccessful::Skipped {
            reason: SkipReason::Handler,
            message: Some(skip.message),
        },
        Answer::Refused(reason) => refused(reason),
        Answer::RobotsTxtUnreachable(message) | Answer::HopsRobotsTxtUnreachable(message)
            if policy.may_retry(leased.tries) =>
        {
            Unsuccessful::Retried(Failure::new(SITE_PREFERENCES_REFUSED.name, &message))
        }
        Answer::RobotsTxtUnreachable(_) | Answer::HopsRobotsTxtUnreachable(_) => {
            refused(SkipReason::RobotsTxt)
        }
        Answer::SitemapRead(document) => {
            let ending = file.sitemap_read(AttemptKey::new(work_item, lease_epoch), document);
            return queued(on, (leased, lease), (scored, ending), false).await;
        }
        Answer::Handled(handled) => {
            match lease.committing(
                &run.state,
                &masks,
                handled.records,
                run.identity.point_in_time(),
            ) {
                Ok(commit) => {
                    commits = true;
                    let refused: Refusing =
                        Box::new(move |refusal: goodfetch_engine::CallError| {
                            let (kept, why, retryable) = refused_commit(&masks, &refusal);
                            failure(kept, &why, retryable)
                        });
                    let ending = attempt_outcome::Ending::Commit { commit, refused };
                    return queued(on, (leased, lease), (scored, ending), commits).await;
                }
                Err(_) => failure(
                    Failure::new(LEASE_LOST.name, LEASE_LOST.description),
                    &Why::Other,
                    LEASE_LOST.retryable,
                ),
            }
        }
        Answer::ClientGone => failure(
            Failure::new(CLIENT_GONE.name, CLIENT_GONE.description),
            &Why::Other,
            CLIENT_GONE.retryable,
        ),
        Answer::LeaseEnded => failure(
            Failure::new(HANDLER_LOST.name, HANDLER_LOST.description),
            &Why::Other,
            HANDLER_LOST.retryable,
        ),
        Answer::Released => Unsuccessful::Released,
        Answer::Failed(failed) => {
            let failed = *failed;
            let (why, retryable) = (failed.why().clone(), failed.retryable);
            let kept = kept_failure(&masks, failed.code, &failed.message, failed.details);
            match why {
                // A refusal of the transport runs again as a sample of its
                // Label, whose comparison may move it off the transport
                // (#2419), without spending `crawl.retry.max` (ADR 0093; #1145).
                Why::Blocked(_) if transport_refused && scored.resample_release => {
                    Unsuccessful::Released
                }
                // Proxy-tier escalation or rotation re-admits the request on
                // the replacement Session without spending `crawl.retry.max`
                // (ADR 0021; ADR 0093; spec #600).
                Why::Blocked(_) if scored.escalate_retry => Unsuccessful::Released,
                Why::Blocked(cause) => Unsuccessful::Blocked(cause),
                _ if held => Unsuccessful::Failed(kept.with_fix(RETRY_AFTER_FIX)),
                why => failure(kept, &why, retryable),
            }
        }
    };
    let ending = attempt_outcome::Ending::End {
        work_item,
        lease_epoch,
        unsuccessful,
        ended_at: run.identity.point_in_time(),
    };
    queued(on, (leased, lease), (scored, ending), commits).await
}

/// Queues the outcome of `leased`'s attempt under `lease`, ending as
/// `ending` says beside `scored`, in the run state's writer's queue now.
async fn queued(
    (run, file, policy): (&std::sync::Arc<CrawlRun>, &Stored, CrawlPolicy),
    (leased, lease): (Leased, WorkItemLease),
    (scored, ending): (Scored, attempt_outcome::Ending),
    commits: bool,
) -> QueuedOutcome {
    let outcome = Outcome {
        scored: scored.changes,
        chosen: scored.chosen,
        ending,
    };
    let written = file.end(outcome).await;
    QueuedOutcome {
        leased,
        lease,
        run: std::sync::Arc::clone(run),
        policy,
        commits,
        written,
    }
}

impl QueuedOutcome {
    /// Waits for its job's answer, then releases its lease and finishes
    /// what the job committed: a committed attempt's suspected trap links'
    /// Provenance and the files it took out, and the failure an attempt
    /// ended with counted in its Run's outcomes. A job that failed ends
    /// its attempt as one whose outcome was not written, in a job of its
    /// own ([`outcome_lost`]): its work item never stays leased.
    async fn finished(self, stored: &Stored) -> Finished {
        let Self {
            leased,
            lease,
            run,
            policy,
            commits,
            written,
        } = self;
        let written = match written.await {
            Ok(written) => written,
            Err(error) => {
                let cause = error.to_string();
                if commits {
                    // Traced as a commit the run file refused.
                    if let Err(CommitError::RunState(error)) =
                        lease.committed(Err(error.run_file()))
                    {
                        tracing::warn!(%error, run_id = %run.identity.id(), "an attempt's outcome was not committed");
                    }
                } else {
                    tracing::warn!(%error, run_id = %run.identity.id(), "an attempt's outcome was not committed");
                }
                let lost = outcome_lost((&run, stored), policy, &leased, &cause).await;
                lease.release();
                let ((again, changed), keyed) = (lost.answer, Vec::new());
                let commits = lost.commits;
                return Finished {
                    leased,
                    keyed,
                    again,
                    changed,
                    commits,
                };
            }
        };
        let mut finished = Finished {
            leased: leased.clone(),
            keyed: Vec::new(),
            again: Again::Not,
            changed: written.answer.changed,
            commits: written.commits,
        };
        match written.answer.ended {
            attempt_outcome::Ended::Committed(committed) => {
                let committed = lease
                    .committed(Ok(Some(Ok(committed))))
                    .expect("invariant: a commit written is committed");
                lease.release();
                crate::enqueue::links::mark_suspected(
                    &run.trace,
                    &leased.crawl_request.id,
                    &committed.suspected,
                )
                .await;
                goodfetch_engine::key_value_store::forget_files(
                    &run.identity,
                    &run.state,
                    committed.files,
                )
                .await;
                finished.keyed = committed.keyed;
            }
            attempt_outcome::Ended::LeaseLost => {
                let _ = lease.committed(Ok(None));
                lease.release();
            }
            attempt_outcome::Ended::Unsuccessful {
                ended,
                recorded,
                again,
            } => {
                lease.release();
                if ended {
                    if let Some(code) = recorded {
                        record_outcome(&run.identity, &code);
                    }
                    finished.again = again;
                } else {
                    tracing::debug!(run_id = %run.identity.id(), work_item = %leased.crawl_request.id, "an attempt past its lease commits nothing");
                }
            }
            attempt_outcome::Ended::SitemapRead(read) => {
                lease.release();
                match read {
                    Some(keyed) => finished.keyed = keyed,
                    None => {
                        tracing::debug!(run_id = %run.identity.id(), work_item = %leased.crawl_request.id, "a sitemap's fetch past its lease reads nothing");
                    }
                }
            }
        }
        finished
    }
}

/// Ends the attempt of `leased` whose outcome's job failed for `cause`,
/// in a job of its own: retried while `policy` leaves it retries, failed
/// with that cause otherwise, as any attempt that failed. Answers whether
/// it waits again, for a retry, and what the job changed of the crawl's
/// requests by state. When this job fails too, its work item stays leased
/// until the crawl's finish, which gives it back ([`drained`]).
async fn outcome_lost(
    (run, stored): (&CrawlRun, &Stored),
    policy: CrawlPolicy,
    leased: &Leased,
    cause: &str,
) -> Ran<(Again, Changed)> {
    let lost = AttemptFailure::outcome_not_written(cause);
    let (why, retryable) = (lost.why().clone(), lost.retryable);
    let masks = run.keys.secrets().mask().masks().clone();
    let kept = kept_failure(&masks, lost.code, &lost.message, lost.details);
    let unsuccessful = retried_or_failed(policy, leased.tries, kept, &why, retryable);
    let ended = stored
        .end_lost(
            leased.attempt_key().owned(),
            unsuccessful,
            run.identity.point_in_time(),
        )
        .await;
    let Ran {
        answer: (ended, changed),
        commits,
    } = match ended {
        Ok(ran) => ran,
        Err(error) => {
            tracing::warn!(%error, run_id = %run.identity.id(), work_item = %leased.crawl_request.id, "an attempt whose outcome was not committed was not ended: its work item stays leased until the crawl's finish");
            // No job ran: its work item stays leased, out of every read.
            let (answer, commits) = ((Again::Not, Changed::default()), stored.commits());
            return Ran { answer, commits };
        }
    };
    let again = match ended {
        attempt_outcome::Ended::Unsuccessful {
            ended: true,
            recorded,
            again,
        } => {
            if let Some(code) = recorded {
                record_outcome(&run.identity, &code);
            }
            again
        }
        _ => Again::Not,
    };
    let answer = (again, changed);
    Ran { answer, commits }
}

/// The failure of a commit the run file refused with `refusal`, as the
/// Run's state keeps it, with why and whether it is retryable.
fn refused_commit(
    masks: &goodfetch_engine::mask::Masks,
    refusal: &goodfetch_engine::CallError,
) -> (Failure, Why, bool) {
    let refusal = AttemptFailure::entered(
        refusal.code().to_owned(),
        refusal.retryable(),
        refusal.message().to_owned(),
        refusal.details().cloned().unwrap_or_default(),
    );
    let (why, retryable) = (refusal.why().clone(), refusal.retryable);
    let kept = kept_failure(masks, refusal.code, &refusal.message, refusal.details);
    (kept, why, retryable)
}

/// A request the site's preferences refused before its handler ran,
/// skipped with `reason` (ADR 0086).
fn refused(reason: SkipReason) -> Unsuccessful {
    Unsuccessful::Skipped {
        reason,
        message: None,
    }
}

/// Returns the leased work items to pending, without counting them.
async fn release(run: &CrawlRun, stored: &Stored) {
    if let Err(error) = stored.release().await {
        tracing::warn!(%error, run_id = %run.identity.id(), "the crawl's leases were not released");
    }
}
