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
use goodfetch_engine::{CallContext, CallError};
use goodfetch_fetch_tier::{
    AttemptBytes, ConditionalRevisit, ContentTypes, FetchAdmission, FetchTiers, HandOver,
    HopChecks, HttpFrom, HttpTier, KeptResponsesConfig, LocalSource, ReservedSend, RunHandOver,
    RunTier, TierChoice, UntouchedDemand, UntouchedReaders,
};
use goodfetch_frontier::Bounds;
use goodfetch_frontier::lastmod_trust::TrustThresholds;
use goodfetch_frontier::revisit::{self, RevisitRow, SiteHintSwitches, SiteHints, VisitResult};
use goodfetch_protocol::catalog::Setting;
use goodfetch_protocol::egress::EGRESS_LOCAL_ADDRESSES;
use goodfetch_protocol::foxhound::continuous::{
    CRAWL_CONTINUOUS, CRAWL_CONTINUOUS_FORGET_AFTER, CRAWL_CONTINUOUS_MAX_ENTRY_AGE,
    CRAWL_CONTINUOUS_RETENTION, CRAWL_SITEMAP_LASTMOD_TRUST_MIN_CLAIMS,
    CRAWL_SITEMAP_LASTMOD_TRUST_MIN_PRECISION, CRAWL_SITEMAP_LASTMOD_TRUST_WINDOW,
    CRAWL_SITEMAP_NEWS_REVISIT, CRAWL_SITEMAP_READ_LASTMOD, CRAWL_SITEMAP_REVISIT,
    CRAWL_SYNDICATION_DISCOVER, CRAWL_SYNDICATION_REVISIT, LASTMOD_TRUST_DEFAULT_MIN_CLAIMS,
    LASTMOD_TRUST_DEFAULT_MIN_PRECISION, LASTMOD_TRUST_DEFAULT_WINDOW, LastmodHint,
    REVISIT_ADAPTIVE_DEFAULT_RATE_CHANGED, REVISIT_ADAPTIVE_DEFAULT_RATE_UNCHANGED,
    REVISIT_CHANGE_CHECK, REVISIT_GONE_AFTER, REVISIT_ON_ERROR, REVISIT_ON_UNCHANGED,
    REVISIT_POLICY, REVISIT_SITE_HINTS_CACHE_CONTROL, REVISIT_SITE_HINTS_CHANGEFREQ,
    REVISIT_SITE_HINTS_EXPIRES, REVISIT_SITE_HINTS_LASTMOD, REVISIT_SITE_HINTS_PRIORITY,
    REVISIT_SITE_HINTS_RETRY_AFTER, REVISIT_SITE_HINTS_SY_UPDATE_PERIOD, REVISIT_SITE_HINTS_TTL,
    RevisitChangeCheck, RevisitOnUnchanged, RevisitPolicy, SITEMAP_NEWS_DEFAULT_INITIAL_MS,
    SITEMAP_NEWS_DEFAULT_MAX_MS, SITEMAP_NEWS_DEFAULT_MIN_MS,
};
use goodfetch_protocol::foxhound::crawl::{
    ANALYSIS_HELD_SECONDS, CLIENT_GONE, CRAWL_CONTENT_TYPES, CRAWL_KEEP_ALIVE, CrawlRequestHandled,
    HANDLER_LOST, LEASE_LOST, TIMEOUT_HANDLER, WORK_ITEM_QUEUED, WORK_ITEM_RETRIED,
};
use goodfetch_protocol::foxhound::fetch::{
    DEFAULT_KEPT_RESPONSES_MAX_SIZE, FETCH_ENCODING, FETCH_KEPT_RESPONSES_MAX_SIZE,
    FETCH_KEPT_RESPONSES_URLS, FETCH_SAMPLE_COUNT, FETCH_SAMPLE_REFRESH_AFTER, FETCH_TIER_RACE,
    FetchTier, KeptResponseUrl, SampleRefresh,
};
use goodfetch_protocol::foxhound::frontier::{FRONTIER_LEARNING, Seed};
use goodfetch_protocol::foxhound::hook::CrawlHookDeclaration;
use goodfetch_protocol::foxhound::outcomes::{OutcomeKind, SkipReason};
use goodfetch_protocol::foxhound::report::{
    BLOCK_CLASSIFICATION_OFF, CONTINUOUS_NO_SINK, LASTMOD_GENERATED, LEARNING_OFF,
    LOCAL_ADDRESS_ROTATED_WITHIN_BLOCK, PROVENANCE_OFF, RECORDS_OFF, REVISIT_BROWSER_SIGNATURE,
    REVISIT_DOMAIN_BEHIND, TRAP_LINKS_OFF,
};
use goodfetch_protocol::foxhound::session_pool::{ESCALATION_PROXY_KINDS, ServingSession};
use goodfetch_protocol::foxhound::settings::{
    DATASET_RECORDS, FETCH_BLOCK_CLASSIFICATION, PROVENANCE_LOG,
};
use goodfetch_protocol::foxhound::sink::SINKS;
use goodfetch_protocol::governor::WorkKind;
use goodfetch_protocol::page::proxy::{PROXY_KIND, ProxyKind};
use goodfetch_protocol::page::{SITE_PREFERENCES_REFUSED, SessionId};
use goodfetch_protocol::run::{
    EndingError, NothingDone, RUN_BUSY, RUN_STATE_UNAVAILABLE, RunDetails, RunWarning, StopReason,
};
use goodfetch_protocol::settings::page_check::PageCheck;
use goodfetch_protocol::settings::{CLEAN_UP_FOLLOW_LATEST, CONSENT_HANDLING};
use goodfetch_protocol::usage::REQUESTS;
use goodfetch_session_pool::{
    Changes, Effect, Ladder, LadderRung, LocalAddressing, PoolSettings, Rotated, SendsFrom,
    SessionPool,
};
use serde_json::{Map, Value};
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::attempt_outcome::{self, Outcome};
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
    AnalysisAdmission, Ask, Asking, AttemptSessions, Chosen, Drawing, Drawn, DrawnSession, Local,
    Message, Opening, OutcomeWriter, PartitionCommand, PermitAsk, Question, QueuedEnd, Ran,
    RunState, StateError, Stored, Unkeyed, Within,
};
use crate::serving::{self, Crawls, Opened, OpeningGuard, Server};
use crate::tier_choice::{self, AttemptPlan, ForcedWallTest, Sampling, TierChoices, Unit};
use crate::tier_race::Raced;
use crate::work_items::{self, Again, AttemptKey, Changed, Failure, Leased, Unsuccessful};
use goodfetch_protocol::foxhound::progress::{HELD_DOMAINS, InFlightPhase, InFlightRequest};

mod attempt;
pub use attempt::count_hook_wire_message;
pub(crate) use attempt::{
    hook_raised_failure, invalid_hook_change_failure, status_failure, unexpected_ending_failure,
    validate_before_request_headers,
};
mod document_answer;
mod failure;
mod merged;

pub(crate) use failure::AttemptFailure;
use failure::{RETRY_AFTER_FIX, Why, kept_failure, retried_or_failed};
mod pages;
mod politeness;
mod watch;
mod websub;

pub(crate) use attempt::run_hand_over;
use attempt::{
    Answer, Attempt, Escalating, Handling, Lessons, Tiering, TransportSession, effect,
    handler_lease, leased_count,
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

/// Compiles `fetch.kept_responses.*` for the Run and each declared Label once
/// at crawl start (ADRs 0110 and 0140).
fn kept_responses_for_run(
    settings: &Resolved,
    labels: &labels::Declared,
) -> (KeptResponsesConfig, BTreeMap<String, KeptResponsesConfig>) {
    let run_urls: Vec<KeptResponseUrl> = settings
        .effective(&FETCH_KEPT_RESPONSES_URLS)
        .and_then(|effective| effective.value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| serde_json::from_value(item.clone()).ok())
                .collect()
        })
        .unwrap_or_default();
    let run_max_size = settings
        .effective(&FETCH_KEPT_RESPONSES_MAX_SIZE)
        .and_then(|effective| effective.value.as_u64())
        .unwrap_or(DEFAULT_KEPT_RESPONSES_MAX_SIZE);
    labels
        .compile_kept_responses(&run_urls, run_max_size)
        .unwrap_or_else(|_| {
            (
                KeptResponsesConfig::compile(&[], run_max_size)
                    .expect("invariant: empty kept responses config compiles"),
                BTreeMap::new(),
            )
        })
}

/// Builds the Run's shared HTTP tier on `interface`, returning `Err` with the
/// built error when the tier cannot start.
async fn build_http_tier(
    tiers: &FetchTiers,
    run: &CrawlRun,
    context: &CallContext,
    settings: &Resolved,
    interface: Option<&String>,
) -> Result<HttpTier, goodfetch_fetch_tier::BuiltError> {
    let local =
        run_source(settings, interface).map_err(goodfetch_fetch_tier::BuiltError::Unavailable)?;
    run.build_http_tier(tiers, context, settings, local).await
}

async fn open_http_tier(
    tiers: &FetchTiers,
    run: &CrawlRun,
    context: &CallContext,
    settings: &Resolved,
    interface: Option<&String>,
    crawls: &Crawls,
) -> Option<HttpTier> {
    match build_http_tier(tiers, run, context, settings, interface).await {
        Ok(http) => Some(http),
        // Every request may take the `http` tier, forced or by the engine's
        // choice: the Run cannot go on.
        Err(error) => {
            run.end(built_failed(run.identity(), error)).await;
            crawls.close(run.identity().id()).await;
            None
        }
    }
}

pub(crate) struct DriveArgs {
    pub(crate) run: std::sync::Arc<CrawlRun>,
    pub(crate) context: CallContext,
    pub(crate) arrivals: Opened,
    pub(crate) crawls: Crawls,
    pub(crate) settings: RunSettings,
    pub(crate) tiers: FetchTiers,
    pub(crate) labels: labels::Declared,
    pub(crate) choices: TierChoices,
    pub(crate) code_free: Option<CodeFree>,
    pub(crate) hooks: Vec<CrawlHookDeclaration>,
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
pub(crate) async fn drive(mut args: DriveArgs) {
    let resolved = args.settings.resolved();
    // Each stage's chain is built once, as the Run opens (ADR 0104, ADR 0140).
    let hooks = std::sync::Arc::new(Hooks::of(
        args.hooks,
        resolved,
        args.labels.hook_timeouts(),
        args.run.identity().metrics().counted_work(),
    ));
    let mut servers = vec![Serving {
        context: args.context,
        left: None,
        in_flight: 0,
        gone: false,
    }];
    // Its pages' formats find their Filter lists loaded, or loading, at
    // its first document (#2688); a code-free crawl that reads no format
    // never loads them for its pages (#2573). A program's handler may read
    // any format of any page.
    if args.code_free.as_ref().is_none_or(CodeFree::reads_formats) {
        args.run.prepare_served_formats(&args.tiers);
    }
    // One HTTP tier for the Run, so its hops share connections (#763); the
    // navigation gate fetches robots.txt on it too, from the first
    // Session's local addresses under `egress.local_addresses` (ADR 0044).
    let interface = local_interface(resolved);
    let Some(http) = open_http_tier(
        &args.tiers,
        &args.run,
        &servers[0].context,
        resolved,
        interface.as_ref(),
        &args.crawls,
    )
    .await
    else {
        return;
    };
    let untouched = Untouched::of(&args.run, &args.labels, args.code_free.as_ref());
    let wall_test = forced_wall_test(resolved, &args.tiers, &args.run, &servers[0].context).await;
    let (run_kept_responses, label_kept_responses) = kept_responses_for_run(resolved, &args.labels);
    let fetching = Fetching {
        tiers: &args.tiers,
        http: Some(&http),
        interface,
        labels: std::sync::Arc::new(args.labels),
        run_tier: FetchTiers::run_tier(resolved),
        http_from: HttpFrom::of_run(resolved),
        wall_test,
        run_encoding: resolved
            .get::<Option<&str>>(&FETCH_ENCODING)
            .map(str::to_owned),
        // Its shape was checked when the crawl started.
        run_content_types: ContentTypes::of(resolved.value(&CRAWL_CONTENT_TYPES))
            .unwrap_or_default(),
        races: resolved.get(&FETCH_TIER_RACE),
        light: FetchTiers::light_allowed(resolved),
        in_flight: std::sync::Arc::new(crate::sync::AsyncMutex::owned(
            InFlight::default(),
            args.run.identity().owner().state_owner(),
        )),
        untouched,
        code_free: args.code_free.map(std::sync::Arc::new),
        hooks,
        asking: args.arrivals.asking.clone(),
        continuous: resolved.get(&CRAWL_CONTINUOUS),
        run_change_check: RevisitChangeCheck::read(resolved.value(&REVISIT_CHANGE_CHECK))
            .unwrap_or_default(),
        run_on_unchanged: RevisitOnUnchanged::read(resolved.value(&REVISIT_ON_UNCHANGED))
            .unwrap_or_default(),
        run_gone_after: parse_gone_after(resolved),
        browser_signature_warned: std::sync::OnceLock::new(),
        sitemap: std::sync::Arc::new(SitemapReadConfig::of(resolved)),
        run_kept_responses,
        label_kept_responses,
    };
    let handing = prepare_delivery_run(&args.run, resolved, &args.arrivals, &fetching).await;
    let choices = args.choices.sampled_as(sampling(resolved));
    let sweep = SweepRun {
        tiers: args.tiers.clone(),
        run_id: args.run.identity().id().clone(),
    };
    Box::pin(deliver(DeliverArgs {
        run: &args.run,
        servers: &mut servers,
        arrivals: &mut args.arrivals,
        settings: &args.settings,
        choices,
        fetching: &fetching,
        handing: &handing,
    }))
    .await;
    drop(sweep);
    args.crawls.close(args.run.identity().id()).await;
}

/// Prepares per-Run indexes, warnings, invariants, and shared hand-over state
/// once before entering the delivery loop.
async fn prepare_delivery_run(
    run: &std::sync::Arc<CrawlRun>,
    resolved: &Resolved,
    arrivals: &Opened,
    fetching: &Fetching<'_>,
) -> std::sync::Arc<RunHandOver> {
    warm_search_index(run).await;
    warn_all_switched_off(run, resolved, &fetching.labels).await;
    arrivals
        .invariants
        .prepare((run.identity(), run.state()), &work_items::SITEMAP_READ)
        .await;
    // What every attempt hands over alike, built once (ADR 0138), with
    // how its redirect hops ask the loop (ADR 0142).
    let hops: std::sync::Arc<dyn HopChecks> = std::sync::Arc::new(arrivals.asking.clone());
    run_hand_over(run, resolved, fetching.http, &arrivals.egress, hops).await
}

/// Pre-warms `record_search`'s lazy FTS5 merge statements on `run`'s writer
/// connections before delivery starts (ADRs 0138 and 0140, `F2.prepares`).
async fn warm_search_index(run: &CrawlRun) {
    if serving::keeps_records(run.identity())
        && serving::indexes_records(run.identity())
        && let Err(error) = run
            .state()
            .warm_writers(goodfetch_dataset::warm_search_index)
            .await
    {
        tracing::warn!(
            %error,
            run_id = %run.identity().id(),
            "the crawl's full-text search index statements were not prepared as it started"
        );
    }
}

/// Drops any remaining [`FetchTiers`] table entries for a crawl Run when its
/// driver exits or cancels abruptly.
struct SweepRun {
    tiers: FetchTiers,
    run_id: goodfetch_protocol::run::RunId,
}

impl Drop for SweepRun {
    fn drop(&mut self) {
        self.tiers.sweep_run(&self.run_id);
    }
}

/// How forced non-browser tiers run their one-shot consent wall probe for
/// this Run, decided once at startup without downloading a browser (ADR 0048;
/// issue 1638).
async fn forced_wall_test(
    settings: &Resolved,
    tiers: &FetchTiers,
    run: &CrawlRun,
    context: &CallContext,
) -> ForcedWallTest {
    if settings.get::<&str>(&CONSENT_HANDLING) == "off" {
        ForcedWallTest::Off
    } else if run.browser_available(tiers, context).await {
        ForcedWallTest::Probe
    } else {
        ForcedWallTest::NoBrowser
    }
}

/// Records the tier-choice update for a settled `attempt` (sample
/// classification, forced wall-probe outcome, or invalidation on transport
/// refusal / declared-total mismatch) for the attempt's outcome batch.
fn tier_choice_update(
    run: &CrawlRun,
    state: &mut RunState,
    attempt: &mut Attempt,
) -> Option<(String, String, Unit)> {
    let was_sample = attempt.sampled.is_some() || attempt.forced.is_some();
    let mut chosen = attempt
        .sampled
        .take()
        .map(|(sampled, weighed, blocking_off)| {
            let unit = state.classify(&sampled, weighed, blocking_off, wall_ms(run.identity()));
            (sampled.label, sampled.domain_key, unit)
        })
        .or_else(|| {
            attempt.forced.take().map(|(sample, outcome)| {
                let unit = state.record_forced(&sample.label, &sample.domain_key, outcome);
                (sample.label, sample.domain_key, unit)
            })
        });
    let total_mismatch = !was_sample
        && matches!(
            &attempt.answer,
            Answer::Handled(CrawlRequestHandled {
                skipped: None,
                expected_records: Some(expected),
            }) if u64::try_from(attempt.lease.staged_record_count()) != Ok(*expected)
        );
    if attempt.refused || total_mismatch {
        let (label, domain_key) = (
            &attempt.leased.crawl_request.label,
            &attempt.leased.waiting.key,
        );
        chosen = state
            .invalidate(label, domain_key)
            .map(|unit| (label.clone(), domain_key.clone(), unit));
    }
    chosen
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
    if let Err(error) = run.warnings().warn_once_deferred(warning).await {
        tracing::warn!(%error, run_id = %run.identity().id(), code, "the warning of a feature switched off was not kept");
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
        run.identity().settings().map(RunSettings::resolved),
        &TIMEOUT_HANDLER,
    );
    Leases::new(
        run.identity().clock(),
        run.identity().id().as_str(),
        run.state().epoch(),
    )
    .handled_under(handler_timeout)
    .staging_in(arrivals.staging.clone())
    .checking_against(arrivals.datasets.clone())
    .counting_on(run.identity().metrics().counted_work().clone())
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
    /// Whether this Run is a Continuous crawl (`crawl.continuous.enabled`, ADR 0139).
    continuous: bool,
    /// Whether `crawl.continuous.forget_after` is configured so committed
    /// Continuous pages stamp `visited.last_seen_at` (ADR 0139).
    forget_after_enabled: bool,
    /// Whether this Run adopts newly published Clean-up rules versions at
    /// Safe points (`clean_up.follow_latest`, on in a Continuous crawl and
    /// off elsewhere, ADRs 0047 and 0139).
    follow_latest: bool,
    /// Run-level `revisit.policy` fallback for Labels that set none.
    run_revisit_policy: RevisitPolicy,
    /// Run-level `revisit.on_error` fallback in ms for Labels that set none.
    run_revisit_on_error: u64,
    /// Run-level `revisit.site_hints.*` fallback switches for Labels that set none.
    run_site_hints: SiteHintSwitches,
}

/// Reads `revisit.gone_after` from `resolved`, defaulting to 1.
fn parse_gone_after(resolved: &Resolved) -> u32 {
    resolved
        .value(&REVISIT_GONE_AFTER)
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v >= 1)
        .unwrap_or(1)
}

