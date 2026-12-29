//! Crawl delivery startup, resume recovery, admission/session-pool opening,
//! and per-Run HTTP tier setup (ADRs 0002, 0021, 0044, 0102 and 0138).

use goodfetch_dataset::Datasets;
use goodfetch_engine::CallContext;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::local_addresses::{BlockSizes, LocalAddresses, Rotation, System};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::runs::Ending;
use goodfetch_engine::settings::{Resolved, RunSettings};
use goodfetch_fetch_tier::{
    ContentTypes, FetchTiers, HopChecks, HttpFrom, HttpTier, LocalSource, RunHandOver,
};
use goodfetch_frontier::Bounds;
use goodfetch_protocol::catalog::Setting;
use goodfetch_protocol::egress::EGRESS_LOCAL_ADDRESSES;
use goodfetch_protocol::foxhound::continuous::{
    CRAWL_CONTINUOUS, REVISIT_CHANGE_CHECK, REVISIT_ON_UNCHANGED, RevisitChangeCheck,
    RevisitOnUnchanged,
};
use goodfetch_protocol::foxhound::crawl::{CRAWL_CONTENT_TYPES, HANDLER_LOST, TIMEOUT_HANDLER};
use goodfetch_protocol::foxhound::fetch::{
    FETCH_ENCODING, FETCH_SAMPLE_COUNT, FETCH_SAMPLE_REFRESH_AFTER, FETCH_TIER_RACE, SampleRefresh,
};
use goodfetch_protocol::foxhound::frontier::FRONTIER_LEARNING;
use goodfetch_protocol::foxhound::hook::CrawlHookDeclaration;
use goodfetch_protocol::foxhound::report::{
    BLOCK_CLASSIFICATION_OFF, LEARNING_OFF, PROVENANCE_OFF, RECORDS_OFF, TRAP_LINKS_OFF,
};
use goodfetch_protocol::foxhound::session_pool::ESCALATION_PROXY_KINDS;
use goodfetch_protocol::foxhound::settings::{
    DATASET_RECORDS, FETCH_BLOCK_CLASSIFICATION, PROVENANCE_LOG,
};
use goodfetch_protocol::page::proxy::{PROXY_KIND, ProxyKind};
use goodfetch_protocol::run::{EndingError, NothingDone};
use goodfetch_session_pool::{Ladder, LadderRung, LocalAddressing};

use super::attempt::run_hand_over;
use super::fetching::{
    Fetching, SitemapReadConfig, Untouched, forced_wall_test, kept_responses_for_run,
    parse_gone_after,
};
use super::{Driver, Serving, failed, warn_switched_off};
use crate::code_free::{self, CodeFree};
use crate::crawl_run::CrawlRun;
use crate::hooks::Hooks;
use crate::invariants::Invariants;
use crate::labels;
use crate::lease::Leases;
use crate::policy::{CrawlPolicy, resumed_domain_policy};
use crate::progress::{InFlight, PausedRequests};
use crate::run_state::{RunState, Stored, Unkeyed, Within};
use crate::serving::{self, Crawls, Opened, OpeningGuard};
use crate::tier_choice::{self, Sampling, TierChoices};
use crate::work_items::{self, Changed, Failure};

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

/// Shared runtime handles and per-Run declarations handed from `start` into
/// crawl delivery for both fresh starts and resumed Runs.
pub(crate) struct Launch {
    pub(crate) run: std::sync::Arc<CrawlRun>,
    pub(crate) context: CallContext,
    pub(crate) settings: RunSettings,
    pub(crate) crawls: Crawls,
    pub(crate) tiers: FetchTiers,
    pub(crate) feed_row_source: crate::feed_staging::FeedRowSource,
}

/// Opened crawl state assembled directly on a fresh start or recovered from
/// the run file during [`resume`] before entering the delivery driver.
pub(crate) struct OpenedCrawl {
    pub(crate) arrivals: Opened,
    pub(crate) labels: labels::Declared,
    pub(crate) choices: TierChoices,
    pub(crate) code_free: Option<CodeFree>,
    pub(crate) hooks: std::sync::Arc<Hooks>,
    pub(crate) untouched: Untouched,
    pub(crate) yield_policy: Option<crate::yield_check::YieldPolicy>,
}