/// Feed-level refresh hint switches (`revisit.site_hints.{ttl,sy_update_period}`).
#[derive(Clone, Copy)]
struct FeedHintSwitches {
    ttl: bool,
    sy_update_period: bool,
}

/// Run-level sitemap and syndication date, standing revisit, and hint settings (ADR 0139).
struct SitemapReadConfig {
    read_lastmod: bool,
    changefreq: bool,
    priority: bool,
    feed_hints: FeedHintSwitches,
    lastmod_hint: LastmodHint,
    lastmod_trust: TrustThresholds,
    revisit: RevisitPolicy,
    news_revisit: RevisitPolicy,
    syndication_revisit: RevisitPolicy,
    max_entry_age: Option<u64>,
}

impl SitemapReadConfig {
    fn of(resolved: &Resolved) -> Self {
        let lastmod_hint = resolved
            .value(&REVISIT_SITE_HINTS_LASTMOD)
            .as_str()
            .map_or(LastmodHint::Learned, LastmodHint::from_setting);
        let min_claims = resolved
            .value(&CRAWL_SITEMAP_LASTMOD_TRUST_MIN_CLAIMS)
            .as_u64()
            .unwrap_or(LASTMOD_TRUST_DEFAULT_MIN_CLAIMS);
        let min_precision = resolved
            .value(&CRAWL_SITEMAP_LASTMOD_TRUST_MIN_PRECISION)
            .as_f64()
            .unwrap_or(LASTMOD_TRUST_DEFAULT_MIN_PRECISION);
        let window = resolved
            .value(&CRAWL_SITEMAP_LASTMOD_TRUST_WINDOW)
            .as_u64()
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(usize::try_from(LASTMOD_TRUST_DEFAULT_WINDOW).unwrap_or(20));
        Self {
            read_lastmod: resolved.get(&CRAWL_SITEMAP_READ_LASTMOD),
            changefreq: resolved.get(&REVISIT_SITE_HINTS_CHANGEFREQ),
            priority: resolved.get(&REVISIT_SITE_HINTS_PRIORITY),
            feed_hints: FeedHintSwitches {
                ttl: resolved.get(&REVISIT_SITE_HINTS_TTL),
                sy_update_period: resolved.get(&REVISIT_SITE_HINTS_SY_UPDATE_PERIOD),
            },
            lastmod_hint,
            lastmod_trust: TrustThresholds {
                min_claims,
                min_precision,
                window,
            },
            revisit: RevisitPolicy::read(resolved.value(&CRAWL_SITEMAP_REVISIT))
                .unwrap_or_else(|_| RevisitPolicy::default_adaptive()),
            news_revisit: RevisitPolicy::read(resolved.value(&CRAWL_SITEMAP_NEWS_REVISIT))
                .unwrap_or(RevisitPolicy::Adaptive {
                    initial: SITEMAP_NEWS_DEFAULT_INITIAL_MS,
                    min: SITEMAP_NEWS_DEFAULT_MIN_MS,
                    max: SITEMAP_NEWS_DEFAULT_MAX_MS,
                    rate_changed: REVISIT_ADAPTIVE_DEFAULT_RATE_CHANGED,
                    rate_unchanged: REVISIT_ADAPTIVE_DEFAULT_RATE_UNCHANGED,
                }),
            syndication_revisit: RevisitPolicy::read(resolved.value(&CRAWL_SYNDICATION_REVISIT))
                .unwrap_or_else(|_| RevisitPolicy::default_entry_rate()),
            max_entry_age: resolved
                .get::<Option<Duration>>(&CRAWL_CONTINUOUS_MAX_ENTRY_AGE)
                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
        }
    }
}

impl Read {
    /// What `resolved` gives the loop.
    fn of(resolved: &Resolved) -> Self {
        let continuous: bool = resolved.get(&CRAWL_CONTINUOUS);
        let follow_latest = resolved
            .get::<Option<bool>>(&CLEAN_UP_FOLLOW_LATEST)
            .unwrap_or(continuous);
        Self {
            policy: CrawlPolicy::of(resolved),
            pool: PoolSettings::of(resolved),
            longest_wait: goodfetch_frontier::longest_wait(resolved),
            continuous,
            forget_after_enabled: continuous
                && resolved
                    .get::<Option<Duration>>(&CRAWL_CONTINUOUS_FORGET_AFTER)
                    .is_some(),
            follow_latest,
            run_revisit_policy: RevisitPolicy::read(resolved.value(&REVISIT_POLICY))
                .unwrap_or_else(|_| RevisitPolicy::default_adaptive()),
            run_revisit_on_error: resolved
                .value(&REVISIT_ON_ERROR)
                .as_u64()
                .filter(|&ms| ms >= 1)
                .unwrap_or(7_200_000),
            run_site_hints: SiteHintSwitches {
                cache_control: resolved.get(&REVISIT_SITE_HINTS_CACHE_CONTROL),
                expires: resolved.get(&REVISIT_SITE_HINTS_EXPIRES),
                retry_after: resolved.get(&REVISIT_SITE_HINTS_RETRY_AFTER),
            },
        }
    }

    /// Applies any Operator policy caps tightened in `resolved` downward-only
    /// without widening any bound this crawl already holds (ADR 0031).
    fn tighten_from(&mut self, resolved: &Resolved) {
        self.policy.tighten_from(resolved);
        self.pool.tighten_from(resolved);
        if let (Some(current), Some(next)) = (
            self.longest_wait,
            goodfetch_frontier::longest_wait(resolved),
        ) {
            self.longest_wait = Some(current.min(next));
        }
    }
}

/// Refreshes `read`, `admission`, and `wakes` from the engine's settings
/// snapshot when its read counter advanced, applying only tightened Operator
/// policy caps downward-only and reading no file (ADRs 0031 and 0140).
async fn refresh_tightened_caps(
    settings: &RunSettings,
    seen_snapshot: &mut u64,
    effective_resolved: &mut std::borrow::Cow<'_, Resolved>,
    read: &mut Read,
    admission: &mut Admission,
    wakes: &mut Option<goodfetch_engine::admission::Wakes>,
) {
    let current = settings.snapshot_read();
    if current == *seen_snapshot {
        return;
    }
    *seen_snapshot = current;
    if let Some(tightened) = settings.apply_snapshot_caps(effective_resolved.as_ref()) {
        read.tighten_from(&tightened);
        admission.apply_tightened_caps(&tightened).await;
        if wakes.is_none() {
            *wakes = admission.wakes();
        }
        *effective_resolved = std::borrow::Cow::Owned(tightened);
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
                Ok(()) => match state.export_and_remove_domains(drain.domains.clone()).await {
                    Ok((snapshots, tally)) => {
                        // Keep `drain.domains` fenced in `admission` and retained
                        // in `state.kept` until `commit_drained_domain` runs
                        // post-ack (or `rollback_drained_domains` unfences them
                        // on a surviving source after failure, #4475).
                        state.replace_tally(tally);
                        show_counted(run, state, in_flight, []).await;
                        Ok(snapshots)
                    }
                    Err(error) => {
                        tracing::error!(
                            %error,
                            run_id = %run.identity().id(),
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
                        run_id = %run.identity().id(),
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
/// Governor memory-pressure watch receiver threaded through the delivery loop
/// and its idle waits so transitions between `deliver` and `waited` are never
/// missed or observed redundantly.
type PressureWatch = tokio::sync::watch::Receiver<(
    goodfetch_protocol::governor::GovernorLevel,
    Option<goodfetch_protocol::governor::PressureSource>,
)>;

struct DeliveryState<'a> {
    admission: &'a mut Admission,
    state: &'a mut RunState,
    handoffs: &'a mut PartitionHandoffs,
}

struct ContinuousHandles<'a> {
    maintenance: Option<&'a ContinuousMaintenance>,
    websub: Option<&'a mut websub::WebSubManager>,
    pressure: &'a mut PressureWatch,
}

struct IdledArgs<'a> {
    run: &'a CrawlRun,
    resolved: &'a Resolved,
    delivery: DeliveryState<'a>,
    servers: &'a mut Vec<Serving>,
    arrivals: &'a mut Opened,
    in_flight: &'a SharedInFlight,
    continuous: ContinuousHandles<'a>,
    halt: Option<Halt>,
    starved: bool,
}

/// Run, waits for a Connection while none serves, and otherwise asks the
/// work items whether to admit more, wait, or drain the Run.
async fn idled(args: IdledArgs<'_>) -> Idled {
    let IdledArgs {
        run,
        resolved,
        delivery:
            DeliveryState {
                admission,
                state,
                handoffs,
            },
        servers,
        arrivals,
        in_flight,
        continuous:
            ContinuousHandles {
                maintenance,
                mut websub,
                pressure,
            },
        halt,
        starved,
    } = args;
    handoffs
        .resolve_ready_drains(run, admission, state, in_flight)
        .await;
    match halt {
        Some(Halt::Stop(reason)) => {
            end(run, admission, Ending::Stopped(reason)).await;
            return Idled::Ended;
        }
        Some(Halt::SinkFailed(reason)) => {
            end(run, admission, failed(run.identity(), &reason)).await;
            return Idled::Ended;
        }
        None => {}
    }
    let again = |waited| match waited {
        Waited::Ended => Idled::Ended,
        Waited::Stop(reason) => Idled::Again(Some(Halt::Stop(reason))),
        Waited::SinkFailed(reason) => Idled::Again(Some(Halt::SinkFailed(reason))),
        Waited::Again => Idled::Again(None),
    };
    if !servers.iter_mut().any(Serving::serves) {
        return again(
            waited(WaitedArgs {
                run,
                delivery: DeliveryState {
                    admission,
                    state,
                    handoffs,
                },
                servers,
                arrivals,
                in_flight,
                websub: websub.as_deref_mut(),
                pressure,
                until_finish: false,
                wake_at: None,
            })
            .await,
        );
    }
    if handoffs.is_busy() {
        return Idled::Waits;
    }
    let continuous: bool = resolved.get(&CRAWL_CONTINUOUS);
    match when_idle(run, admission, state, continuous).await {
        Ok(Idle::Admit) if !starved => Idled::Again(None),
        Ok(Idle::Admit | Idle::Wait) => Idled::Waits,
        Ok(Idle::Done) => again(
            drained(DrainedArgs {
                run,
                resolved,
                delivery: DeliveryState {
                    admission,
                    state,
                    handoffs,
                },
                servers,
                arrivals,
                in_flight,
                continuous: ContinuousHandles {
                    maintenance,
                    websub,
                    pressure,
                },
            })
            .await,
        ),
        Err(error) => {
            tracing::error!(%error, run_id = %run.identity().id(), "the crawl's work items could not be read");
            end(run, admission, failed(run.identity(), &error)).await;
            Idled::Ended
        }
    }
}

/// The delivery's loop, which returns once the Run ended or stopped, each
/// attempt it starts handing over `handing` with its own part. It owns the
/// crawl's Run state, which starts from the Session pool the run file
/// holds and from `choices`, and answers what every other task asks of it
/// Current wall-clock time of `run` in milliseconds since the Unix epoch.
fn now_ms_of(run: &CrawlRun) -> u64 {
    run.identity()
        .point_in_time()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Periodic retention and identity-forgetting state for a Continuous crawl
/// (ADR 0139).
struct ContinuousMaintenance {
    has_sinks: bool,
    retention: Duration,
    forget_after_ms: Option<u64>,
    shortest_ms: u64,
    sweep_interval_ms: u64,
    last_sweep_ms: u64,
}

impl ContinuousMaintenance {
    fn of(run: &CrawlRun, resolved: &Resolved) -> Option<Self> {
        let has_sinks = !resolved
            .value(&SINKS)
            .as_object()
            .is_none_or(serde_json::Map::is_empty);
        let retention: Duration = resolved.get(&CRAWL_CONTINUOUS_RETENTION);
        let forget_after_ms = resolved
            .get::<Option<Duration>>(&CRAWL_CONTINUOUS_FORGET_AFTER)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        if !has_sinks && forget_after_ms.is_none() {
            return None;
        }
        let retention_ms = u64::try_from(retention.as_millis()).unwrap_or(u64::MAX);
        let shortest = match (has_sinks, forget_after_ms) {
            (true, Some(f)) => retention_ms.min(f),
            (true, None) => retention_ms,
            (false, Some(f)) => f,
            (false, None) => unreachable!(),
        };
        let sweep_interval_ms = shortest.clamp(100, 60_000);
        Some(Self {
            has_sinks,
            retention,
            forget_after_ms,
            shortest_ms: shortest,
            sweep_interval_ms,
            last_sweep_ms: now_ms_of(run),
        })
    }

    const fn next_idle_sweep_at_ms(&self) -> u64 {
        self.last_sweep_ms
            .saturating_add(if self.shortest_ms < 100 {
                100
            } else {
                self.shortest_ms
            })
    }

    async fn prepare(&self, run: &CrawlRun) {
        if self.forget_after_ms.is_some() {
            ensure_forget_indexes_logged(run.state(), run.identity().id()).await;
        }
    }

    async fn maybe_run(&mut self, run: &CrawlRun, state: &mut RunState) {
        let now = run.identity().point_in_time();
        let now_ms = now
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        if now_ms.saturating_sub(self.last_sweep_ms) < self.sweep_interval_ms {
            return;
        }
        self.last_sweep_ms = now_ms;
        if self.has_sinks
            && let Some(cutoff) = now.checked_sub(self.retention)
        {
            prune_acknowledged_logged(run.state(), run.identity().id(), cutoff).await;
        }
        if let Some(forget_ms) = self.forget_after_ms {
            forget_stale_identities(run, state, forget_ms).await;
        }
    }
}

async fn ensure_forget_indexes_logged(
    run_state: &goodfetch_engine::run_state::RunState,
    run_id: &goodfetch_protocol::run::RunId,
) {
    if let Err(error) = run_state
        .write(|connection| {
            goodfetch_frontier::VisitedStore::new(connection).ensure_forget_indexes()
        })
        .await
    {
        tracing::warn!(
            %error,
            run_id = %run_id,
            "failed to create visited-identity forget indexes"
        );
    }
}

async fn prune_acknowledged_logged(
    run_state: &goodfetch_engine::run_state::RunState,
    run_id: &goodfetch_protocol::run::RunId,
    cutoff: SystemTime,
) {
    if let Err(error) = run_state
        .write(move |connection| goodfetch_dataset::prune_acknowledged(connection, cutoff))
        .await
    {
        tracing::warn!(
            %error,
            run_id = %run_id,
            "failed to prune acknowledged dataset records"
        );
    }
}

async fn stamp_unseen_logged(
    run_state: &goodfetch_engine::run_state::RunState,
    run_id: &goodfetch_protocol::run::RunId,
    now_ms: u64,
    phase: &'static str,
) {
    if let Err(error) = run_state
        .write(move |connection| {
            goodfetch_frontier::VisitedStore::new(connection).stamp_unseen(now_ms)
        })
        .await
    {
        tracing::warn!(
            %error,
            run_id = %run_id,
            phase,
            "failed to stamp unseen visited identities"
        );
    }
}

/// Stamps unseen visited identities on `run`'s state, logging a structured
/// warning if the persistence write fails (ADR 0139).
async fn stamp_unseen_visits(run: &CrawlRun, phase: &'static str) {
    stamp_unseen_logged(run.state(), run.identity().id(), now_ms_of(run), phase).await;
}

/// Stamps unseen visited identities and forgets any not seen within
/// `forget_after_ms`, evicting them from in-memory caches as well (ADR 0139).
async fn forget_stale_identities(run: &CrawlRun, state: &mut RunState, forget_after_ms: u64) {
    let now_ms = now_ms_of(run);
    let cutoff_ms = now_ms.saturating_sub(forget_after_ms);
    let forgotten = match run
        .state()
        .write(move |connection| {
            let store = goodfetch_frontier::VisitedStore::new(connection);
            store.stamp_unseen(now_ms)?;
            store.forget_stale(cutoff_ms)
        })
        .await
    {
        Ok(forgotten) => forgotten,
        Err(error) => {
            tracing::warn!(
                %error,
                run_id = %run.identity().id(),
                "failed to forget stale visited identities"
            );
            return;
        }
    };
    if !forgotten.is_empty() {
        let (identities, work_items): (Vec<String>, Vec<String>) = forgotten.into_iter().unzip();
        state.forget_unwritten_visits(&identities);
        state.forget_revisits(&work_items);
    }
}

/// Starts Continuous-crawl housekeeping: emits `continuous_no_sink` when no
/// Sink is configured, builds the periodic maintenance state if needed, and
/// initializes the `WebSub` manager (emitting `websub_listener_unavailable` in
/// `auto` mode when no public listener address is configured).
async fn start_continuous(
    run: &CrawlRun,
    continuous: bool,
    resolved: &Resolved,
    websub_registry: std::sync::Arc<goodfetch_engine::websub::WebSubRegistry>,
) -> (
    Option<ContinuousMaintenance>,
    Option<Box<websub::WebSubManager>>,
) {
    if !continuous {
        return (None, None);
    }
    warn_continuous_no_sink(run, resolved).await;
    let websub = websub::WebSubManager::of(continuous, resolved, websub_registry);
    if let Some(ws) = &websub {
        ws.warn_if_auto_without_listener(run).await;
    }
    let maintenance = ContinuousMaintenance::of(run, resolved);
    if let Some(maint) = &maintenance {
        maint.prepare(run).await;
    }
    (maintenance, websub)
}

/// Emits `continuous_no_sink` once when a Continuous crawl has no Sink configured
/// (ADR 0139).
async fn warn_continuous_no_sink(run: &CrawlRun, resolved: &Resolved) {
    if !resolved
        .value(&SINKS)
        .as_object()
        .is_none_or(serde_json::Map::is_empty)
    {
        return;
    }
    if let Err(error) = run
        .warnings()
        .warn_once_deferred(RunWarning {
            code: CONTINUOUS_NO_SINK.to_owned(),
            message: "This Continuous crawl has no Sink configured, so committed Records are kept in the run file and it will keep growing until a Sink acknowledges them or the Run ends.".to_owned(),
            sessions: Vec::new(),
            folder: None,
        })
        .await
    {
        tracing::warn!(%error, run_id = %run.identity().id(), "the crawl's continuous_no_sink warning could not be recorded");
    }
}

/// Enqueues due revisits (or drops queued revisits after `run.finish()`).
/// Returns `false` if reading due revisits failed and the Run ended.
async fn advance_revisits(
    run: &CrawlRun,
    read: &Read,
    stopping: bool,
    admission: &mut Admission,
    state: &mut RunState,
) -> bool {
    if !read.continuous {
        return true;
    }
    if run.is_let_finish() {
        state.drop_unleased_revisits();
    } else if !stopping && let Err(error) = enqueue_due_revisits(run, admission, state).await {
        tracing::error!(%error, run_id = %run.identity().id(), "the crawl's due revisits could not be read");
        end(run, admission, failed(run.identity(), &error)).await;
        return false;
    }
    true
}

/// Earliest wakeup instant across Politeness readiness and in-memory revisits.
fn next_wake_at(
    run: &CrawlRun,
    read: &Read,
    admission: &Admission,
    state: &RunState,
    can_lease: bool,
) -> Option<tokio::time::Instant> {
    if !can_lease {
        return None;
    }
    let now_instant = run.identity().clock().now();
    let admission_wake = admission.ready_at(now_instant);
    let revisit_wake = (read.continuous && !run.is_let_finish())
        .then(|| {
            state
                .next_revisit_due_in_memory()
                .map(|due_ms| due_instant(run, now_instant, due_ms))
        })
        .flatten();
    match (admission_wake, revisit_wake) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

struct PrepareAndLeaseArgs<'a> {
    run: &'a std::sync::Arc<CrawlRun>,
    read: &'a Read,
    run_leases: &'a Leases,
    admission: &'a mut Admission,
    state: &'a mut RunState,
    servers: &'a mut [Serving],
    pages: &'a mut Pages,
    fetching: &'a Fetching<'a>,
    handing: &'a std::sync::Arc<RunHandOver>,
    stopping: bool,
    settling_empty: bool,
}

/// Runs the start-of-turn Safe-point Clean-up rules refresh (under
/// `clean_up.follow_latest`), enqueues due revisits, and leases pending work
/// items to connected servers. Returns `false` if the Run failed and ended.
async fn prepare_and_lease(args: PrepareAndLeaseArgs<'_>) -> bool {
    let PrepareAndLeaseArgs {
        run,
        read,
        run_leases,
        admission,
        state,
        servers,
        pages,
        fetching,
        handing,
        stopping,
        settling_empty,
    } = args;
    let at_safe_point = !stopping && pages.idle() && settling_empty && state.undrawn() == 0;
    if read.follow_latest
        && at_safe_point
        && let Some(switched) = run.refresh_clean_up_rules().await
    {
        run_leases.set_clean_up_rules(Some(switched.to_version));
    }
    if !advance_revisits(run, read, stopping, admission, state).await {
        return false;
    }
    if !stopping
        && let Err(error) = lease_to_servers(
            run,
            run_leases,
            read.policy,
            Pooled::of(state, read.pool, fetching, handing),
            admission,
            servers,
            pages,
        )
        .await
    {
        tracing::error!(%error, run_id = %run.identity().id(), "the crawl's work items could not be leased");
        end(run, admission, failed(run.identity(), &error)).await;
        return false;
    }
    true
}

struct DeliverArgs<'a> {
    run: &'a std::sync::Arc<CrawlRun>,
    servers: &'a mut Vec<Serving>,
    arrivals: &'a mut Opened,
    settings: &'a RunSettings,
    choices: TierChoices,
    fetching: &'a Fetching<'a>,
    handing: &'a std::sync::Arc<RunHandOver>,
}

/// (ADR 0142).
#[expect(
    clippy::too_many_lines,
    reason = "central select! loop coordinating delivery, politeness, settlements, revisits, and WebSub"
)]
async fn deliver(args: DeliverArgs<'_>) {
    let DeliverArgs {
        run,
        servers,
        arrivals,
        settings,
        choices,
        fetching,
        handing,
    } = args;
    let Some((mut admission, mut state)) =
        opened(run, settings, choices, arrivals, &fetching.labels).await
    else {
        return;
    };
    state.configure_analysis_budget(handing.pending_bytes.clone());
    let held_seconds = run.identity().metrics().f64_counter(&ANALYSIS_HELD_SECONDS);
    let mut held_since: Option<Instant> = None;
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
        run.identity()
            .stop_reason()
            .map(Halt::Stop)
            .or_else(|| run.sink_failure_reason().map(Halt::SinkFailed)),
    );
    show_counted(run, &state, in_flight, []).await;
    let run_leases = leases_of(run, arrivals, &admission);
    let mut wakes = admission.wakes();
    let mut queued = run.identity().metrics().level(&WORK_ITEM_QUEUED);
    let lessons = Lessons::of(run.identity(), state.frontier());
    let mut pages = Pages::new(run, in_flight, lessons);
    let (taught, mut settling) = (state.taught(), Settlements::new());
    // Opened with the Run's resolved settings; tightened Operator policy caps
    // reach the loop through the engine's settings snapshot with zero file
    // reads per admission (ADRs 0031 and 0140). Initialize `seen_snapshot` from
    // the snapshot read the Run opened under so caps written between
    // `Settings::open` and loop entry are never skipped.
    let mut seen_snapshot = settings.opened_snapshot_read();
    let mut effective_resolved = std::borrow::Cow::Borrowed(settings.resolved());
    let mut read = Read::of(&effective_resolved);
    let websub_registry = std::sync::Arc::clone(servers[0].context.engine().websub());
    let (mut maintenance, mut websub) = start_continuous(
        run,
        read.continuous,
        effective_resolved.as_ref(),
        websub_registry,
    )
    .await;
    let mut pressure = run.governor().share().sample_pressure();
    {
        let (level, source) = *pressure.borrow_and_update();
        if is_memory_pressure(level, source) {
            apply_memory_pressure(run, &mut state, true).await;
        }
    }
    loop {
        refresh_tightened_caps(
            settings,
            &mut seen_snapshot,
            &mut effective_resolved,
            &mut read,
            &mut admission,
            &mut wakes,
        )
        .await;
        if let Some(maint) = &mut maintenance {
            maint.maybe_run(run, &mut state).await;
        }
        if let Some(ws) = &mut websub {
            let http = fetching.http.cloned().map(std::sync::Arc::new);
            ws.renew_expiring(run, http.as_ref(), now_ms_of(run)).await;
        }
        if !prepare_and_lease(PrepareAndLeaseArgs {
            run,
            read: &read,
            run_leases: &run_leases,
            admission: &mut admission,
            state: &mut state,
            servers,
            pages: &mut pages,
            fetching,
            handing,
            stopping: halt.is_some(),
            settling_empty: settling.is_empty(),
        })
        .await
        {
            return;
        }
        let starved = run.governor().share().waits(WorkKind::Http);
        pages.dismiss();
        count_queued(&state, servers, &mut queued);
        // A work item leased whose Session waits to be drawn keeps the
        // crawl from idling, unless it stops: then it goes back to pending
        // uncounted, as the program's own stop counts nothing (#2178).
        let undrawn = state.undrawn() > 0;
        if pages.idle() && settling.is_empty() && (halt.is_some() || !undrawn) {
            if undrawn {
                release(run, &state).await;
            }
            match idled(IdledArgs {
                run,
                resolved: effective_resolved.as_ref(),
                delivery: DeliveryState {
                    admission: &mut admission,
                    state: &mut state,
                    handoffs: &mut handoffs,
                },
                servers: &mut *servers,
                arrivals: &mut *arrivals,
                in_flight,
                continuous: ContinuousHandles {
                    maintenance: maintenance.as_ref(),
                    websub: websub.as_deref_mut(),
                    pressure: &mut pressure,
                },
                halt: halt.take(),
                starved,
            })
            .await
            {
                Idled::Ended => {
                    flush_analysis_held(
                        run.identity().clock().now(),
                        &mut held_since,
                        &held_seconds,
                    );
                    return;
                }
                Idled::Again(reason) => {
                    halt = reason;
                    continue;
                }
                Idled::Waits => {}
            }
        }
        let free = halt.is_none() && has_room(servers, read.policy);
        let in_flight_total = active_in_flight(servers);
        let needed_bodies = state.needed_analysis_bodies(fetching.races);
        let budget_held = match state.check_analysis_admission(
            in_flight_total,
            needed_bodies,
            halt.is_none() && free && !starved,
        ) {
            AnalysisAdmission::Allowed => false,
            AnalysisAdmission::Held => true,
            AnalysisAdmission::RetryCheck => continue,
        };
        let now = run.identity().clock().now();
        flush_analysis_held(now, &mut held_since, &held_seconds);
        if budget_held
            && (state.undrawn() > 0 || admission.ready_at(now).is_some_and(|ready| ready <= now))
        {
            held_since = Some(now);
        }
        let wake = wake_with_websub(
            run,
            next_wake_at(
                run,
                &read,
                &admission,
                &state,
                free && !starved && !budget_held,
            ),
            websub.as_deref(),
        );
        let handlers = if halt.is_some() {
            progress::HandlerRoom::Held
        } else if free {
            progress::HandlerRoom::Free
        } else {
            progress::HandlerRoom::Full
        };
        let gates = progress::RoomGates {
            handlers,
            starved,
            budget_held,
        };
        show(ShowProgressArgs {
            run,
            admission: &mut admission,
            resolved: effective_resolved.as_ref(),
            policy: read.policy,
            servers,
            gates,
            state: &state,
            in_flight,
        })
        .await;
        let settles = !settling.is_empty();
        let has_websub = websub.is_some();
        tokio::select! {
            biased;
            () = run.identity().owner().cancelled() => {
                flush_analysis_held(
                    run.identity().clock().now(),
                    &mut held_since,
                    &held_seconds,
                );
                pages.shutdown().await;
                abandoned(&mut settling).await;
                admission.close().await;
                release(run, &state).await;
                return;
            }
            reason = run.identity().stopping(), if halt.is_none() => halt = Some(Halt::Stop(reason)),
            reason = run.sink_failed(), if halt.is_none() => halt = Some(Halt::SinkFailed(reason)),
            Some(event) = next_websub_event(websub.as_deref_mut()), if has_websub => {
                handle_websub_event(run, &mut state, websub.as_deref_mut(), event).await;
            }
            Some(server) = arrivals.joined.recv() => {
                servers.push(Serving::joined(server));
            }
            Some(ask) = arrivals.asked.next() => {
                answered(
                    run,
                    DeliveryState {
                        admission: &mut admission,
                        state: &mut state,
                        handoffs: &mut handoffs,
                    },
                    in_flight,
                    ask,
                )
                .await;
                enforce_memory_budget(run, &mut state).await;
            }
            () = admission.serve_politeness() => {}
            Some(written) = settling.next(), if settles => {
                completed(CompletedArgs {
                    run,
                    admission: &mut admission,
                    servers: servers.as_mut_slice(),
                    state: &mut state,
                    fetching,
                    websub: websub.as_deref_mut(),
                    written,
                })
                .await;
                enforce_memory_budget(run, &mut state).await;
                handoffs.resolve_ready_drains(run, &mut admission, &mut state, in_flight).await;
            }
            Ok(()) = pressure.changed(), if !state.per_attempt() => {
                let (level, source) = *pressure.borrow_and_update();
                apply_memory_pressure(run, &mut state, is_memory_pressure(level, source)).await;
            }
            moved = taught.taken() => merged(run, (&mut admission, &mut state), in_flight, moved).await,
            ended = pages.ended(), if !run.has_warc() || settling.is_empty() => {
                refresh_tightened_caps(
                    settings,
                    &mut seen_snapshot,
                    &mut effective_resolved,
                    &mut read,
                    &mut admission,
                    &mut wakes,
                )
                .await;
                let settlement = Box::pin(settled(SettledArgs {
                    run,
                    read,
                    state: &mut state,
                    fetching,
                    servers,
                    websub: websub.as_deref(),
                    ended,
                }))
                .await;
                settling.push(settlement);
            }
            () = state.wait_for_analysis_budget(), if budget_held => {}
            () = sleep_until(run.identity().clock(), wake), if wake.is_some() => {}
            () = run.governor().share().turn(WorkKind::Http), if free && starved => {}
            // With no attempt running, nothing else settles a Session of
            // the browser client: a browser-page place given to the Run is
            // what draws the work items that wait. While one runs, a page's
            // own admission may wait for that turn, so the loop leaves it
            // to the page and draws again as an attempt ends (#2178).
            () = run.governor().share().turn(WorkKind::BrowserPage), if undrawn && pages.idle() => {}
            key = next_wake(wakes.as_mut()) => admission.wake(key.as_deref()),
        }
    }
}

fn is_memory_pressure(
    level: goodfetch_protocol::governor::GovernorLevel,
    source: Option<goodfetch_protocol::governor::PressureSource>,
) -> bool {
    use goodfetch_protocol::governor::{GovernorLevel, PressureSource};
    matches!(level, GovernorLevel::Pressure | GovernorLevel::Critical)
        && matches!(
            source,
            Some(PressureSource::Memory | PressureSource::HostMemory) | None
        )
}

async fn apply_memory_pressure(run: &CrawlRun, state: &mut RunState, under_pressure: bool) {
    if let Err(error) = state.handle_memory_pressure(under_pressure).await {
        tracing::warn!(
            %error,
            run_id = %run.identity().id(),
            "memory-pressure handling on Run state failed"
        );
    }
}

async fn enforce_memory_budget(run: &CrawlRun, state: &mut RunState) {
    if let Err(error) = state.enforce_memory_budget().await {
        tracing::warn!(
            %error,
            run_id = %run.identity().id(),
            "memory-budget enforcement on Run state failed"
        );
    }
}

fn wake_with_websub(
    run: &CrawlRun,
    wake: Option<Instant>,
    websub: Option<&websub::WebSubManager>,
) -> Option<Instant> {
    let Some(renewal_ms) = websub.and_then(websub::WebSubManager::next_renewal_at_ms) else {
        return wake;
    };
    let renewal_wake = due_instant(run, run.identity().clock().now(), renewal_ms);
    Some(wake.map_or(renewal_wake, |w| w.min(renewal_wake)))
}

async fn handle_websub_event(
    run: &CrawlRun,
    state: &mut RunState,
    websub: Option<&mut websub::WebSubManager>,
    event: goodfetch_engine::websub::WebSubEvent,
) {
    if let Some(ws) = websub
        && let Some(work_item) = ws.handle_event(run, event, now_ms_of(run)).await
    {
        bring_source_forward_on_push(run, state, &work_item).await;
    }
}

async fn next_websub_event(
    websub: Option<&mut websub::WebSubManager>,
) -> Option<goodfetch_engine::websub::WebSubEvent> {
    match websub {
        Some(ws) => ws.next_event().await,
        None => std::future::pending().await,
    }
}

async fn warn_all_switched_off(run: &CrawlRun, resolved: &Resolved, labels: &labels::Declared) {
    for (setting, code, message) in SWITCHED_OFF {
        if !resolved.get::<bool>(setting) {
            warn_switched_off(run, code, message).await;
        }
    }
    if labels.trap_links_avoidance(resolved).any_off() {
        warn_switched_off(
            run,
            TRAP_LINKS_OFF,
            "`crawl.trap_links.avoid` is off: the Frontier did not judge or filter trap links, so hidden links may have been fetched.",
        )
        .await;
    }
}

/// Brings a syndication source's next read forward to `now` when a verified
/// `WebSub` push arrives (never replacing the read, ADR 0139, issue 1880).
async fn bring_source_forward_on_push(run: &CrawlRun, state: &mut RunState, work_item: &str) {
    let row = if let Some(row) = state.revisit_row(work_item).cloned() {
        Some(row)
    } else {
        let work_item_id = work_item.to_owned();
        run.state()
            .read(move |connection| goodfetch_frontier::revisit::get(connection, &work_item_id))
            .await
            .ok()
            .flatten()
    };
    let Some(mut row) = row else {
        return;
    };
    let now_ms = now_ms_of(run);
    if row.next_visit_at.is_none_or(|due| now_ms < due) {
        row.next_visit_at = Some(now_ms);
        let row_for_db = row.clone();
        if run
            .state()
            .write(move |connection| goodfetch_frontier::revisit::upsert(connection, &row_for_db))
            .await
            .is_ok()
        {
            state.bring_revisit_forward(row, 0);
        }
    }
}

/// Total attempts actively running across all serving Connections (excluding
/// leased items parked in `undrawn` awaiting Session draw, so `waiting` with
/// `max_pending_bytes == 0` can still redraw an undrawn item when nothing runs).
fn active_in_flight(servers: &[Serving]) -> usize {
    servers.iter().map(|server| server.in_flight).sum()
}