/// Drives `launch.run`'s work items to the handler of `launch.context`'s
/// Connection, and of each Connection that `crawl.arrivals` brings, keying the
/// seeds added since whenever it says so, until each is done or the Run stops;
/// then closes the crawl in `launch.crawls`.
///
/// # Cancel safety
///
/// Run it as one of the Run's tasks to its end: dropped, it leaves its
/// leases to the next writer, which counts them as lost.
pub(crate) async fn drive(launch: Launch, crawl: OpenedCrawl) {
    let run_id = launch.run.identity().id().clone();
    if let Some(router) = crawl.arrivals.invariants.partition_router()
        && let Some(stop) = router.wait_for_start(launch.run.identity()).await
    {
        launch.run.end(Ending::Stopped(stop)).await;
        launch.crawls.close(&run_id).await;
        return;
    }
    let Some((http, interface, of_run)) = open_runtime_tier(&launch, &crawl).await else {
        return;
    };
    let resolved = launch.settings.resolved();
    let servers = vec![Serving {
        context: launch.context,
        left: None,
        in_flight: 0,
        gone: false,
    }];
    let wall_test =
        forced_wall_test(resolved, &launch.tiers, &launch.run, &servers[0].context).await;
    let (run_kept_responses, label_kept_responses) =
        kept_responses_for_run(resolved, &crawl.labels);
    let feed_staging = serving::keeps_records(launch.run.identity())
        .then(|| (launch.crawls.clone(), launch.feed_row_source));
    let state_owner = launch.run.identity().owner().state_owner();
    let paused = PausedRequests::owned(state_owner.clone());
    let fetching = Fetching {
        run: std::sync::Arc::clone(&launch.run),
        tiers: launch.tiers.clone(),
        http: Some(http),
        of_run,
        interface,
        labels: std::sync::Arc::new(crawl.labels),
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
            InFlight::with_paused(paused.clone()),
            state_owner,
        )),
        paused,
        untouched: crawl.untouched,
        code_free: crawl.code_free.map(std::sync::Arc::new),
        hooks: crawl.hooks,
        asking: crawl.arrivals.asking.clone(),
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
        feed_staging,
    };
    let choices = crawl.choices.sampled_as(sampling(resolved));
    let sweep = SweepRun {
        tiers: launch.tiers,
        run_id: run_id.clone(),
    };
    if let Some(mut driver) = Driver::open(
        launch.run,
        servers,
        crawl.arrivals,
        launch.settings,
        choices,
        fetching,
        crawl.yield_policy,
    )
    .await
    {
        Box::pin(driver.run()).await;
    }
    drop(sweep);
    launch.crawls.close(&run_id).await;
}

/// Opens the Run's shared HTTP tier and prepares per-Run indexes, warnings,
/// invariants, and shared hand-over state before entering delivery.
async fn open_runtime_tier(
    launch: &Launch,
    crawl: &OpenedCrawl,
) -> Option<(HttpTier, Option<String>, std::sync::Arc<RunHandOver>)> {
    let resolved = launch.settings.resolved();
    // Its pages' formats find their Filter lists loaded, or loading, at
    // its first document (#2688); a code-free crawl that reads no format
    // never loads them for its pages (#2573). A program's handler may read
    // any format of any page.
    if crawl.code_free.as_ref().is_none_or(CodeFree::reads_formats) {
        launch.run.prepare_served_formats(&launch.tiers);
    }
    // One HTTP tier for the Run, so its hops share connections (#763); the
    // navigation gate fetches robots.txt on it too, from the first
    // Session's local addresses under `egress.local_addresses` (ADR 0044).
    let interface = local_interface(resolved);
    let http = open_http_tier(
        &launch.tiers,
        &launch.run,
        &launch.context,
        resolved,
        interface.as_ref(),
        &launch.crawls,
    )
    .await?;
    let of_run = prepare_delivery_run(
        &launch.run,
        resolved,
        &crawl.arrivals,
        &crawl.labels,
        Some(&http),
    )
    .await;
    Some((http, interface, of_run))
}

/// Prepares per-Run indexes, warnings, invariants, and shared hand-over state
/// once before entering the delivery loop.
async fn prepare_delivery_run(
    run: &std::sync::Arc<CrawlRun>,
    resolved: &Resolved,
    arrivals: &Opened,
    labels: &labels::Declared,
    http: Option<&HttpTier>,
) -> std::sync::Arc<RunHandOver> {
    warm_search_index(run).await;
    warn_all_switched_off(run, resolved, labels).await;
    arrivals
        .invariants
        .prepare((run.identity(), run.state()), &work_items::SITEMAP_READ)
        .await;
    // What every attempt hands over alike, built once (ADR 0138), with
    // how its redirect hops ask the loop (ADR 0142).
    let hops: std::sync::Arc<dyn HopChecks> = std::sync::Arc::new(arrivals.asking.clone());
    run_hand_over(run, resolved, http, &arrivals.egress, hops).await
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

/// Where `run`'s leases are granted, each attempt staging in the crawl's
/// staging, and its commit keying the work items it adds as `admission`'s
/// gate keys them; each handler call sent under a lease waits under the
/// Run's `timeout.handler`, resolved once here.
pub(super) fn leases_of(
    run: &CrawlRun,
    arrivals: &Opened,
    state: &RunState,
    yield_policy: Option<crate::yield_check::YieldPolicy>,
) -> Leases {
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
    .keyed_by(state.keys().clone())
    .with_yield_policy(yield_policy)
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

/// Drives a resumed crawl (ADRs 0002 and 0102), its bounds recorded again
/// from its settings (an unreadable path budget fails it) and its Labels'
/// tier choices read again from its run file: each attempt its
/// committed state shows in flight, whose engine stopped without settling
/// it, counts as `handler_lost` against `crawl.retry.max` and is retried or
/// failed, then delivery goes on from the committed state, so the work
/// since that state is redone. Its domain policy is read again from its
/// settings; one that cannot be read admits no seed or enqueue. Its Hooks
/// in code are `launch.hooks`, those the start that resumed it declared, never
/// kept in its run file (ADR 0104).
///
/// # Cancel safety
///
/// As [`drive`]'s.
pub(crate) async fn resume(
    launch: Launch,
    hooks: Vec<CrawlHookDeclaration>,
    opening: OpeningGuard,
) {
    let policy = CrawlPolicy::of(launch.settings.resolved());
    let retry_max = policy.retry_max;
    let resumed_at = launch.run.identity().point_in_time();
    let recovered = match recover_resumed_state(
        &launch.run,
        &launch.settings,
        retry_max,
        resumed_at,
    )
    .await
    {
        Err(error) => {
            tracing::error!(%error, run_id = %launch.run.identity().id(), "the resumed crawl's work items could not be recovered");
            launch.run.end(failed(launch.run.identity(), &error)).await;
            return;
        }
        Ok(recovered) => recovered,
    };
    let labels = labels::Declared::of(
        &recovered.declared,
        recovered.fragments,
        launch.settings.resolved(),
    )
    .unwrap_or_else(|error| {
        tracing::warn!(%error, run_id = %launch.run.identity().id(), "the resumed crawl's Labels no longer read; its requests take the Run's tier and pool");
        labels::Declared::none(launch.settings.resolved())
    });
    let invariants = recovered
        .invariants
        .with_avoid_trap_links(labels.trap_links_avoidance(launch.settings.resolved()));
    record_resume_warnings(
        &launch.run,
        recovered.left,
        recovered.recovered_leases,
        recovered.has_scheduled_revisits,
    )
    .await;
    let replaying = launch
        .context
        .engine()
        .recordings()
        .is_replaying(launch.run.identity().id());
    let egress = resumed_domain_policy(
        launch.settings.resolved(),
        launch.run.identity().id(),
        replaying,
    );
    let invariants =
        invariants.with_partition_router(launch.crawls.router(launch.run.identity().id()));
    let arrivals = launch
        .crawls
        .open(&launch.run, egress, invariants, recovered.datasets)
        .await;
    let code_free = CodeFree::of(
        recovered.code_free,
        &launch.crawls,
        &launch.tiers,
        launch.run.identity(),
    );
    // Each stage's chain is built once, as the Run opens (ADR 0104, ADR 0140).
    let hooks = std::sync::Arc::new(Hooks::of(
        hooks,
        launch.settings.resolved(),
        labels.hook_timeouts(),
        launch.run.identity().metrics().counted_work(),
    ));
    // Compile the Run's untouched-page and served-call selectors once, as the
    // Run opens, before any page or replay begins (ADRs 0138 and 0140).
    let untouched = Untouched::of(&launch.run, &labels, code_free.as_ref());
    opening.finish();
    Box::pin(drive(
        launch,
        OpenedCrawl {
            arrivals,
            labels,
            choices: recovered.choices,
            code_free,
            hooks,
            untouched,
            yield_policy: recovered.yield_policy,
        },
    ))
    .await;
}

struct RecoveredResumedState {
    left: u64,
    recovered_leases: u64,
    has_scheduled_revisits: bool,
    declared:
        std::collections::BTreeMap<String, goodfetch_protocol::foxhound::crawl::LabelDeclaration>,
    fragments: labels::Fragments,
    choices: tier_choice::TierChoices,
    code_free: Option<code_free::CodeFreeCrawl>,
    datasets: Datasets,
    invariants: Invariants,
    yield_policy: Option<crate::yield_check::YieldPolicy>,
}

async fn recover_resumed_state(
    run: &CrawlRun,
    settings: &RunSettings,
    retry_max: u32,
    resumed_at: std::time::SystemTime,
) -> Result<RecoveredResumedState, String> {
    let bounds = Bounds::of_settings(settings.resolved());
    let resolved = settings.resolved().clone();
    let lost = Failure::new(HANDLER_LOST.name, HANDLER_LOST.description);
    let (
        left,
        recovered_leases,
        has_scheduled_revisits,
        raw_labels,
        fragments,
        choices,
        code_free,
        datasets,
        invariants,
        yield_policy,
    ) = run
        .state()
        .write(move |connection| {
            bounds.record(connection)?;
            goodfetch_frontier::payload::record_max_size(connection, &resolved)?;
            // The crawl's Run state opens after this job, and counts its
            // requests on from what the run file then holds.
            let recovered = &mut Changed::default();
            let recovered_leases =
                work_items::recover_leases(connection, &lost, retry_max, resumed_at, recovered)?;
            if recovered_leases > 0 && crate::batch_ledger::is_batch_run(connection)? {
                crate::batch_ledger::record_missing_outcomes(connection)?;
            }
            let fragments = labels::Fragments::read(connection)?;
            let invariants = Invariants::read(connection, fragments.clone())?;
            invariants.configure_continuous(&resolved);
            let has_scheduled_revisits = resolved.get::<bool>(&CRAWL_CONTINUOUS)
                && goodfetch_frontier::revisit::earliest_due(connection)?.is_some();
            let yield_policy = crate::yield_check::YieldPolicy::read_from_run_row(connection)?;
            Ok((
                work_items::left(connection)?,
                recovered_leases,
                has_scheduled_revisits,
                labels::read_raw(connection)?,
                fragments,
                tier_choice::read(connection)?,
                code_free::read(connection)?,
                Datasets::read(connection)?,
                invariants,
                yield_policy,
            ))
        })
        .await
        .map_err(|error| error.to_string())?;
    let declared = labels::open_raw(raw_labels, run.keys()).await?;
    Ok(RecoveredResumedState {
        left,
        recovered_leases,
        has_scheduled_revisits,
        declared,
        fragments,
        choices,
        code_free,
        datasets,
        invariants,
        yield_policy,
    })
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

/// Opens the Run's admission and its Run state, which starts from the
/// Session pool the run file holds and from `choices`, and admits within
/// what `arrivals` opened the crawl with, or ends the Run as failed when
/// they could not open.
pub(super) async fn opened(
    run: &CrawlRun,
    settings: &RunSettings,
    choices: TierChoices,
    arrivals: &Opened,
    labels: &labels::Declared,
) -> Option<RunState> {
    match open(run, settings, choices, arrivals, labels).await {
        Ok(state) => Some(state),
        Err(error) => {
            tracing::error!(%error, run_id = %run.identity().id(), "the crawl's admission could not open");
            run.end(failed(run.identity(), &error)).await;
            None
        }
    }
}

/// Opens the Run's admission through `goodfetch-engine`'s ADR 0087 `Gates`
/// seam, keys any unkeyed pending work items, opens the Session pool and
/// in-memory caches, transfers `Admission` ownership into [`RunState`], and
/// seeds the per-domain queues while fencing durably `draining_out` domains.
async fn open(
    run: &CrawlRun,
    settings: &RunSettings,
    choices: TierChoices,
    arrivals: &Opened,
    labels: &labels::Declared,
) -> Result<RunState, String> {
    let resolved = settings.resolved();
    let admission = run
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
        .key_all_unkeyed(Unkeyed::Opening)
        .await
        .map_err(|error| error.to_string())?;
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
    let mut state = RunState::owned(
        admission,
        pool,
        choices,
        opening,
        stored,
        run.identity().owner().state_owner(),
    );
    // As the crawl opens it has claimed nothing: the run file holds every
    // pending work item. Keep durably `draining_out` domains fenced and out of
    // Admission so a resumed source never concurrently fetches a domain that
    // was already activated on a receiver (#4475, #4502).
    state
        .open_queues()
        .await
        .map_err(|error| error.to_string())?;
    Ok(state)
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