/// Flushes elapsed time held back by the analysis byte budget into
/// `goodfetch.crawl.analysis_held_seconds`.
fn flush_analysis_held(
    now: Instant,
    held_since: &mut Option<Instant>,
    held_seconds: &goodfetch_engine::metrics::F64Counter,
) {
    if let Some(since) = held_since.take() {
        let elapsed = now.saturating_duration_since(since).as_secs_f64();
        if elapsed > 0.0 {
            held_seconds.add(elapsed);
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

struct ShowProgressArgs<'a> {
    run: &'a CrawlRun,
    admission: &'a mut Admission,
    resolved: &'a Resolved,
    policy: CrawlPolicy,
    servers: &'a mut [Serving],
    gates: progress::RoomGates,
    state: &'a RunState,
    in_flight: &'a SharedInFlight,
}

/// Sets the crawl's live parts of its Run's progress (ADR 0102) as its
/// `servers` stand, given whether it stops, whether a serving Connection
/// has room, whether the governor starves it, and whether the analysis byte
/// budget holds it, with its admission's rate cap.
async fn show(args: ShowProgressArgs<'_>) {
    let ShowProgressArgs {
        run,
        admission,
        resolved,
        policy,
        servers,
        mut gates,
        state,
        in_flight,
    } = args;
    let serving = servers.iter_mut().any(Serving::serves);
    let handlers = servers.iter().map(|server| server.in_flight).sum();
    let now = run.identity().clock().now();
    let rate = admission.rate_held(now);
    if !serving {
        gates.handlers = progress::HandlerRoom::Held;
    }
    let room = progress::room(gates, rate);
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
    delivery: DeliveryState<'_>,
    in_flight: &SharedInFlight,
    ask: Message,
) -> bool {
    let DeliveryState {
        admission,
        state,
        handoffs,
    } = delivery;
    let question = match ask {
        Message::Question(question) => question,
        Message::Permit(PermitAsk { id, key, answer }) => {
            let permit = admission
                .permit(&id, &key, run.identity().clock().now())
                .await;
            // The attempt no longer waits for it: its end gives back what
            // was taken.
            let _ = answer.send(permit);
            return false;
        }
        Message::Partition(command) => {
            return handle_partition_command(
                run,
                DeliveryState {
                    admission,
                    state,
                    handoffs,
                },
                in_flight,
                command,
            )
            .await;
        }
    };
    let is_seeding = question.is_seeding();
    if is_seeding && let Some(forget_ms) = state.forget_after_ms() {
        forget_stale_identities(run, state, forget_ms).await;
    }
    let Some(added) = state.answer(question).await else {
        return false;
    };
    if is_seeding && state.forget_after_ms().is_some() {
        stamp_unseen_visits(run, "seeding").await;
    }
    for waiting in added {
        admission.enqueue(waiting);
    }
    show_counted(run, state, in_flight, []).await;
    true
}

/// The ending of a crawl whose HTTP tier could not be built: preserves a typed
/// [`CallError`]'s code and details (such as `setting_invalid` or a Secret
/// provider error), falling back to [`failed`] (`run_state_unavailable`) for
/// transport or environment faults (issue 2497).
fn built_failed(run: &RunIdentity, error: goodfetch_fetch_tier::BuiltError) -> Ending {
    match error {
        goodfetch_fetch_tier::BuiltError::Call(error) => {
            tracing::error!(
                code = %error.code(),
                message = %error.message(),
                run_id = %run.id(),
                "the crawl's HTTP tier could not be built"
            );
            Ending::Failed(EndingError {
                code: error.code().to_owned(),
                message: error.message().to_owned(),
                details: error.details().cloned().unwrap_or_default(),
            })
        }
        goodfetch_fetch_tier::BuiltError::Unavailable(error) => {
            tracing::error!(%error, run_id = %run.id(), "the crawl's HTTP tier could not be built");
            failed(run, &error)
        }
    }
}

async fn handle_partition_command(
    run: &CrawlRun,
    delivery: DeliveryState<'_>,
    in_flight: &SharedInFlight,
    command: PartitionCommand,
) -> bool {
    match command {
        PartitionCommand::FenceDomains { domains, answer } => {
            for d in &domains {
                delivery.admission.fence_key(d);
            }
            let _ = answer.send(Ok(()));
            false
        }
        PartitionCommand::FenceAndDrain { domains, answer } => {
            for d in &domains {
                delivery.admission.fence_key(d);
            }
            delivery
                .handoffs
                .pending_drains
                .push(PendingDomainDrain { domains, answer });
            delivery
                .handoffs
                .resolve_ready_drains(run, delivery.admission, delivery.state, in_flight)
                .await;
            true
        }
        PartitionCommand::HoldIncoming { domains, answer } => {
            // Keep admission fenced on write failure. The publisher must retry
            // until the receiver can also recover these holds after a restart.
            for domain in &domains {
                delivery.admission.fence_key(domain);
                delivery.handoffs.held_incoming.insert(domain.clone());
            }
            let result = run
                .state()
                .write(move |connection| {
                    crate::partition::mark_held_incoming_domains(
                        connection,
                        domains.iter().map(String::as_str),
                    )
                })
                .await
                .map_err(StateError::from);
            let _ = answer.send(result);
            false
        }
        PartitionCommand::InstallHandoff { snapshot, answer } => {
            install_handoff_command(run, delivery, in_flight, *snapshot, answer).await
        }
        PartitionCommand::Unfence { domains, answer } => {
            for d in &domains {
                delivery.handoffs.held_incoming.remove(d);
                delivery.admission.unfence_key(d);
            }
            let _ = answer.send(Ok(()));
            true
        }
        PartitionCommand::FinishDrained {
            domain_key,
            preserve_held_incoming,
            answer,
        } => {
            finish_drained_command(
                run,
                delivery,
                in_flight,
                &domain_key,
                preserve_held_incoming,
                answer,
            )
            .await
        }
        PartitionCommand::SealAndListDomains { answer } => {
            let result = match delivery.state.seal().await {
                Ok(()) => delivery.state.distinct_domains().await.map(|persisted| {
                    let mut all: BTreeSet<String> = persisted.into_iter().collect();
                    all.extend(delivery.admission.known_keys());
                    all.extend(delivery.state.undrawn_domains());
                    all.into_iter().collect()
                }),
                Err(error) => Err(error),
            };
            let _ = answer.send(result);
            false
        }
        PartitionCommand::AdmitForwarded { seeds, answer } => {
            admit_forwarded_command(run, delivery, in_flight, seeds, answer).await
        }
    }
}

async fn finish_drained_command(
    run: &CrawlRun,
    delivery: DeliveryState<'_>,
    in_flight: &SharedInFlight,
    domain_key: &str,
    preserve_held_incoming: bool,
    answer: oneshot::Sender<Result<(), StateError>>,
) -> bool {
    let DeliveryState {
        admission,
        state,
        handoffs,
    } = delivery;
    admission.remove_key(domain_key);
    state.remove_domain_pending(domain_key);
    if preserve_held_incoming {
        if handoffs.held_incoming.contains(domain_key) {
            admission.fence_key(domain_key);
        } else {
            admission.unfence_key(domain_key);
        }
    } else {
        handoffs.held_incoming.remove(domain_key);
        admission.unfence_key(domain_key);
    }
    state.apply_drained_tally_deltas();
    show_counted(run, state, in_flight, []).await;
    let _ = answer.send(Ok(()));
    true
}

async fn install_handoff_command(
    run: &CrawlRun,
    delivery: DeliveryState<'_>,
    in_flight: &SharedInFlight,
    snapshot: crate::partition::DomainHandoffSnapshot,
    answer: oneshot::Sender<Result<usize, StateError>>,
) -> bool {
    let DeliveryState {
        admission,
        state,
        handoffs,
    } = delivery;
    let domain_key = snapshot.domain_key.clone();
    admission.fence_key(&domain_key);
    handoffs.held_incoming.insert(domain_key.clone());
    match state.install_domain_handoff(snapshot).await {
        Ok(installed) => {
            let committed = state.commits();
            if !installed.purged_ids.is_empty() {
                for id in &installed.purged_ids {
                    admission.withdraw(&domain_key, id);
                }
                let purged_count = i64::try_from(installed.purged_ids.len()).unwrap_or(i64::MAX);
                state.gone(installed.purged_ids.into_iter().map(|id| (id, committed)));
                state.apply_purged_pending(purged_count);
            }
            let count = installed.added.len();
            state.changed(installed.changed);
            for waiting in state.added(installed.added, committed) {
                admission.enqueue(waiting);
            }
            show_counted(run, state, in_flight, []).await;
            let _ = answer.send(Ok(count));
        }
        Err(error) => {
            let _ = answer.send(Err(error));
        }
    }
    false
}

async fn admit_forwarded_command(
    run: &CrawlRun,
    delivery: DeliveryState<'_>,
    in_flight: &SharedInFlight,
    seeds: Vec<Seed>,
    answer: oneshot::Sender<Result<Result<usize, CallError>, StateError>>,
) -> bool {
    let DeliveryState {
        admission,
        state,
        handoffs,
    } = delivery;
    if seeds.is_empty() {
        let _ = answer.send(Ok(Ok(0)));
        return false;
    }
    if let Some(domain) = fenced_forwarded_domain(&seeds, state, handoffs) {
        let run_id = run.identity().id().clone();
        let _ = answer.send(Ok(Err(CallError::new(
            &RUN_BUSY,
            format!(
                "Partition Run `{run_id}` is fencing domain `{domain}` during handoff; retry forwarding once handoff completes."
            ),
            &RunDetails { run_id, path: None },
        ))));
        return false;
    }
    if let Some(forget_ms) = state.forget_after_ms() {
        forget_stale_identities(run, state, forget_ms).await;
    }
    let count = seeds.len();
    let (seeds_tx, seeds_rx) = oneshot::channel();
    let added = state
        .answer(Question::Stored(Box::new(Ask::Seeds {
            seeds,
            answer: seeds_tx,
        })))
        .await;
    let result = match seeds_rx.await {
        Ok(Ok(Some(Ok(_)))) => Ok(Ok(count)),
        Ok(Ok(Some(Err(refused)))) => Ok(Err(refused)),
        Ok(Ok(None)) => Ok(Ok(0)),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(StateError::Closed),
    };
    let _ = answer.send(result);
    let Some(added) = added else {
        return false;
    };
    if state.forget_after_ms().is_some() {
        stamp_unseen_visits(run, "forwarded_seeds").await;
    }
    for waiting in added {
        admission.enqueue(waiting);
    }
    show_counted(run, state, in_flight, []).await;
    true
}

fn fenced_forwarded_domain(
    seeds: &[Seed],
    state: &RunState,
    handoffs: &PartitionHandoffs,
) -> Option<String> {
    let invariants = state.invariants();
    let keys = state.keys();
    seeds.iter().find_map(|seed| {
        let url = match seed {
            Seed::Request(request) => request.url.as_str(),
            Seed::Sitemap(sitemap) => sitemap.sitemap.as_str(),
            Seed::Syndication(syndication) => syndication.syndication.as_str(),
        };
        let domain = keys.key(url);
        let is_held =
            handoffs.held_incoming.contains(&domain) || invariants.is_held_incoming(&domain);
        let is_draining = invariants.is_draining_out(&domain)
            || handoffs
                .pending_drains
                .iter()
                .any(|drain| drain.domains.iter().any(|d| d == &domain));
        (is_held || is_draining).then_some(domain)
    })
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

pub(crate) struct ResumeArgs {
    pub(crate) run: std::sync::Arc<CrawlRun>,
    pub(crate) context: CallContext,
    pub(crate) settings: RunSettings,
    pub(crate) crawls: Crawls,
    pub(crate) tiers: FetchTiers,
    pub(crate) opening: OpeningGuard,
    pub(crate) hooks: Vec<CrawlHookDeclaration>,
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
pub(crate) async fn resume(args: ResumeArgs) {
    let ResumeArgs {
        run,
        context,
        settings,
        crawls,
        tiers,
        opening,
        hooks,
    } = args;
    let policy = CrawlPolicy::of(settings.resolved());
    let retry_max = policy.retry_max;
    let bounds = Bounds::of_settings(settings.resolved());
    let resolved = settings.resolved().clone();
    let lost = Failure::new(HANDLER_LOST.name, HANDLER_LOST.description);
    let resumed_at = run.identity().point_in_time();
    let left = run
        .state()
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
            invariants.configure_continuous(&resolved);
            let has_scheduled_revisits = resolved.get::<bool>(&CRAWL_CONTINUOUS)
                && goodfetch_frontier::revisit::earliest_due(connection)?.is_some();
            Ok((
                work_items::left(connection)?,
                (recovered_leases, has_scheduled_revisits),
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
        |(
            left,
            (recovered_leases, has_scheduled_revisits),
            declared,
            fragments,
            choices,
            (code_free, datasets, invariants),
        )| {
            let labels = labels::Declared::of(&declared, fragments, settings.resolved())
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, run_id = %run.identity().id(), "the resumed crawl's Labels no longer read; its requests take the Run's tier and pool");
                    labels::Declared::none(settings.resolved())
                });
            let invariants =
                invariants.with_avoid_trap_links(labels.trap_links_avoidance(settings.resolved()));
            (
                left,
                (recovered_leases, has_scheduled_revisits),
                (labels, choices, (code_free, datasets, invariants)),
            )
        },
    );
    let (labels, choices, (code_free, datasets, invariants)) = match left {
        Err(error) => {
            tracing::error!(%error, run_id = %run.identity().id(), "the resumed crawl's work items could not be recovered");
            run.end(failed(run.identity(), &error)).await;
            return;
        }
        Ok((left, (recovered_leases, has_scheduled_revisits), parts)) => {
            record_resume_warnings(&run, left, recovered_leases, has_scheduled_revisits).await;
            parts
        }
    };
    let replaying = context
        .engine()
        .recordings()
        .is_replaying(run.identity().id());
    let egress = resumed_domain_policy(settings.resolved(), run.identity().id(), replaying);
    let invariants = invariants.with_partition_router(crawls.router(run.identity().id()));
    let opened = crawls.open(&run, egress, invariants, datasets).await;
    opening.finish();
    let code_free = CodeFree::of(code_free, &crawls, &tiers, run.identity());
    Box::pin(drive(DriveArgs {
        run,
        context,
        arrivals: opened,
        crawls,
        settings,
        tiers,
        labels,
        choices,
        code_free,
        hooks,
    }))
    .await;
}

/// Records the redone-lease count and `nothingDone` warning for a resumed crawl.
async fn record_resume_warnings(
    run: &CrawlRun,
    left: u64,
    recovered_leases: u64,
    has_scheduled_revisits: bool,
) {
    if recovered_leases > 0
        && let Err(error) = run
            .warnings()
            .record_redone(goodfetch_protocol::run::RedoneReport {
                attempts: recovered_leases,
                batch_writes: 0,
            })
            .await
    {
        tracing::warn!(%error, run_id = %run.identity().id(), "the resumed crawl's redone count was not kept");
    }
    if left == 0
        && !has_scheduled_revisits
        && let Err(error) = run
            .warnings()
            .nothing_done(NothingDone::NothingPending)
            .await
    {
        tracing::warn!(%error, run_id = %run.identity().id(), "the resumed crawl's `nothingDone` was not kept");
    }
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
    run_tier: RunTier,
    /// The Run's own `fetch.http_from`.
    http_from: HttpFrom,
    /// How forced non-browser tiers run their one-shot consent wall probe
    /// (ADR 0048; issue 1638).
    wall_test: ForcedWallTest,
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
    /// Whether this Run is a Continuous crawl (`crawl.continuous`, ADR 0139).
    continuous: bool,
    /// Run-level `revisit.change_check` fallback for Labels that set none.
    run_change_check: RevisitChangeCheck,
    /// Run-level `revisit.on_unchanged` fallback for Labels that set none.
    run_on_unchanged: RevisitOnUnchanged,
    /// Run-level `revisit.gone_after` fallback for Labels that set none.
    run_gone_after: u32,
    /// Whether the Run has already emitted [`REVISIT_BROWSER_SIGNATURE`] once.
    browser_signature_warned: std::sync::OnceLock<()>,
    /// Sitemap date, standing revisit, and hint settings (ADR 0139).
    sitemap: std::sync::Arc<SitemapReadConfig>,
    /// Compiled kept-response config for the Run (ADR 0110, compiled once).
    run_kept_responses: KeptResponsesConfig,
    /// Compiled kept-response config per Label overriding the Run's (ADR 0110).
    label_kept_responses: BTreeMap<String, KeptResponsesConfig>,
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
        let work = run.identity().metrics().counted_work();
        goodfetch_fetch_tier::compile_served_call_selectors(work);
        let demands = code_free.map(CodeFree::untouched).unwrap_or_default();
        let (continuous, run_change_check, discover_feeds) = run.identity().settings().map_or(
            (false, RevisitChangeCheck::default(), false),
            |settings| {
                let resolved = settings.resolved();
                let continuous: bool = resolved.get(&CRAWL_CONTINUOUS);
                let discover_feeds = resolved
                    .get::<Option<bool>>(&CRAWL_SYNDICATION_DISCOVER)
                    .unwrap_or(continuous);
                (
                    continuous,
                    RevisitChangeCheck::read(resolved.value(&REVISIT_CHANGE_CHECK))
                        .unwrap_or_default(),
                    discover_feeds,
                )
            },
        );
        let learns = attempt::learns(run.identity());
        let demand =
            |(links, fields): &code_free::Demand, page_check: Option<PageCheck>, signs: bool| {
                UntouchedDemand {
                    links: links.clone(),
                    fields: fields.clone(),
                    page_check,
                    signs,
                    // A program's handler reads its pages: each keeps its untouched
                    // tree for the handler's calls (spec #1577's #1918).
                    keeps: code_free.is_none(),
                    // A code-free crawl's formats are read ahead in each document's
                    // hand-off to the CPU pool (issue 2189).
                    formats: code_free.map(CodeFree::formats).unwrap_or_default(),
                    discover_feeds,
                }
            };
        let readers = |own, page_check, signs| {
            std::sync::Arc::new(UntouchedReaders::of(demand(own, page_check, signs), work))
        };
        let run_check = attempt::run_page_check(run.identity());
        let checks: BTreeMap<&str, &PageCheck> = labels.page_checks().collect();
        let own: BTreeSet<&str> = checks
            .keys()
            .copied()
            .chain(demands.labels.keys().map(String::as_str))
            .chain(labels.revisit_change_checks().map(|(label, _)| label))
            .collect();
        Self {
            labels: own
                .into_iter()
                .map(|label| {
                    let check = checks
                        .get(label)
                        .map(|&check| check.clone())
                        .or_else(|| run_check.clone())
                        .filter(|check| !check.off);
                    let own = demands.labels.get(label).unwrap_or(&demands.run);
                    let label_change_check = labels.revisit_change_check(label, run_change_check);
                    let signs = learns || (continuous && label_change_check.uses_signature());
                    (label.to_owned(), readers(own, check, signs))
                })
                .collect(),
            run: readers(
                &demands.run,
                run_check.filter(|check| !check.off),
                learns || (continuous && run_change_check.uses_signature()),
            ),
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
        Handling {
            hand_over,
            code_free: self.code_free.clone(),
            hooks: std::sync::Arc::clone(&self.hooks),
        }
    }

    /// What the attempt of `leased` of the crawl's live Run `run`, holding
    /// `lease` and watched by `watch`, hands over with its Run's pages,
    /// built once as it is leased: `of_run`, what every attempt of the Run
    /// hands over alike,
    /// with its own room beside the Run's requests, `second_copies`, its
    /// HTTP admission, the send its Permit's grant reserved, what its
    /// request's Label declares, and the tier of
    /// the Session that reads its site files, `site_files`.
    fn hand_over(&self, args: HandOverArgs<'_>) -> std::sync::Arc<HandOver> {
        let HandOverArgs {
            run,
            of_run,
            leased,
            lease,
            watch,
            second_copies,
            fetch_admission,
            reserved_send,
            attempt_bytes,
            site_files,
            conditional_revisit,
            warc,
        } = args;
        let label = leased.crawl_request.label.as_str();
        let label_overrides = self.labels.hand_over_settings(
            label,
            self.run_encoding.as_deref(),
            &self.run_content_types,
        );
        std::sync::Arc::new(HandOver {
            of_run: std::sync::Arc::clone(of_run),
            crawl_request: leased.crawl_request.id.clone(),
            lease_epoch: leased.lease_epoch,
            domain_key: leased.waiting.key.clone(),
            second_copies,
            lease: handler_lease(run, leased, lease, watch, &self.in_flight),
            fetch_admission,
            reserved_send,
            page_check: label_overrides.page_check,
            extractor: label_overrides.extractor,
            encoding: label_overrides.encoding,
            content_types: label_overrides.content_types,
            handle_statuses: self
                .labels
                .handle_statuses(label, &of_run.following.handled),
            untouched: std::sync::Arc::clone(self.untouched.of_label(label)),
            capture: None,
            kept_config: {
                let config = self
                    .label_kept_responses
                    .get(label)
                    .unwrap_or(&self.run_kept_responses);
                (!config.is_empty()).then(|| config.clone())
            },
            kept_responses: None,
            warc,
            site_files: site_files.map(HttpTier::robots_txt_fetch),
            conditional_revisit,
            label_settings: label_overrides.label_settings,
            secret_headers: BTreeMap::new(),
            browser_stop: goodfetch_fetch_tier::BrowserStop::default(),
            browser_chain: goodfetch_fetch_tier::BrowserChain::default(),
            attempt_bytes,
            navigation_cancelled: None,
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
    fn served(&self, args: ServedArgs<'_>) -> (Tiering, Option<HttpTier>) {
        let ServedArgs {
            state,
            leased,
            session,
            local,
            sends_from,
            chosen,
            transport,
            site_files,
            second_copies,
            settings,
            permits_after_hooks,
        } = args;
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
        let blocking_off = state.blocking_off(&request.label, &leased.waiting.key);
        let tiering = Tiering::of(
            self.tiers,
            http.as_ref(),
            plan,
            self.light,
            self.labels.page_check(&request.label).cloned(),
            second_copies,
        )
        .blocking_off(blocking_off)
        .sending(sends_from, transport)
        .reading_site_files(site_files.map(|(drawn, _)| drawn))
        .escalating((sends_from == SendsFrom::Transport).then(|| {
            let pool = self.labels.pool(&request.label);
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
        http.of_session(&session.id, session.proxy_tier.kind(), source.as_ref(), None)
            .inspect_err(|error| tracing::warn!(%error, "a Session's HTTP transport could not be built; its HTTP fetches fail"))
            .ok()
    }

    /// Closes the browser contexts and HTTP transports of retired Sessions
    /// no attempt holds any more, for the call `context`.
    async fn close_sessions(
        &self,
        run: &RunIdentity,
        sessions: Vec<SessionId>,
        context: &CallContext,
    ) {
        for session in sessions {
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
        fetching: &'a Fetching<'a>,
        handing: &'a std::sync::Arc<RunHandOver>,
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
        in_flight_request(leased, fetches, run.identity().point_in_time()),
    );
    if let Some(router) = pooled.state.partition_router() {
        router.on_start_fetch(&leased.waiting.key);
    }
}

/// Leases ready work items to every handler server with room, up to
/// `handler_concurrency`, and starts each attempt on `pages`.
/// (#2178).
/// Attaches a per-attempt WARC capture tap to `tiering` and `reader` when
/// `warc.enabled` is true for `run` (ADRs 0105 and 0122).
fn attach_warc(
    run: &CrawlRun,
    tiering: Tiering,
    reader: Option<HttpTier>,
) -> (Tiering, Option<HttpTier>) {
    let Some(capture) = run.warc_capture() else {
        return (tiering, reader);
    };
    let tiering = tiering.with_warc(capture.clone());
    let reader = reader.map(|r| r.with_warc_capture(capture));
    (tiering, reader)
}

#[expect(
    clippy::too_many_lines,
    reason = "single leasing pass coordinating analysis budget, governor admission, session draw, and attempt start"
)]
async fn lease_to_servers(
    run: &std::sync::Arc<CrawlRun>,
    run_leases: &Leases,
    policy: CrawlPolicy,
    mut pooled: Pooled<'_>,
    admission: &mut Admission,
    servers: &mut [Serving],
    pages: &mut Pages,
) -> Result<(), StateError> {
    let mut in_flight_total = active_in_flight(servers);
    for (place, server) in servers.iter_mut().enumerate() {
        if !server.serves() || server.in_flight >= policy.handler_concurrency {
            continue;
        }
        // A Run with no work item ready asks the governor for nothing, and
        // passes any turn it waits for to the Runs that wait.
        let now = run.identity().clock().now();
        let undrawn = pooled.state.undrawn();
        if undrawn == 0 && admission.ready_at(now).is_none_or(|ready| ready > now) {
            run.governor().share().pass(WorkKind::Http);
            return Ok(());
        }
        let bodies_per_lease = pooled.state.needed_analysis_bodies(pooled.fetching.races);
        let room = pooled.state.max_analysis_leases(
            in_flight_total,
            policy.handler_concurrency - server.in_flight,
            bodies_per_lease,
        );
        if room == 0 {
            run.governor().share().pass(WorkKind::Http);
            return Ok(());
        }
        let mut permits = http_admissions(run, room, undrawn);
        if permits.is_empty() {
            return Ok(());
        }
        // Reserve analysis budget BEFORE claiming from Politeness/Frontier so
        // a concurrent hedge winning the last slot never parks a freshly
        // leased item in `undrawn` or misreports a budget wait as `session`.
        let reserved_bytes = pooled
            .state
            .reserve_analysis_leases(permits.len(), bodies_per_lease);
        if reserved_bytes.is_empty() {
            drop(permits);
            run.governor().share().pass(WorkKind::Http);
            return Ok(());
        }
        let served = served(run, admission, reserved_bytes, &mut pooled).await?;
        in_flight_total += served.len();
        let notices = pooled.state.drain_pool_notices();
        for rotated in notices.rotated {
            warn_rotated(run, rotated).await;
        }
        pooled
            .fetching
            .close_sessions(run.identity(), notices.closable, &server.context)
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
                        exempt,
                        holds_login,
                    },
                chosen,
                transport,
                site_files,
                attempt_bytes,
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
            let (tiering, reader) = fetching.served(ServedArgs {
                state: pooled.state,
                leased: &leased,
                session: &session,
                local,
                sends_from,
                chosen,
                transport,
                site_files,
                second_copies: &copies,
                settings: pooled.settings,
                permits_after_hooks: admission.permits_after_hooks(),
            });
            let tiering = tiering.session_flags(exempt, holds_login);
            let (tiering, reader) = attach_warc(run, tiering, reader);
            let (tiering, conditional_revisit) =
                plan_revisit_for_lease(run, fetching, pooled.state, &leased, tiering).await;
            let permit = permits
                .pop()
                .expect("invariant: one admission per work item admitted");
            let admission = FetchAdmission::holding(permit);
            let watch = Watch::new(run.identity().metrics());
            let hand_over = fetching.hand_over(HandOverArgs {
                run,
                of_run: pooled.handing,
                leased: &leased,
                lease: &lease,
                watch: &watch,
                second_copies: copies,
                fetch_admission: admission.clone(),
                reserved_send,
                attempt_bytes,
                site_files: reader.as_ref(),
                conditional_revisit,
                warc: tiering.warc().cloned(),
            });
            let fetches = tiering
                .tier()
                .or(leased.is_source().then_some(FetchTier::Http));
            record_in_flight_start(run, &pooled, &leased, fetches).await;
            pages.start(Box::new(Start {
                server: place,
                context: server.context.clone(),
                leased,
                session,
                in_browser,
                counted: leased_count(run.identity()),
                lease,
                watch,
                tiering,
                handling: fetching.handling(hand_over),
                admission,
            }));
        }
        // Fewer were ready than the governor admitted: each admission left
        // goes back, and the Run's turn to the Runs that wait.
        if !permits.is_empty() {
            drop(permits);
            run.governor().share().pass(WorkKind::Http);
            return Ok(());
        }
    }
    Ok(())
}

fn in_flight_request(
    leased: &Leased,
    fetches: Option<FetchTier>,
    started_at: SystemTime,
) -> InFlightRequest {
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
        started_at,
        waiting: None,
    }
}

/// Builds the Continuous crawl [`attempt::RevisitPlan`] and optional
/// [`ConditionalRevisit`] validators for a leased work item, emitting
/// [`REVISIT_BROWSER_SIGNATURE`] once when a browser-tier URL falls back to
/// `signature` (ADR 0139).
async fn plan_revisit_for_lease(
    run: &std::sync::Arc<CrawlRun>,
    fetching: &Fetching<'_>,
    state: &RunState,
    leased: &Leased,
    tiering: Tiering,
) -> (Tiering, Option<ConditionalRevisit>) {
    if !fetching.continuous || leased.is_source() {
        return (tiering, None);
    }
    let label = leased.crawl_request.label.as_str();
    let configured_check = fetching
        .labels
        .revisit_change_check(label, fetching.run_change_check);
    let on_unchanged = fetching
        .labels
        .revisit_on_unchanged(label, fetching.run_on_unchanged);
    let gone_after = fetching
        .labels
        .revisit_gone_after(label, fetching.run_gone_after);
    let prev_row = leased
        .revisit_row
        .as_ref()
        .or_else(|| state.revisit_row(&leased.crawl_request.id));
    let was_browser = prev_row
        .and_then(|row| row.last_tier.as_deref())
        .is_some_and(|tier| tier == "browser" || tier == "light_browser");
    let effective_check = if was_browser {
        RevisitChangeCheck::Signature
    } else {
        configured_check
    };
    if leased.is_revisit_attempt()
        && was_browser
        && configured_check != RevisitChangeCheck::Signature
        && fetching.browser_signature_warned.set(()).is_ok()
    {
        warn_switched_off(
            run,
            REVISIT_BROWSER_SIGNATURE,
            "A URL last served by a browser tier uses `signature` on revisit, whatever `revisit.change_check` says (ADR 0139).",
        )
        .await;
    }
    let conditional = if leased.is_revisit_attempt()
        && effective_check.uses_conditional()
        && on_unchanged == RevisitOnUnchanged::Skip
    {
        prev_row.and_then(|row| {
            (row.etag.is_some() || row.last_modified.is_some()).then(|| ConditionalRevisit {
                etag: row.etag.clone(),
                last_modified: row.last_modified.clone(),
            })
        })
    } else {
        None
    };
    (
        tiering.revisiting(attempt::RevisitPlan {
            continuous: true,
            change_check: effective_check,
            on_unchanged,
            gone_after,
            previous_consecutive_gone: prev_row.map_or(0, |row| row.consecutive_gone),
            previous_signature: prev_row.and_then(|row| row.signature.clone()),
        }),
        conditional,
    )
}

/// What a crawl with nothing to deliver now does next.
enum Waited {
    /// It ended the Run, or the Run stopped at once.
    Ended,
    /// The Run is asked to stop at its next safe point.
    Stop(StopReason),
    /// A Sink failed under `crawl.on_sink_failure: stop` while idle.
    SinkFailed(String),
    /// `run.finish` let it finish, a Connection joined to serve it, a `WebSub`
    /// event arrived, or a seed was added: look for work once more.
    Again,
}

struct HandOverArgs<'a> {
    run: &'a std::sync::Arc<CrawlRun>,
    of_run: &'a std::sync::Arc<RunHandOver>,
    leased: &'a Leased,
    lease: &'a WorkItemLease,
    watch: &'a Watch,
    second_copies: SecondCopies,
    fetch_admission: FetchAdmission,
    reserved_send: ReservedSend,
    attempt_bytes: AttemptBytes,
    site_files: Option<&'a HttpTier>,
    conditional_revisit: Option<ConditionalRevisit>,
    warc: Option<goodfetch_fetch_tier::WarcCapture>,
}

struct ServedArgs<'a> {
    state: &'a RunState,
    leased: &'a Leased,
    session: &'a ServingSession,
    local: Local,
    sends_from: SendsFrom,
    chosen: Chosen,
    transport: Option<DrawnSession>,
    site_files: Option<DrawnSession>,
    second_copies: &'a SecondCopies,
    settings: PoolSettings,
    permits_after_hooks: bool,
}

struct DrainedArgs<'a> {
    run: &'a CrawlRun,
    resolved: &'a Resolved,
    delivery: DeliveryState<'a>,
    servers: &'a mut Vec<Serving>,
    arrivals: &'a mut Opened,
    in_flight: &'a SharedInFlight,
    continuous: ContinuousHandles<'a>,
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
async fn drained(args: DrainedArgs<'_>) -> Waited {
    let continuous: bool = args.resolved.get(&CRAWL_CONTINUOUS);
    let keeps_alive = args.resolved.get::<bool>(&CRAWL_KEEP_ALIVE) || continuous;
    if keeps_alive && !args.run.is_let_finish() {
        return wait_kept_alive(args, continuous).await;
    }
    let counted = args.delivery.state.counted();
    let lost = AttemptFailure::outcome_not_written("its attempt ended and left it leased");
    let unwritten = Failure {
        code: lost.code,
        message: lost.message,
        details: lost.details,
    };
    let retry_max = CrawlPolicy::of(args.resolved).retry_max;
    let ended_at = args.run.identity().point_in_time();
    // Its answer promises nothing outside (#2117): the Run's end, which
    // follows it, syncs, and so does a later call's refusal, as its own
    // write commits after the close.
    let closed = args
        .delivery
        .state
        .close_if_drained(counted, (unwritten, retry_max), ended_at)
        .await;
    let ending = match closed {
        Ok((short, changed)) => {
            args.delivery.state.changed(changed);
            show_counted(args.run, args.delivery.state, args.in_flight, []).await;
            match short {
                Some(reasons) => Ending::Finished(reasons),
                // A work item it gave back is pending in a batch the
                // next reads must see (ADR 0142), and memory missed it.
                None => match args.delivery.state.spill().seal().await {
                    Ok(()) => return Waited::Again,
                    Err(error) => failed(args.run.identity(), &error),
                },
            }
        }
        Err(error) => {
            tracing::error!(%error, run_id = %args.run.identity().id(), "the crawl's work items could not be read");
            failed(args.run.identity(), &error)
        }
    };
    end(args.run, args.delivery.admission, ending).await;
    Waited::Ended
}

async fn wait_kept_alive(args: DrainedArgs<'_>, continuous: bool) -> Waited {
    let counted = args.delivery.state.counted();
    if !counted.is_empty()
        && let Err(error) = args.delivery.state.flush_counted(counted).await
    {
        tracing::warn!(%error, run_id = %args.run.identity().id(), "the tier choices' counts were not written");
    }
    // It waits for new work, for as long as none comes: what it did is
    // sealed into the file first, so a reader sees it now rather than
    // once the open batch's interval passed (ADR 0142).
    if let Err(error) = args.delivery.state.seal().await {
        tracing::warn!(%error, run_id = %args.run.identity().id(), "the open batch was not sealed");
    }
    let next_due = if continuous {
        match args.delivery.state.next_revisit_due_at().await {
            Ok(Some(due_ms)) => {
                let now_ms = wall_ms(args.run.identity());
                if due_ms <= now_ms {
                    return Waited::Again;
                }
                let wall = std::time::UNIX_EPOCH + Duration::from_millis(due_ms);
                let instant = due_instant(args.run, args.run.identity().clock().now(), due_ms);
                Some((wall, instant))
            }
            Ok(None) => None,
            Err(error) => {
                tracing::error!(%error, run_id = %args.run.identity().id(), "the crawl's revisit schedule could not be read");
                end(
                    args.run,
                    args.delivery.admission,
                    failed(args.run.identity(), &error),
                )
                .await;
                return Waited::Ended;
            }
        }
    } else {
        None
    };
    let mut wake_at = wake_with_websub(
        args.run,
        next_due.map(|(_, instant)| instant),
        args.continuous.websub.as_deref(),
    );
    if let Some(maint) = args.continuous.maintenance {
        let sweep_wake = due_instant(
            args.run,
            args.run.identity().clock().now(),
            maint.next_idle_sweep_at_ms(),
        );
        wake_at = Some(wake_at.map_or(sweep_wake, |w| w.min(sweep_wake)));
    }
    progress::show_waits(
        args.run,
        &[],
        args.resolved,
        args.run.identity().clock().now(),
        Room::None,
        &[],
        args.in_flight,
    )
    .await;
    progress::show_idle(args.run, true, next_due.map(|(wall, _)| wall));
    waited(WaitedArgs {
        run: args.run,
        delivery: args.delivery,
        servers: args.servers,
        arrivals: args.arrivals,
        in_flight: args.in_flight,
        websub: args.continuous.websub,
        pressure: args.continuous.pressure,
        until_finish: true,
        wake_at,
    })
    .await
}

struct WaitedArgs<'a> {
    run: &'a CrawlRun,
    delivery: DeliveryState<'a>,
    servers: &'a mut Vec<Serving>,
    arrivals: &'a mut Opened,
    in_flight: &'a SharedInFlight,
    websub: Option<&'a mut websub::WebSubManager>,
    pressure: &'a mut PressureWatch,
    until_finish: bool,
    wake_at: Option<Instant>,
}

/// Waits, with nothing to deliver now, until the Run stops at once, is
/// asked to stop at its next safe point, a Connection joins to serve it, a
/// seed is added or failures are re-admitted, a Continuous crawl's next
/// revisit becomes due (`wake_at`), or, `until_finish`,
/// `run.finish` lets it finish; meanwhile it answers what other tasks ask
/// of the crawl's Run state, `state`, serves what they send its
/// admission's Politeness, and shows what a write it waited
/// for changed of the crawl's requests by state, with the requests
/// `in_flight`.
async fn waited(args: WaitedArgs<'_>) -> Waited {
    let WaitedArgs {
        run,
        delivery:
            DeliveryState {
                admission,
                state,
                handoffs,
            },
        servers,
        arrivals,
        in_flight,
        mut websub,
        pressure,
        until_finish,
        wake_at,
    } = args;
    let has_websub = websub.is_some();
    loop {
        tokio::select! {
            biased;
            () = run.identity().owner().cancelled() => {
                admission.close().await;
                release(run, state).await;
                return Waited::Ended;
            }
            reason = run.identity().stopping() => return Waited::Stop(reason),
            reason = run.sink_failed() => return Waited::SinkFailed(reason),
            Ok(()) = pressure.changed(), if !state.per_attempt() => {
                let (level, source) = *pressure.borrow_and_update();
                apply_memory_pressure(run, state, is_memory_pressure(level, source)).await;
            }
            Some(event) = next_websub_event(websub.as_deref_mut()), if has_websub => {
                handle_websub_event(run, state, websub.as_deref_mut(), event).await;
                return Waited::Again;
            }
            () = run.let_finish(), if until_finish => return Waited::Again,
            () = sleep_until(run.identity().clock(), wake_at), if wake_at.is_some() => return Waited::Again,
            Some(server) = arrivals.joined.recv() => {
                servers.push(Serving::joined(server));
                return Waited::Again;
            }
            Some(ask) = arrivals.asked.next() => {
                if answered(
                    run,
                    DeliveryState {
                        admission: &mut *admission,
                        state: &mut *state,
                        handoffs: &mut *handoffs,
                    },
                    in_flight,
                    ask,
                )
                .await
                {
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
    continuous: bool,
) -> Result<Idle, StateError> {
    if admission.ready_at(run.identity().clock().now()).is_some() {
        return Ok(Idle::Wait);
    }
    if state.key_unkeyed(admission, Unkeyed::Running).await? {
        state.spill();
    }
    fill(state, admission, None).await?;
    if continuous && !run.is_let_finish() {
        enqueue_due_revisits(run, admission, state).await?;
    }
    if admission.ready_at(run.identity().clock().now()).is_some() {
        return Ok(Idle::Admit);
    }
    Ok(if state.any_pending().await? {
        Idle::Wait
    } else {
        Idle::Done
    })
}

/// Converts a wall-clock due timestamp `due_ms` (ms since Unix epoch) into a
/// monotonic [`Instant`] relative to `now_instant` and `run`'s wall clock.
fn due_instant(run: &CrawlRun, now_instant: Instant, due_ms: u64) -> Instant {
    let now_ms = wall_ms(run.identity());
    now_instant + Duration::from_millis(due_ms.saturating_sub(now_ms))
}

/// Pulls any due Continuous crawl revisits at `run`'s current wall clock and
/// enqueues them into `admission`'s per-domain queues.
async fn enqueue_due_revisits(
    run: &CrawlRun,
    admission: &mut Admission,
    state: &mut RunState,
) -> Result<(), StateError> {
    let due = state
        .due_revisits(None, wall_ms(run.identity()), revisit::DUE_WINDOW_LIMIT)
        .await?;
    for waiting in due {
        admission.enqueue(waiting);
    }
    Ok(())
}

/// Emits [`REVISIT_DOMAIN_BEHIND`] once per domain that has due revisits
/// waiting while Politeness holds its requests (ADR 0086, ADR 0139).
async fn warn_domains_behind(
    run: &CrawlRun,
    admission: &mut Admission,
    state: &mut RunState,
    now: Instant,
) {
    let queued = admission.queued(now, HELD_DOMAINS);
    for group in queued {
        if group.held.is_none() {
            continue;
        }
        for (domain, _) in group.sample {
            if state.has_queued_revisit_for(&domain) && state.mark_revisit_domain_behind(&domain) {
                let warning = RunWarning {
                    code: REVISIT_DOMAIN_BEHIND.to_owned(),
                    message: format!(
                        "Domain `{domain}` fell behind its revisit schedule because Politeness limits hold its requests (ADR 0086, ADR 0139)."
                    ),
                    sessions: Vec::new(),
                    folder: None,
                };
                if let Err(error) = run.warnings().warn(warning).await {
                    tracing::warn!(%error, run_id = %run.identity().id(), domain, "the warning of a domain falling behind its revisit schedule was not kept");
                }
            }
        }
    }
}

/// What settling one ended attempt keeps of it once its Session is scored,
/// for its Connection's place, its domain's turn and queue after its
/// outcome is written.
struct Settling {
    server: usize,
    waiting: Waiting,
    domain_key: Option<String>,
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

struct CompletedSettlement {
    settlings: Vec<Settling>,
    finished: Vec<Finished>,
}

/// A group of ended attempts whose outcomes are queued with the run
/// state's writer: once each is answered, what each one's settling keeps
/// and what its outcome left the delivery to do, in their order.
type Settlement = Pin<Box<dyn Future<Output = CompletedSettlement> + Send>>;

struct SettledArgs<'a> {
    run: &'a std::sync::Arc<CrawlRun>,
    read: Read,
    state: &'a mut RunState,
    fetching: &'a Fetching<'a>,
    servers: &'a mut [Serving],
    websub: Option<&'a websub::WebSubManager>,
    ended: Vec<Attempt>,
}

struct ScoredAttempts {
    attempts: Vec<Attempt>,
    settlings: Vec<Settling>,
    scores: Vec<Scored>,
}

struct WarcSettlementArgs<'a> {
    run: &'a std::sync::Arc<CrawlRun>,
    read: Read,
    state: &'a RunState,
    fetching: &'a Fetching<'a>,
    websub: Option<&'a websub::WebSubManager>,
    scored: ScoredAttempts,
    now_ms: u64,
}

struct PreparedWarcAttempt {
    policy: CrawlPolicy,
    held: bool,
    attempt: Attempt,
    planned: PlannedOutcome,
}

/// Settles the attempts that ended, `ended`, in the order they ended,
/// under the Run's policy and pool settings, resolved as it opened (ADR
/// 0138): scores each one's Session; queues each one's outcome as one job of the run state's
/// writer, in their order, so the writer takes them in one group rather
/// than the loop waiting for each in turn (#1765), and each one's failure
/// rolls back its own alone (ADR 0138). It answers the group's
/// settlement, which the loop polls beside its other work rather than
/// waiting for it (#2168): at `batch` an outcome rides the writer's open
/// batch, and no page waits for the writer. [`completed`] finishes it.
async fn settled(args: SettledArgs<'_>) -> Settlement {
    let SettledArgs {
        run,
        read,
        state,
        fetching,
        servers,
        websub,
        ended,
    } = args;
    let (attempts, settlings, scores) = scored(run, read, &mut *state, servers, ended);
    if let Some(context) = attempts
        .first()
        .map(|first| &servers[first.server].context)
        .or_else(|| servers.first().map(|server| &server.context))
    {
        let notices = state.drain_pool_notices();
        for rotated in notices.rotated {
            warn_rotated(run, rotated).await;
        }
        fetching
            .close_sessions(run.identity(), notices.closable, context)
            .await;
    }
    let now_ms = wall_ms(run.identity());
    let outcomes = state.outcome_writer();
    if run.has_warc() {
        return warc_settlement(WarcSettlementArgs {
            run,
            read,
            state,
            fetching,
            websub,
            scored: ScoredAttempts {
                attempts,
                settlings,
                scores,
            },
            now_ms,
        });
    }
    let mut queued = Vec::with_capacity(attempts.len());
    for ((attempt, settling), scored) in attempts.into_iter().zip(&settlings).zip(scores) {
        let held = settling.held.is_some();
        // A Label's own `crawl.retry.handler_failed` replaces the Run's
        // for its requests' handler and Hooks (ADR 0104).
        let policy = read.policy.under_label(
            fetching
                .labels
                .retries_handler_failed(&attempt.leased.crawl_request.label),
        );
        let revisit_row = planned_revisit(run, read, state, fetching, &attempt, now_ms);
        let claim_judgement =
            planned_claim_judgement(read, fetching, &attempt, revisit_row.as_ref());
        let source_options =
            source_read_options(run, read, state, fetching, websub, &attempt, now_ms);
        queued.push(
            queue_outcome(QueueOutcomeArgs {
                run,
                file: &outcomes,
                policy,
                held,
                touch_visited: read.forget_after_enabled,
                attempt,
                planned: PlannedOutcome {
                    scored,
                    revisit: revisit_row,
                    claim_judgement,
                    source_options,
                },
            })
            .await,
        );
    }
    Box::pin(async move {
        let finished = join_all(queued.into_iter().map(|queued| queued.finished(&outcomes))).await;
        CompletedSettlement {
            settlings,
            finished,
        }
    })
}

/// Builds a sequential [`Settlement`] for WARC-enabled crawls so each attempt's
/// SQLite outcome settles (or triggers `warc_rollback`) before the next attempt
/// appends to the WARC file (ADR 0122).
fn warc_settlement(args: WarcSettlementArgs<'_>) -> Settlement {
    let WarcSettlementArgs {
        run,
        read,
        state,
        fetching,
        websub,
        scored:
            ScoredAttempts {
                attempts,
                settlings,
                scores,
            },
        now_ms,
    } = args;
    let outcomes = state.outcome_writer();
    let mut prepared = Vec::with_capacity(attempts.len());
    for ((attempt, settling), scored) in attempts.into_iter().zip(&settlings).zip(scores) {
        let held = settling.held.is_some();
        let policy = read.policy.under_label(
            fetching
                .labels
                .retries_handler_failed(&attempt.leased.crawl_request.label),
        );
        let revisit_row = planned_revisit(run, read, state, fetching, &attempt, now_ms);
        let claim_judgement =
            planned_claim_judgement(read, fetching, &attempt, revisit_row.as_ref());
        let source_options =
            source_read_options(run, read, state, fetching, websub, &attempt, now_ms);
        prepared.push(PreparedWarcAttempt {
            policy,
            held,
            attempt,
            planned: PlannedOutcome {
                scored,
                revisit: revisit_row,
                claim_judgement,
                source_options,
            },
        });
    }
    let run = std::sync::Arc::clone(run);
    let touch_visited = read.forget_after_enabled;
    Box::pin(async move {
        let mut finished = Vec::with_capacity(prepared.len());
        for PreparedWarcAttempt {
            policy,
            held,
            attempt,
            planned,
        } in prepared
        {
            let outcome = queue_outcome(QueueOutcomeArgs {
                run: &run,
                file: &outcomes,
                policy,
                held,
                touch_visited,
                attempt,
                planned,
            })
            .await;
            finished.push(outcome.finished(&outcomes).await);
        }
        CompletedSettlement {
            settlings,
            finished,
        }
    })
}

/// Builds [`attempt_outcome::SourceReadOptions`] for a sitemap or syndication
/// attempt (ADR 0139).
fn source_read_options(
    run: &CrawlRun,
    read: Read,
    state: &RunState,
    fetching: &Fetching<'_>,
    websub: Option<&websub::WebSubManager>,
    attempt: &Attempt,
    now_ms: u64,
) -> Option<attempt_outcome::SourceReadOptions> {
    if !matches!(attempt.answer, Answer::SourceRead(_)) {
        return None;
    }
    let previous = if read.continuous {
        state
            .revisit_row(&attempt.leased.crawl_request.id)
            .or(attempt.leased.revisit_row.as_ref())
            .cloned()
    } else {
        None
    };
    let cfg = &fetching.sitemap;
    let max_entry_age = read
        .continuous
        .then_some(cfg.max_entry_age)
        .flatten()
        .map(|age| (now_ms, age));
    let sitemap = goodfetch_frontier::sitemap::ReadOptions {
        read_lastmod: cfg.read_lastmod,
        max_entry_age,
        previous_fetched_at: previous.as_ref().and_then(|row| row.last_fetched_at),
    };
    let hints = work_items::SitemapHintPolicy {
        labels: std::sync::Arc::clone(&fetching.labels),
        run_changefreq: cfg.changefreq,
        run_priority: cfg.priority,
    };
    let revisit = read.continuous.then(|| attempt_outcome::SourceRevisitPlan {
        sitemap_policy: cfg.revisit,
        news_policy: cfg.news_revisit,
        syndication_policy: cfg.syndication_revisit,
        site_hints: read.run_site_hints,
        use_ttl: cfg.feed_hints.ttl,
        use_sy_update_period: cfg.feed_hints.sy_update_period,
        now_ms,
        url: attempt.leased.crawl_request.url.clone(),
        domain_key: attempt.leased.waiting.key.clone(),
        previous,
        let_finish: run.is_let_finish(),
        lastmod: Some(std::sync::Arc::new(attempt_outcome::LastmodClaimConfig {
            labels: std::sync::Arc::clone(&hints.labels),
            run_policy: read.run_revisit_policy,
            run_hint: cfg.lastmod_hint,
        })),
        websub_poll_factor: websub
            .and_then(|ws| ws.poll_factor_for(&attempt.leased.crawl_request.url, now_ms)),
    });
    Some(attempt_outcome::SourceReadOptions {
        sitemap,
        hints,
        revisit,
    })
}

/// Computes site-hint floor timestamps from response headers in `meta` under
/// the Label's (or Run's) `revisit.site_hints.*` switches (ADR 0139).
fn site_hints_for(
    read: Read,
    fetching: &Fetching<'_>,
    label: &str,
    meta: Option<&attempt::RevisitMeta>,
    initial_interval_ms: Option<u64>,
    now_ms: u64,
) -> SiteHints {
    let mut hints = match meta {
        Some(meta) => {
            let (cache_control, expires, retry_after) = fetching.labels.revisit_site_hints(
                label,
                (
                    read.run_site_hints.cache_control,
                    read.run_site_hints.expires,
                    read.run_site_hints.retry_after,
                ),
            );
            SiteHints::from_headers(
                meta.cache_control.as_deref(),
                meta.expires.as_deref(),
                meta.retry_after.as_deref(),
                meta.date.as_deref(),
                SiteHintSwitches {
                    cache_control,
                    expires,
                    retry_after,
                },
                now_ms,
            )
        }
        None => SiteHints::default(),
    };
    hints.initial_interval_ms = initial_interval_ms;
    hints
}

/// Preserves prior revisit metadata while updating schedule and gone streak
/// for a revisit that ended `gone` or `failed` (ADR 0139).
fn preserved_revisit_row(
    attempt: &Attempt,
    prev_row: Option<&RevisitRow>,
    previous: goodfetch_frontier::revisit::PreviousState,
    next_visit_at: Option<u64>,
    last_fetched_at: Option<u64>,
    consecutive_gone: u32,
    at_min_floor: bool,
) -> RevisitRow {
    let request = &attempt.leased.crawl_request;
    let meta = attempt.revisit_meta.as_ref();
    RevisitRow {
        work_item: request.id.clone(),
        identity: request.url.clone(),
        domain_key: attempt.leased.waiting.key.clone(),
        next_visit_at,
        interval_ms: prev_row
            .and_then(|r| r.interval_ms)
            .or(previous.interval_ms),
        last_fetched_at,
        last_changed_at: prev_row.and_then(|r| r.last_changed_at),
        signature: prev_row.and_then(|r| r.signature.clone()),
        etag: prev_row.and_then(|r| r.etag.clone()),
        last_modified: prev_row.and_then(|r| r.last_modified.clone()),
        visits: previous.visits,
        changes: previous.changes,
        consecutive_gone,
        last_tier: meta
            .and_then(|m| m.tier.as_ref().map(|t| t.as_str().to_owned()))
            .or_else(|| prev_row.and_then(|r| r.last_tier.clone())),
        at_min_floor,
        floor_at_ms: prev_row.and_then(|r| r.floor_at_ms),
    }
}

/// Builds the `<lastmod>` / `news:publication_date` claim judgement for a
/// completed Continuous page visit (ADR 0139, spec #1836).
fn planned_claim_judgement(
    read: Read,
    fetching: &Fetching<'_>,
    attempt: &Attempt,
    revisit_row: Option<&RevisitRow>,
) -> Option<attempt_outcome::ClaimJudgement> {
    if !read.continuous {
        return None;
    }
    let row = revisit_row?;
    let changed = match &attempt.answer {
        Answer::Handled(handled) if handled.skipped.is_none() => {
            !attempt.revisit_meta.as_ref().is_some_and(|m| m.unchanged)
        }
        Answer::Unchanged => false,
        _ => return None,
    };
    let host = goodfetch_frontier::Url::parse(&attempt.leased.crawl_request.url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_default();
    if host.is_empty() {
        return None;
    }
    Some(attempt_outcome::ClaimJudgement {
        host,
        domain_key: row.domain_key.clone(),
        changed,
        is_revisit: row.visits > 1,
        thresholds: fetching.sitemap.lastmod_trust,
    })
}

/// Computes the updated [`RevisitRow`] for a revisit ending `gone` or `failed`
/// (ADR 0139), or `None` for other endings.
fn planned_unsuccessful_revisit(
    run: &CrawlRun,
    read: Read,
    fetching: &Fetching<'_>,
    attempt: &Attempt,
    prev_row: Option<&RevisitRow>,
    previous: goodfetch_frontier::revisit::PreviousState,
    now_ms: u64,
) -> Option<RevisitRow> {
    let request = &attempt.leased.crawl_request;
    let is_revisit = attempt.leased.is_revisit_attempt() || prev_row.is_some();
    let meta = attempt.revisit_meta.as_ref();
    match &attempt.answer {
        Answer::Gone => {
            let consecutive_gone = meta.map_or_else(
                || prev_row.map_or(1, |r| r.consecutive_gone.saturating_add(1)),
                |m| m.consecutive_gone,
            );
            Some(preserved_revisit_row(
                attempt,
                prev_row,
                previous,
                None,
                Some(now_ms),
                consecutive_gone,
                false,
            ))
        }
        Answer::Failed(failed) if is_revisit => {
            let is_blocked = matches!(failed.why(), Why::Blocked(_));
            let is_gone_status = meta.is_some_and(|m| m.gone_status);
            let reschedule = !is_blocked
                && !run.is_let_finish()
                && (failed.retryable || is_gone_status || attempt.leased.is_source());
            let on_error_ms = fetching
                .labels
                .revisit_on_error(&request.label, read.run_revisit_on_error);
            let hints = site_hints_for(
                read,
                fetching,
                &request.label,
                meta,
                attempt.leased.initial_interval_ms,
                now_ms,
            );
            let next_visit_at = reschedule.then(|| {
                let policy_due = now_ms.saturating_add(on_error_ms.max(1));
                hints
                    .floor_at_ms
                    .map_or(policy_due, |floor| policy_due.max(floor))
            });
            let consecutive_gone = if is_gone_status {
                meta.map_or(0, |m| m.consecutive_gone)
            } else {
                prev_row.map_or(0, |r| r.consecutive_gone)
            };
            Some(preserved_revisit_row(
                attempt,
                prev_row,
                previous,
                next_visit_at,
                prev_row.and_then(|r| r.last_fetched_at),
                consecutive_gone,
                prev_row.is_some_and(|r| r.at_min_floor),
            ))
        }
        Answer::Handled(handled) if handled.skipped.is_some() && is_revisit => {
            Some(clear_revisit_schedule(attempt, prev_row, previous))
        }
        Answer::Refused(_)
        | Answer::HookSkipped(_)
        | Answer::RobotsTxtUnreachable(_)
        | Answer::HopsRobotsTxtUnreachable(_)
            if is_revisit =>
        {
            Some(clear_revisit_schedule(attempt, prev_row, previous))
        }
        Answer::ClientGone | Answer::LeaseEnded if is_revisit => {
            let on_error_ms = fetching
                .labels
                .revisit_on_error(&request.label, read.run_revisit_on_error);
            let next_visit_at =
                (!run.is_let_finish()).then(|| now_ms.saturating_add(on_error_ms.max(1)));
            Some(preserved_revisit_row(
                attempt,
                prev_row,
                previous,
                next_visit_at,
                prev_row.and_then(|r| r.last_fetched_at),
                prev_row.map_or(0, |r| r.consecutive_gone),
                prev_row.is_some_and(|r| r.at_min_floor),
            ))
        }
        _ => None,
    }
}

fn clear_revisit_schedule(
    attempt: &Attempt,
    prev_row: Option<&RevisitRow>,
    previous: goodfetch_frontier::revisit::PreviousState,
) -> RevisitRow {
    preserved_revisit_row(
        attempt,
        prev_row,
        previous,
        None,
        prev_row.and_then(|r| r.last_fetched_at),
        prev_row.map_or(0, |r| r.consecutive_gone),
        prev_row.is_some_and(|r| r.at_min_floor),
    )
}

/// Computes the updated [`RevisitRow`] for a Continuous crawl attempt that is
/// committing a handled page, ending `unchanged`, `gone`, `blocked`, or
/// `skipped`, or failing a revisit (`revisit.on_error`), or `None` on batch
/// crawls, successful source reads, or unsuccessful first visits (ADR 0139).
fn planned_revisit(
    run: &CrawlRun,
    read: Read,
    state: &RunState,
    fetching: &Fetching<'_>,
    attempt: &Attempt,
    now_ms: u64,
) -> Option<RevisitRow> {
    if !read.continuous || matches!(&attempt.answer, Answer::SourceRead(_)) {
        return None;
    }
    let request = &attempt.leased.crawl_request;
    let prev_row = state
        .revisit_row(&request.id)
        .or(attempt.leased.revisit_row.as_ref());
    let previous = state
        .revisit_previous(&request.id)
        .unwrap_or(attempt.leased.revisit_previous);
    if let Some(row) =
        planned_unsuccessful_revisit(run, read, fetching, attempt, prev_row, previous, now_ms)
    {
        return Some(row);
    }
    let meta = attempt.revisit_meta.as_ref();
    let is_unchanged = match &attempt.answer {
        Answer::Unchanged => true,
        Answer::Handled(handled) if handled.skipped.is_none() => meta.is_some_and(|m| m.unchanged),
        _ => return None,
    };
    let policy = fetching
        .labels
        .revisit_policy(&request.label, &read.run_revisit_policy);
    let visit_result = if is_unchanged {
        VisitResult::Unchanged
    } else {
        VisitResult::Changed
    };
    let hints = site_hints_for(
        read,
        fetching,
        &request.label,
        meta,
        attempt.leased.initial_interval_ms,
        now_ms,
    );
    let scheduled = if run.is_let_finish() {
        None
    } else {
        revisit::next_visit(policy, previous, visit_result, hints, now_ms)
    };
    let meta = attempt.revisit_meta.as_ref();
    let (etag, last_modified, signature, last_tier) =
        if matches!(&attempt.answer, Answer::Unchanged) {
            // RFC 9110 §15.4.5: a 304 updates validators if present, otherwise keeps stored ones.
            (
                meta.and_then(|m| m.etag.clone())
                    .or_else(|| prev_row.and_then(|r| r.etag.clone())),
                meta.and_then(|m| m.last_modified.clone())
                    .or_else(|| prev_row.and_then(|r| r.last_modified.clone())),
                meta.and_then(|m| m.signature.clone())
                    .or_else(|| prev_row.and_then(|r| r.signature.clone())),
                meta.and_then(|m| m.tier.as_ref().map(|t| t.as_str().to_owned()))
                    .or_else(|| prev_row.and_then(|r| r.last_tier.clone())),
            )
        } else {
            (
                meta.and_then(|m| m.etag.clone()),
                meta.and_then(|m| m.last_modified.clone()),
                meta.and_then(|m| m.signature.clone()),
                meta.and_then(|m| m.tier.as_ref().map(|t| t.as_str().to_owned()))
                    .or_else(|| prev_row.and_then(|r| r.last_tier.clone())),
            )
        };
    Some(RevisitRow {
        work_item: request.id.clone(),
        identity: request.url.clone(),
        domain_key: attempt.leased.waiting.key.clone(),
        next_visit_at: scheduled.map(|s| s.next_visit_at),
        interval_ms: scheduled.map(|s| s.interval_ms),
        last_fetched_at: Some(now_ms),
        last_changed_at: if is_unchanged {
            prev_row.and_then(|r| r.last_changed_at)
        } else {
            Some(now_ms)
        },
        signature,
        etag,
        last_modified,
        visits: previous.visits.saturating_add(1),
        changes: if is_unchanged {
            previous.changes
        } else {
            previous.changes.saturating_add(1)
        },
        consecutive_gone: 0,
        last_tier,
        at_min_floor: scheduled.is_some_and(|s| s.clamped_at_min),
        floor_at_ms: hints.floor_at_ms,
    })
}

struct CompletedArgs<'a> {
    run: &'a CrawlRun,
    admission: &'a mut Admission,
    servers: &'a mut [Serving],
    state: &'a mut RunState,
    fetching: &'a Fetching<'a>,
    websub: Option<&'a mut websub::WebSubManager>,
    written: CompletedSettlement,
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
async fn completed(args: CompletedArgs<'_>) {
    let CompletedArgs {
        run,
        admission,
        servers,
        state,
        fetching,
        websub,
        written: CompletedSettlement {
            settlings,
            finished,
        },
    } = args;
    let mut again = Vec::with_capacity(finished.len());
    let mut keyed = Vec::new();
    let mut lastmod_generated = false;
    let mut discovered_hubs = Vec::new();
    for (outcome, settling) in finished.into_iter().zip(&settlings) {
        servers[settling.server].in_flight -= 1;
        if let Some((revisit_row, outcome_kind)) = outcome.revisit {
            state.record_revisit(
                outcome.leased.clone(),
                revisit_row,
                outcome_kind,
                outcome.commits,
            );
        } else if outcome.leased.is_revisit {
            state.revisit_unsuccessful(&outcome.leased.crawl_request.id);
        }
        for row in outcome.brought_forward {
            state.bring_revisit_forward(row, outcome.commits);
        }
        state.forget_revisits(&outcome.forgotten_work_items);
        if let Some(hub) = outcome.discovered_hub {
            discovered_hubs.push((
                outcome.leased.crawl_request.id.clone(),
                outcome.leased.crawl_request.url.clone(),
                hub,
            ));
        }
        lastmod_generated |= outcome.lastmod_generated;
        state.settled(outcome.leased, outcome.again, outcome.commits);
        keyed.extend(state.added(outcome.keyed, outcome.commits));
        again.push(outcome.again);
        state.changed(outcome.changed);
    }
    if let Some(router) = state.partition_router() {
        for settling in &settlings {
            router.on_finish_fetch(&settling.waiting.key);
        }
    }
    if let Some(ws) = websub {
        let http = fetching.http.cloned().map(std::sync::Arc::new);
        let now_ms = now_ms_of(run);
        for (work_item, topic, hub) in discovered_hubs {
            ws.on_hub_discovered(run, http.clone(), &work_item, &topic, hub, now_ms)
                .await;
        }
    }
    if lastmod_generated {
        let _ = run
            .warnings()
            .warn_once_deferred(RunWarning {
                code: LASTMOD_GENERATED.to_owned(),
                message: "At least one sitemap file carried the same <lastmod> date on 90 % or more of its entries (at least 10 entries), so its dates were ignored as generated at build time.".to_owned(),
                sessions: Vec::new(),
                folder: None,
            })
            .await;
    }
    let ended = settlings
        .iter()
        .map(|settling| settling.waiting.id.as_str());
    show_counted(run, state, &fetching.in_flight, ended).await;
    returned(run, admission, settlings.into_iter().zip(again)).await;
    for waiting in keyed {
        admission.enqueue(waiting);
    }
    journal(run, state, admission).await;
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
        let chosen = tier_choice_update(run, state, &mut attempt);
        if let Some((raced, latency)) = attempt.raced.take() {
            state.time(&raced.label, &raced.domain_key, latency);
        }
        if let Answer::ClientGone = attempt.answer {
            servers[attempt.server].gone = true;
        }
        let waiting = attempt.leased.waiting.clone();
        let replaying = run.is_replaying();
        let domain = if replaying {
            goodfetch_engine::admission::Ended::Done
        } else {
            domain_ending(
                &attempt.answer,
                attempt.document.as_ref(),
                run.identity().clock().now(),
                run.identity().clock().wall(),
            )
        };
        if attempt.moved {
            state.moved_to_browser(&waiting.key);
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
        let now = run.identity().clock().wall();
        let (changes, escalate_retry) = state.settle_sessions(
            AttemptSessions {
                session: &attempt.session,
                escalated: attempt.escalated.as_ref(),
                transport: attempt.transport.as_ref(),
                site_files: attempt.site_files.as_ref(),
                transport_answered: attempt.transport_answered,
            },
            &waiting,
            effect,
            &read.pool,
            now,
        );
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
                    .unwrap_or_else(|| run.identity().clock().wall()),
                read.longest_wait,
            )
        };
        settlings.push(Settling {
            server: attempt.server,
            waiting,
            domain_key: attempt.domain_key.clone(),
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
            domain_key,
            domain,
            held,
            ..
        } = settling;
        let effective_key = domain_key.as_deref().unwrap_or(&waiting.key);
        if let Some(asked) = held {
            let clock = run.identity().clock();
            if let Ok(wait) = asked.duration_since(clock.wall()) {
                admission.refuse(effective_key, clock.now() + wait, asked);
            }
        }
        admission
            .ended(
                &waiting.id,
                &waiting.key,
                domain_key.as_deref(),
                run.identity().clock().now(),
                domain,
            )
            .await;
        if again == Again::Retried {
            count_retry(run.identity());
        }
        if !matches!(again, Again::Not) {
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
    labels: &labels::Declared,
) -> Option<(Admission, RunState)> {
    match open(run, settings, arrivals, labels).await {
        Ok((admission, (pool, opening), stored)) => Some((
            admission,
            RunState::owned(
                pool,
                choices,
                opening,
                stored,
                run.identity().owner().state_owner(),
            ),
        )),
        Err(error) => {
            tracing::error!(%error, run_id = %run.identity().id(), "the crawl's admission could not open");
            run.end(failed(run.identity(), &error)).await;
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
    labels: &labels::Declared,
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
        recorder: run.recorder(),
    };
    let stored = Stored::new(
        run.state().clone(),
        within,
        (
            admission.keys(),
            run.identity().clock(),
            run.fork_entropy().await,
        ),
        run.identity().metrics(),
    );
    stored
        .key_unkeyed(&mut admission, Unkeyed::Opening)
        .await
        .map_err(|error| error.to_string())?;
    // As the crawl opens it has claimed nothing: the run file holds every
    // pending work item. Keep durably `draining_out` domains fenced and out of
    // Admission so a resumed source never concurrently fetches a domain that
    // was already activated on a receiver (#4475, #4502).
    let invariants = &arrivals.invariants;
    let has_draining = invariants.has_draining_out();
    if has_draining {
        for domain in invariants.draining_out_domains() {
            admission.fence_key(&domain);
        }
    }
    for waiting in stored
        .waiting(None, admission.bound(), false)
        .await
        .map_err(|error| error.to_string())?
    {
        if has_draining && invariants.is_draining_out(&waiting.key) {
            continue;
        }
        admission.enqueue(waiting);
    }
    let continuous: bool = resolved.get(&CRAWL_CONTINUOUS);
    let (pool, opening) = stored
        .open(run.fork_entropy().await, continuous)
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
    let pool = pool
        .with_ladder(ladder)
        .with_exempt_pools(labels.exempt_pools(resolved));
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
    if let Err(error) = run.warnings().warn(warning).await {
        tracing::warn!(%error, run_id = %run.identity().id(), "the warning of a Session rotating within a block was not kept");
    }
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
    reserved_bytes: Vec<goodfetch_fetch_tier::AttemptBytes>,
    pooled: &mut Pooled<'_>,
) -> Result<Vec<Drawn>, StateError> {
    let room = reserved_bytes.len();
    let now = run.identity().clock().now();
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
            .charging()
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
    if pooled.fetching.continuous && ids.len() < room && pooled.state.has_queued_revisits() {
        warn_domains_behind(run, admission, pooled.state, now).await;
    }
    if !refused.is_empty() {
        // Each ended in a batch a read may not see yet.
        let unsent: Vec<String> = refused
            .iter()
            .map(|(admitted, _)| admitted.id.clone())
            .collect();
        let ran = end_unsent(run.identity(), pooled.state, admission, refused).await?;
        pooled.state.changed(ran.answer);
        pooled
            .state
            .gone(unsent.into_iter().map(|id| (id, ran.commits)));
        show_counted(run, pooled.state, &pooled.fetching.in_flight, []).await;
    }
    let asked: Vec<(String, String)> = ids.into_iter().zip(keys).collect();
    let drawn = if asked.is_empty() {
        drop(reserved_bytes);
        Vec::new()
    } else {
        leased_and_drawn(run, charges, asked.clone(), reserved_bytes, pooled).await?
    };
    // A work item a rule learned later merged after the gate took it is
    // no longer pending: it gives its domain's turn back unsent.
    for (id, key) in &asked {
        if !drawn
            .iter()
            .any(|drawn| drawn.leased.crawl_request.id == *id)
            && !pooled.state.waits_to_draw(id)
        {
            admission.ended(id, key, None, now, Ended::Done).await;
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
    reserved_bytes: Vec<goodfetch_fetch_tier::AttemptBytes>,
    pooled: &mut Pooled<'_>,
) -> Result<Vec<Drawn>, StateError> {
    let drawing = drawing(run, pooled);
    pooled
        .state
        .lease(run.charging(), charges, asked, reserved_bytes, &drawing)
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
    std::iter::from_fn(|| run.governor().share().try_admit(WorkKind::Http))
        .take(room)
        .collect()
}

/// At most `reserved_bytes.len()` work items to start now, each with its
/// Sessions drawn: while any leased waits for a Session of the browser client
/// to have room or for a browser-page place, those drawn again, in their turn;
/// else those [`admit`] admits now (#2178).
async fn served(
    run: &CrawlRun,
    admission: &mut Admission,
    reserved_bytes: Vec<goodfetch_fetch_tier::AttemptBytes>,
    pooled: &mut Pooled<'_>,
) -> Result<Vec<Drawn>, StateError> {
    if pooled.state.undrawn() == 0 {
        return admit(run, admission, reserved_bytes, pooled).await;
    }
    let drawing = drawing(run, pooled);
    Ok(pooled.state.redraw(&drawing, reserved_bytes))
}

/// What the Run's settings say of a draw in `pooled`, at the Run's wall
/// clock now.
fn drawing<'a>(run: &'a CrawlRun, pooled: &Pooled<'a>) -> Drawing<'a> {
    let fetching = pooled.fetching;
    Drawing {
        labels: &fetching.labels,
        settings: pooled.settings,
        run_tier: fetching.run_tier.clone(),
        http_from: fetching.http_from,
        wall_test: fetching.wall_test,
        races: fetching.races,
        hooks: &fetching.hooks,
        reads_site_files: fetching.http.is_some()
            && pooled
                .handing
                .site_preferences
                .reads_robots_txt(goodfetch_fetch_tier::Request::CrawlRequest),
        wall: (run.identity().clock().wall(), wall_ms(run.identity())),
        places: run.governor().share(),
    }
}

/// Writes what the gate changed into the run file.
async fn journal(run: &CrawlRun, state: &RunState, admission: &mut Admission) {
    let clock = run.identity().clock();
    if let Some(journal) = admission.journal(clock.wall(), clock.now())
        && let Err(error) = state.journal(journal).await
    {
        tracing::warn!(%error, run_id = %run.identity().id(), "the crawl's per-domain queues were not journaled");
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
    /// Whether this attempt appended bytes to the Run's WARC output that must
    /// be rolled back if SQLite does not commit it.
    wrote_warc: bool,
    /// Revisit row and outcome written with this attempt if it settles (ADR 0139).
    revisit: Option<(RevisitRow, crate::work_items::CountedAs)>,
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
    revisit: Option<(RevisitRow, crate::work_items::CountedAs)>,
    brought_forward: Vec<RevisitRow>,
    forgotten_work_items: Vec<String>,
    lastmod_generated: bool,
    discovered_hub: Option<goodfetch_frontier::Url>,
}

/// Queues `attempt`'s outcome as one job of the run state's writer (ADR
/// 0138), with what its Session's score changed and its tier choice,
/// `scored`: its Records committed once while its lease holds, its
/// links admitted and keyed, or its handler's skip, its block, or its work
/// item retried or failed, under `policy`, its Label's own, with no retry when its
/// failure's site asked for a time further away than the Run waits
/// (`held`), or its sitemap's entries admitted and keyed, the fetch ended
/// with no outcome (ADR 0093).
/// Builds the `handler_lost` failure for an expired lease, naming the Resource
/// governor admission wait in its message and details when the lease ran out
/// during one (ADR 0040).
fn handler_lost_failure(waiting_for_admission: Option<WorkKind>) -> Failure {
    let Some(kind) = waiting_for_admission else {
        return Failure::new(HANDLER_LOST.name, HANDLER_LOST.description);
    };
    let mut failure = Failure::new(
        HANDLER_LOST.name,
        &format!(
            "The attempt's lease ran out while waiting for the Resource governor's `{}` admission.",
            kind.as_str()
        ),
    )
    .with_fix(
        "Close open pages before opening another, or raise `governor.browser_page.floor` or `governor.pressure`.",
    );
    failure.details.insert(
        "reason".to_owned(),
        Value::String("waiting_for_admission".to_owned()),
    );
    failure.details.insert(
        "work_kind".to_owned(),
        Value::String(kind.as_str().to_owned()),
    );
    failure
}

#[derive(Clone, Copy)]
struct OutcomeTarget<'a> {
    run: &'a std::sync::Arc<CrawlRun>,
    file: &'a OutcomeWriter,
    policy: CrawlPolicy,
}

struct AttemptLease {
    leased: Leased,
    lease: WorkItemLease,
}

struct PlannedOutcome {
    scored: Scored,
    revisit: Option<RevisitRow>,
    claim_judgement: Option<attempt_outcome::ClaimJudgement>,
    source_options: Option<attempt_outcome::SourceReadOptions>,
}

struct QueueOutcomeArgs<'a> {
    run: &'a std::sync::Arc<CrawlRun>,
    file: &'a OutcomeWriter,
    policy: CrawlPolicy,
    held: bool,
    touch_visited: bool,
    attempt: Attempt,
    planned: PlannedOutcome,
}

#[expect(
    clippy::too_many_lines,
    reason = "maps every Answer variant into its Run-state writer Ending"
)]
async fn queue_outcome(args: QueueOutcomeArgs<'_>) -> QueuedOutcome {
    let QueueOutcomeArgs {
        run,
        file,
        policy,
        held,
        touch_visited,
        attempt,
        planned:
            PlannedOutcome {
                scored,
                revisit,
                claim_judgement,
                source_options,
            },
    } = args;
    let Attempt {
        leased,
        lease,
        answer,
        refused: transport_refused,
        discovered_feeds,
        warc_exchanges,
        waiting_for_admission,
        ..
    } = attempt;
    let (work_item, lease_epoch) = (leased.crawl_request.id.clone(), leased.lease_epoch);
    let masks = run.keys().secrets().mask().masks().clone();
    let tries = leased.tries;
    let target = OutcomeTarget { run, file, policy };
    let failure = move |failure, why: &Why, retryable| {
        retried_or_failed(policy, tries, failure, why, retryable)
    };
    let mut commits = false;
    let ended_reason = match &answer {
        Answer::Handled(CrawlRequestHandled {
            skipped: Some(_), ..
        })
        | Answer::HookSkipped(_) => "skipped",
        Answer::Handled(_) => "returned",
        Answer::LeaseEnded => "lease_lost",
        Answer::ClientGone | Answer::Released => "run_closed",
        Answer::Failed(failed) => match failed.code.as_str() {
            "retry_requested" => "retry_requested",
            "handler_failed" => "handler_failed",
            "deadline_exceeded" => "handler_timeout",
            _ => "failed",
        },
        _ => "ended",
    };
    let unsuccessful = match answer {
        Answer::Handled(CrawlRequestHandled {
            skipped: Some(skip),
            ..
        }) => Unsuccessful::Skipped {
            reason: SkipReason::Handler,
            message: Some(skip.message),
        },
        Answer::Refused(reason) => refused(reason),
        Answer::HookSkipped(message) => Unsuccessful::Skipped {
            reason: SkipReason::Hook,
            message: Some(message),
        },
        Answer::RobotsTxtUnreachable(message) | Answer::HopsRobotsTxtUnreachable(message)
            if policy.may_retry(leased.tries) =>
        {
            Unsuccessful::Retried(Failure::new(SITE_PREFERENCES_REFUSED.name, &message))
        }
        Answer::RobotsTxtUnreachable(_) | Answer::HopsRobotsTxtUnreachable(_) => {
            refused(SkipReason::RobotsTxt)
        }
        Answer::SourceRead(document) => {
            let warc_files = if run.has_warc() && !warc_exchanges.is_empty() {
                let Ok(touched) = Box::pin(run.warc_append(warc_exchanges)).await else {
                    return Box::pin(release_after_warc_failure(
                        target,
                        AttemptLease { leased, lease },
                        scored,
                    ))
                    .await;
                };
                touched
            } else {
                Vec::new()
            };
            let ending = file.source_read(
                AttemptKey::new(work_item, lease_epoch),
                *document,
                source_options.unwrap_or_default(),
            );
            return queued(
                target,
                AttemptLease { leased, lease },
                QueuedParts {
                    scored,
                    revisit: None,
                    touch_visited: false,
                    claim_judgement: None,
                    discovered_feeds: None,
                    warc_files,
                    ending,
                },
                false,
            )
            .await;
        }
        Answer::Unchanged => Unsuccessful::Unchanged,
        Answer::Gone => Unsuccessful::Gone,
        Answer::Handled(_) => {
            match lease.committing(run.state(), &masks, run.identity().point_in_time()) {
                Ok(commit) => {
                    let warc_files = if run.has_warc() && !warc_exchanges.is_empty() {
                        let Ok(touched) = Box::pin(run.warc_append(warc_exchanges)).await else {
                            return Box::pin(release_after_warc_failure(
                                target,
                                AttemptLease { leased, lease },
                                scored,
                            ))
                            .await;
                        };
                        touched
                    } else {
                        Vec::new()
                    };
                    commits = true;
                    let ending = attempt_outcome::Ending::Commit(commit);
                    let revisit = revisit.map(|row| (row, (OutcomeKind::Succeeded, String::new())));
                    let discovered_feeds =
                        file.discovered_feeds(discovered_feeds, leased.crawl_request.label.clone());
                    return queued(
                        target,
                        AttemptLease { leased, lease },
                        QueuedParts {
                            scored,
                            revisit,
                            touch_visited,
                            claim_judgement,
                            discovered_feeds,
                            warc_files,
                            ending,
                        },
                        commits,
                    )
                    .await;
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
            handler_lost_failure(waiting_for_admission),
            &Why::Other,
            HANDLER_LOST.retryable,
        ),
        Answer::Released => Unsuccessful::Released,
        Answer::Failed(failed) => unsuccessful_from_failed(
            &masks,
            policy,
            tries,
            held,
            transport_refused,
            &scored,
            *failed,
        ),
    };
    let revisit = revisit.zip(unsuccessful_revisit_outcome(&unsuccessful));
    let ending = attempt_outcome::Ending::End {
        work_item,
        lease_epoch,
        unsuccessful,
        ended_at: run.identity().point_in_time(),
    };
    lease.release_with_reason(ended_reason);
    queued(
        target,
        AttemptLease { leased, lease },
        QueuedParts {
            scored,
            revisit,
            touch_visited,
            claim_judgement,
            discovered_feeds: None,
            warc_files: Vec::new(),
            ending,
        },
        commits,
    )
    .await
}

/// Releases an attempt without committing when its WARC write failed, so
/// resuming after fixing storage retries the work item cleanly (ADR 0122).
async fn release_after_warc_failure(
    target: OutcomeTarget<'_>,
    attempt: AttemptLease,
    scored: Scored,
) -> QueuedOutcome {
    let ending = attempt_outcome::Ending::End {
        work_item: attempt.leased.crawl_request.id.clone(),
        lease_epoch: attempt.leased.lease_epoch,
        unsuccessful: Unsuccessful::Released,
        ended_at: target.run.identity().point_in_time(),
    };
    queued(
        target,
        attempt,
        QueuedParts {
            scored,
            revisit: None,
            touch_visited: false,
            claim_judgement: None,
            discovered_feeds: None,
            warc_files: Vec::new(),
            ending,
        },
        false,
    )
    .await
}

fn unsuccessful_from_failed(
    masks: &goodfetch_engine::mask::Masks,
    policy: CrawlPolicy,
    tries: u32,
    held: bool,
    transport_refused: bool,
    scored: &Scored,
    failed: AttemptFailure,
) -> Unsuccessful {
    let (why, retryable) = (failed.why().clone(), failed.retryable);
    let kept = kept_failure(masks, failed.code, &failed.message, failed.details);
    match why {
        // A refusal of the transport runs again as a sample of its
        // Label, whose comparison may move it off the transport
        // (#2419), without spending `crawl.retry.max` (ADR 0093; #1145).
        Why::Blocked(_) if transport_refused && scored.resample_release => Unsuccessful::Released,
        // Proxy-tier escalation or rotation re-admits the request on
        // the replacement Session without spending `crawl.retry.max`
        // (ADR 0021; ADR 0093; spec #600).
        Why::Blocked(_) if scored.escalate_retry => Unsuccessful::Released,
        Why::Blocked(cause) => Unsuccessful::Blocked(cause),
        _ if held => Unsuccessful::Failed(kept.with_fix(RETRY_AFTER_FIX)),
        why => retried_or_failed(policy, tries, kept, &why, retryable),
    }
}

/// The outcome recorded for a revisit row when an attempt settles via
/// `Unsuccessful`, or `None` when the attempt is retried or released.
fn unsuccessful_revisit_outcome(
    unsuccessful: &Unsuccessful,
) -> Option<crate::work_items::CountedAs> {
    match unsuccessful {
        Unsuccessful::Unchanged => Some((OutcomeKind::Unchanged, String::new())),
        Unsuccessful::Gone => Some((OutcomeKind::Gone, String::new())),
        Unsuccessful::Failed(failure) => Some((OutcomeKind::Failed, failure.code.clone())),
        Unsuccessful::Blocked(cause) => Some((OutcomeKind::Blocked, cause.as_str().to_owned())),
        Unsuccessful::Skipped { reason, .. } => {
            let name = match serde_json::to_value(reason) {
                Ok(serde_json::Value::String(name)) => name,
                _ => String::new(),
            };
            Some((OutcomeKind::Skipped, name))
        }
        Unsuccessful::Retried(_) | Unsuccessful::Released => None,
    }
}

struct QueuedParts {
    scored: Scored,
    revisit: Option<(RevisitRow, crate::work_items::CountedAs)>,
    touch_visited: bool,
    claim_judgement: Option<attempt_outcome::ClaimJudgement>,
    discovered_feeds: Option<attempt_outcome::DiscoveredFeeds>,
    warc_files: Vec<goodfetch_engine::run_trace::CommittedWarcFile>,
    ending: attempt_outcome::Ending,
}

/// Queues the outcome of `leased`'s attempt under `lease`, ending as
/// `ending` says beside `scored`, in the run state's writer's queue now.
async fn queued(
    target: OutcomeTarget<'_>,
    attempt: AttemptLease,
    parts: QueuedParts,
    commits: bool,
) -> QueuedOutcome {
    let OutcomeTarget { run, file, policy } = target;
    let AttemptLease { leased, lease } = attempt;
    let QueuedParts {
        scored,
        revisit,
        touch_visited,
        claim_judgement,
        discovered_feeds,
        warc_files,
        ending,
    } = parts;
    let wrote_warc = !warc_files.is_empty();
    let outcome = Outcome {
        scored: scored.changes,
        chosen: scored.chosen,
        revisit: revisit.as_ref().map(|(row, _)| row.clone()),
        touch_visited,
        claim_judgement,
        discovered_feeds,
        warc_files,
        ending,
    };
    let written = file.end(outcome).await;
    QueuedOutcome {
        leased,
        lease,
        run: std::sync::Arc::clone(run),
        policy,
        commits,
        wrote_warc,
        revisit,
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
    #[expect(
        clippy::too_many_lines,
        reason = "handles every Ended variant and releases the attempt lease"
    )]
    async fn finished(self, outcomes: &OutcomeWriter) -> Finished {
        let Self {
            leased,
            lease,
            run,
            policy,
            commits,
            wrote_warc,
            revisit,
            written,
        } = self;
        let written = match written.await {
            Ok(written) => written,
            Err(error) => {
                if wrote_warc {
                    run.warc_rollback().await;
                }
                let cause = error.to_string();
                if commits {
                    // Traced as a commit the run file refused.
                    if let Err(CommitError::RunState(error)) =
                        lease.committed(Err(error.run_file()))
                    {
                        tracing::warn!(%error, run_id = %run.identity().id(), "an attempt's outcome was not committed");
                    }
                } else {
                    tracing::warn!(%error, run_id = %run.identity().id(), "an attempt's outcome was not committed");
                }
                let lost = outcome_lost(&run, outcomes, policy, &leased, &cause).await;
                lease.release();
                let ((again, changed), keyed) = (lost.answer, Vec::new());
                let commits = lost.commits;
                return Finished {
                    leased,
                    keyed,
                    again,
                    changed,
                    commits,
                    revisit: None,
                    brought_forward: Vec::new(),
                    forgotten_work_items: Vec::new(),
                    lastmod_generated: false,
                    discovered_hub: None,
                };
            }
        };
        let mut finished = Finished {
            leased: leased.clone(),
            keyed: Vec::new(),
            again: Again::Not,
            changed: written.answer.changed,
            commits: written.commits,
            revisit: None,
            brought_forward: Vec::new(),
            forgotten_work_items: Vec::new(),
            lastmod_generated: false,
            discovered_hub: None,
        };
        match written.answer.ended {
            attempt_outcome::Ended::Committed(committed) => {
                let committed = lease
                    .committed(Ok(Some(committed)))
                    .expect("invariant: a commit written is committed");
                lease.release();
                crate::enqueue::links::mark_suspected(
                    run.trace(),
                    &leased.crawl_request.id,
                    &committed.suspected,
                )
                .await;
                goodfetch_engine::key_value_store::forget_files(
                    run.identity(),
                    run.state(),
                    committed.files,
                )
                .await;
                finished.keyed = committed.keyed;
                finished.revisit = revisit;
            }
            attempt_outcome::Ended::LeaseLost => {
                if wrote_warc {
                    run.warc_rollback().await;
                }
                let _ = lease.committed(Ok(None));
                lease.release();
            }
            attempt_outcome::Ended::Unsuccessful {
                ended,
                recorded,
                again,
            } => {
                if wrote_warc {
                    run.warc_rollback().await;
                }
                lease.release();
                if ended {
                    if let Some(code) = recorded {
                        record_outcome(run.identity(), &code);
                    }
                    finished.again = again;
                    finished.revisit = revisit;
                } else {
                    tracing::debug!(run_id = %run.identity().id(), work_item = %leased.crawl_request.id, "an attempt past its lease commits nothing");
                }
            }
            attempt_outcome::Ended::SitemapRead {
                added,
                revisit,
                brought_forward,
                forgotten_work_items,
                lastmod_generated,
                discovered_hub,
            } => {
                if added.is_none() && wrote_warc {
                    run.warc_rollback().await;
                }
                lease.release();
                finished.forgotten_work_items = forgotten_work_items;
                if let Some(keyed) = added {
                    finished.keyed = keyed;
                    finished.revisit =
                        revisit.map(|row| (*row, (OutcomeKind::Succeeded, String::new())));
                    finished.brought_forward = brought_forward;
                    finished.lastmod_generated = lastmod_generated;
                    finished.discovered_hub = discovered_hub;
                } else {
                    tracing::debug!(run_id = %run.identity().id(), work_item = %leased.crawl_request.id, "a sitemap's fetch past its lease reads nothing");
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
    run: &CrawlRun,
    outcomes: &OutcomeWriter,
    policy: CrawlPolicy,
    leased: &Leased,
    cause: &str,
) -> Ran<(Again, Changed)> {
    let lost = AttemptFailure::outcome_not_written(cause);
    let (why, retryable) = (lost.why().clone(), lost.retryable);
    let masks = run.keys().secrets().mask().masks().clone();
    let kept = kept_failure(&masks, lost.code, &lost.message, lost.details);
    let unsuccessful = retried_or_failed(policy, leased.tries, kept, &why, retryable);
    let ended = outcomes
        .end_lost(
            leased.attempt_key().owned(),
            unsuccessful,
            run.identity().point_in_time(),
        )
        .await;
    let Ran {
        answer: (ended, changed),
        commits,
    } = match ended {
        Ok(ran) => ran,
        Err(error) => {
            tracing::warn!(%error, run_id = %run.identity().id(), work_item = %leased.crawl_request.id, "an attempt whose outcome was not committed was not ended: its work item stays leased until the crawl's finish");
            // No job ran: its work item stays leased, out of every read.
            let (answer, commits) = ((Again::Not, Changed::default()), outcomes.commits());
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
                record_outcome(run.identity(), &code);
            }
            again
        }
        _ => Again::Not,
    };
    let answer = (again, changed);
    Ran { answer, commits }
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
async fn release(run: &CrawlRun, state: &RunState) {
    if let Err(error) = state.release().await {
        tracing::warn!(%error, run_id = %run.identity().id(), "the crawl's leases were not released");
    }
}

#[cfg(test)]
mod maintenance_write_tests {
    use std::fmt::Write as _;
    use std::sync::Arc;
    use std::time::UNIX_EPOCH;

    use goodfetch_engine::run_state::{RunState as EngineRunState, RunStateOptions};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::run::RunId;
    use goodfetch_test_support::TestEnv;
    use tracing::field::{Field, Visit};
    use tracing::{Event, Level, Metadata, Subscriber, span};

    use super::{ensure_forget_indexes_logged, prune_acknowledged_logged, stamp_unseen_logged};

    #[derive(Clone, Default)]
    struct WarningCapture {
        #[expect(
            clippy::disallowed_types,
            reason = "test-only tracing subscriber captures warning messages"
        )]
        messages: Arc<std::sync::Mutex<Vec<String>>>,
    }

    struct MessageVisitor(String);

    impl Visit for MessageVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if !self.0.is_empty() {
                self.0.push(' ');
            }
            let _ = write!(self.0, "{}={value:?}", field.name());
        }
    }

    impl Subscriber for WarningCapture {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            *metadata.level() <= Level::WARN
        }

        fn new_span(&self, _span: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }

        fn record(&self, _span: &span::Id, _values: &span::Record<'_>) {}
        fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}

        fn event(&self, event: &Event<'_>) {
            if *event.metadata().level() <= Level::WARN {
                let mut visitor = MessageVisitor(String::new());
                event.record(&mut visitor);
                self.messages.lock().unwrap().push(visitor.0);
            }
        }

        fn enter(&self, _span: &span::Id) {}
        fn exit(&self, _span: &span::Id) {}
    }

    #[test]
    fn maintenance_write_failures_emit_structured_warnings_instead_of_silent_drop() {
        let env = TestEnv::new();
        let db_path = env.folder().join("run.sqlite");
        let capture = WarningCapture::default();
        let dispatch = tracing::Dispatch::new(capture.clone());
        let run_id = RunId::parse("crawl-maint-warn").unwrap();

        goodfetch_test_support::runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            // Open a bare RunState with NO frontier/dataset tables so SQLite
            // returns genuine persistence errors for all 3 maintenance writes.
            let state =
                EngineRunState::open(db_path, &RunStateOptions::default(), Vec::new(), 1, &owner)
                    .await
                    .unwrap();

            let _guard = tracing::dispatcher::set_default(&dispatch);
            ensure_forget_indexes_logged(&state, &run_id).await;
            prune_acknowledged_logged(&state, &run_id, UNIX_EPOCH).await;
            stamp_unseen_logged(&state, &run_id, 42, "seeding").await;
            stamp_unseen_logged(&state, &run_id, 43, "forwarded_seeds").await;

            drop(state);
            owner.stop().await;
        });

        let messages = capture.messages.lock().unwrap();
        assert!(
            messages.iter().any(
                |m| m.contains("failed to create visited-identity forget indexes")
                    && m.contains("crawl-maint-warn")
            ),
            "expected forget-index warning, got: {messages:?}"
        );
        assert!(
            messages.iter().any(
                |m| m.contains("failed to prune acknowledged dataset records")
                    && m.contains("crawl-maint-warn")
            ),
            "expected prune warning, got: {messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.contains("failed to stamp unseen visited identities")
                    && m.contains("seeding")),
            "expected seeding stamp_unseen warning, got: {messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.contains("failed to stamp unseen visited identities")
                    && m.contains("forwarded_seeds")),
            "expected forwarded_seeds stamp_unseen warning, got: {messages:?}"
        );
    }
}
