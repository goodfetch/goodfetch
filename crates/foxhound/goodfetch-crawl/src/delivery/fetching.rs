//! Per-Run fetch settings, untouched-page readers, and per-attempt fetch
//! hand-over assembly for a crawl's delivery (ADRs 0040, 0044, 0048, 0110,
//! 0138 and 0139).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use goodfetch_engine::CallContext;
use goodfetch_engine::admission::SecondCopies;
use goodfetch_engine::governor::Permit;
use goodfetch_engine::lease::LeaseCheck;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::Resolved;
use goodfetch_fetch_tier::{
    AttemptBytes, ConditionalRevisit, ContentTypes, FetchAdmission, FetchTiers, HandOver, HttpFrom,
    HttpTier, KeptResponsesConfig, LocalSource, PooledSession, ReservedSend, RobotsTxtFetch,
    RunHandOver, RunTier, TierChoice, UntouchedDemand, UntouchedReaders,
};
use goodfetch_frontier::lastmod_trust::TrustThresholds;
use goodfetch_frontier::revisit::SiteHintSwitches;
use goodfetch_protocol::foxhound::continuous::{
    CRAWL_CONTINUOUS, CRAWL_CONTINUOUS_FORGET_AFTER, CRAWL_CONTINUOUS_MAX_ENTRY_AGE,
    CRAWL_SITEMAP_LASTMOD_TRUST_MIN_CLAIMS, CRAWL_SITEMAP_LASTMOD_TRUST_MIN_PRECISION,
    CRAWL_SITEMAP_LASTMOD_TRUST_WINDOW, CRAWL_SITEMAP_NEWS_REVISIT, CRAWL_SITEMAP_READ_LASTMOD,
    CRAWL_SITEMAP_REVISIT, CRAWL_SYNDICATION_DISCOVER, CRAWL_SYNDICATION_REVISIT,
    LASTMOD_TRUST_DEFAULT_MIN_CLAIMS, LASTMOD_TRUST_DEFAULT_MIN_PRECISION,
    LASTMOD_TRUST_DEFAULT_WINDOW, LastmodHint, REVISIT_ADAPTIVE_DEFAULT_RATE_CHANGED,
    REVISIT_ADAPTIVE_DEFAULT_RATE_UNCHANGED, REVISIT_CHANGE_CHECK, REVISIT_GONE_AFTER,
    REVISIT_ON_ERROR, REVISIT_POLICY, REVISIT_SITE_HINTS_CACHE_CONTROL,
    REVISIT_SITE_HINTS_CHANGEFREQ, REVISIT_SITE_HINTS_EXPIRES, REVISIT_SITE_HINTS_LASTMOD,
    REVISIT_SITE_HINTS_PRIORITY, REVISIT_SITE_HINTS_RETRY_AFTER,
    REVISIT_SITE_HINTS_SY_UPDATE_PERIOD, REVISIT_SITE_HINTS_TTL, RevisitChangeCheck,
    RevisitOnUnchanged, RevisitPolicy, SITEMAP_NEWS_DEFAULT_INITIAL_MS,
    SITEMAP_NEWS_DEFAULT_MAX_MS, SITEMAP_NEWS_DEFAULT_MIN_MS,
};
use goodfetch_protocol::foxhound::crawl::CRAWL_CONTENT_TYPES;
use goodfetch_protocol::foxhound::fetch::{
    DEFAULT_KEPT_RESPONSES_MAX_SIZE, FETCH_BACKEND, FETCH_ENCODING, FETCH_KEPT_RESPONSES_MAX_SIZE,
    FETCH_KEPT_RESPONSES_URLS, FetchTier, KeptResponseUrl,
};
use goodfetch_protocol::foxhound::session_pool::ServingSession;
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::page::request::SecretHeader;
use goodfetch_protocol::settings::page_check::PageCheck;
use goodfetch_protocol::settings::{CLEAN_UP_FOLLOW_LATEST, CONSENT_HANDLING};
use goodfetch_session_pool::{PoolSettings, SendsFrom};

use super::attempt::{
    self, Escalating, Handling, Tiering, TransportSession, handler_lease, leased_count,
};
use super::pages::Start;
use super::watch::Watch;
use crate::code_free::{self, CodeFree};
use crate::crawl_run::CrawlRun;
use crate::hooks::Hooks;
use crate::labels;
use crate::lease::WorkItemLease;
use crate::policy::CrawlPolicy;
use crate::progress::{PausedRequests, SharedInFlight};
use crate::run_state::{Asking, Chosen, Drawing, Drawn, DrawnSession, Local, RunState};
use crate::tier_choice::{AttemptPlan, ForcedWallTest};
use crate::tier_race::Raced;
use crate::work_items::Leased;

/// Resolves the non-empty kept-responses config for `label` over the Run's
/// compiled config (ADR 0110).
fn resolve_kept_config(
    run_kept: &KeptResponsesConfig,
    label_kept: &BTreeMap<String, KeptResponsesConfig>,
    label: &str,
) -> Option<KeptResponsesConfig> {
    let config = label_kept.get(label).unwrap_or(run_kept);
    (!config.is_empty()).then(|| config.clone())
}

struct HandOverParts<'a> {
    of_run: std::sync::Arc<RunHandOver>,
    crawl_request: String,
    lease_epoch: u64,
    domain_key: String,
    second_copies: SecondCopies,
    lease: std::sync::Arc<dyn LeaseCheck>,
    fetch_admission: FetchAdmission,
    reserved_send: ReservedSend,
    label: &'a str,
    labels: &'a labels::Declared,
    run_encoding: Option<&'a str>,
    run_content_types: &'a ContentTypes,
    untouched: std::sync::Arc<UntouchedReaders>,
    kept_config: Option<KeptResponsesConfig>,
    warc: Option<goodfetch_fetch_tier::WarcCapture>,
    site_files: Option<RobotsTxtFetch>,
    conditional_revisit: Option<ConditionalRevisit>,
    attempt_bytes: AttemptBytes,
}

/// Canonical per-attempt [`HandOver`] builder shared between live crawl
/// delivery ([`Fetching::prepare`]) and single-attempt test execution
/// ([`single_attempt_hand_over`]) (Spec #5186, #5194).
fn build_hand_over(parts: HandOverParts<'_>) -> (std::sync::Arc<HandOver>, BTreeSet<u16>) {
    let overrides =
        parts
            .labels
            .hand_over_settings(parts.label, parts.run_encoding, parts.run_content_types);
    let handle_statuses = parts
        .labels
        .handle_statuses(parts.label, &parts.of_run.following.handled);
    let hand_over = std::sync::Arc::new(HandOver {
        of_run: parts.of_run,
        crawl_request: parts.crawl_request,
        lease_epoch: parts.lease_epoch,
        domain_key: parts.domain_key,
        second_copies: parts.second_copies,
        lease: parts.lease,
        fetch_admission: parts.fetch_admission,
        reserved_send: parts.reserved_send,
        page_check: overrides.page_check,
        extractor: overrides.extractor,
        encoding: overrides.encoding,
        content_types: overrides.content_types,
        handle_statuses: handle_statuses.clone(),
        untouched: parts.untouched,
        capture: None,
        kept_config: parts.kept_config,
        kept_responses: None,
        warc: parts.warc,
        site_files: parts.site_files,
        conditional_revisit: parts.conditional_revisit,
        label_settings: overrides.label_settings,
        secret_headers: BTreeMap::new(),
        browser_stop: goodfetch_fetch_tier::BrowserStop::default(),
        browser_chain: goodfetch_fetch_tier::BrowserChain::default(),
        attempt_bytes: parts.attempt_bytes,
        navigation_cancelled: None,
    });
    (hand_over, handle_statuses)
}

/// Inputs for building a canonical single-attempt [`HandOver`] for
/// `crawl.run_handler` and `crawl.run_hook` (Spec #5186, #5194).
pub(crate) struct SingleAttemptHandOverArgs<'a> {
    pub(crate) run: &'a CrawlRun,
    pub(crate) of_run: std::sync::Arc<RunHandOver>,
    pub(crate) settings: &'a Resolved,
    pub(crate) labels: &'a labels::Declared,
    pub(crate) label: &'a str,
    pub(crate) request_id: &'a str,
    pub(crate) lease_epoch: u64,
    pub(crate) url: &'a str,
    pub(crate) second_copies: SecondCopies,
    pub(crate) lease: std::sync::Arc<dyn LeaseCheck>,
    pub(crate) secret_headers: BTreeMap<String, SecretHeader>,
}

/// Builds a canonical [`HandOver`] for a single-attempt test call using the
/// same domain-key, untouched-page, kept-responses, and Label-override
/// builders as live Crawl delivery (Spec #5186, #5194).
pub(crate) fn single_attempt_hand_over(
    args: SingleAttemptHandOverArgs<'_>,
) -> (std::sync::Arc<HandOver>, BTreeSet<u16>) {
    let domain_key = args.of_run.keys.key(args.url);
    let untouched = Untouched::of(args.run, args.labels, None);
    let (run_kept, label_kept) = kept_responses_for_run(args.settings, args.labels);
    let kept_config = resolve_kept_config(&run_kept, &label_kept, args.label);
    let run_encoding = args.settings.get::<Option<&str>>(&FETCH_ENCODING);
    let run_content_types =
        ContentTypes::of(args.settings.value(&CRAWL_CONTENT_TYPES)).unwrap_or_default();
    let attempt_bytes = args.of_run.pending_bytes.attempt();
    let (mut hand_over, handle_statuses) = build_hand_over(HandOverParts {
        of_run: args.of_run,
        crawl_request: args.request_id.to_owned(),
        lease_epoch: args.lease_epoch,
        domain_key,
        second_copies: args.second_copies,
        lease: args.lease,
        fetch_admission: FetchAdmission::default(),
        reserved_send: ReservedSend::default(),
        label: args.label,
        labels: args.labels,
        run_encoding,
        run_content_types: &run_content_types,
        untouched: std::sync::Arc::clone(untouched.of_label(args.label)),
        kept_config,
        warc: None,
        site_files: None,
        conditional_revisit: None,
        attempt_bytes,
    });
    if !args.secret_headers.is_empty() {
        hand_over = std::sync::Arc::new(hand_over.with_secret_headers(args.secret_headers));
    }
    (hand_over, handle_statuses)
}

/// Compiles `fetch.kept_responses.*` for the Run and each declared Label once
/// at crawl start (ADRs 0110 and 0140).
pub(super) fn kept_responses_for_run(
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

/// Whether the one-shot consent wall probe must be skipped for this Run
/// without probing or launching a browser (ADR 0048; issue 1638): true when
/// `fetch.strict_http` forbids browser work, `consent_handling` is `off`, a
/// custom `fetch.backend` handles HTTP fetches, or the Run is replaying a
/// WARC recording.
fn skip_forced_wall_test(settings: &Resolved, replaying: bool) -> bool {
    settings.is_strict_http()
        || settings.get::<&str>(&CONSENT_HANDLING) == "off"
        || settings
            .value(&FETCH_BACKEND)
            .as_str()
            .is_some_and(|name| !name.is_empty())
        || replaying
}

/// How forced non-browser tiers run their one-shot consent wall probe for
/// this Run, decided once at startup without downloading a browser (ADR 0048;
/// issue 1638).
pub(super) async fn forced_wall_test(
    settings: &Resolved,
    tiers: &FetchTiers,
    run: &CrawlRun,
    context: &CallContext,
) -> ForcedWallTest {
    if skip_forced_wall_test(settings, run.is_replaying()) {
        ForcedWallTest::Off
    } else if run.browser_available(tiers, context).await {
        ForcedWallTest::Probe
    } else {
        ForcedWallTest::NoBrowser
    }
}

/// What the delivery's loop reads of the Run's settings, resolved once as
/// the Run opened: no admission, lease or settlement reads them again (ADR
/// 0138).
#[derive(Clone, Copy)]
pub(super) struct Read {
    /// How its attempts are bounded and retried.
    pub(super) policy: CrawlPolicy,
    /// The bounds its Session pool draws and scores under.
    pub(super) pool: PoolSettings,
    /// The longest wait a response may ask of its domain.
    pub(super) longest_wait: Option<Duration>,
    /// Whether this Run is a Continuous crawl (`crawl.continuous.enabled`, ADR 0139).
    pub(super) continuous: bool,
    /// Whether `crawl.continuous.forget_after` is configured so committed
    /// Continuous pages stamp `visited.last_seen_at` (ADR 0139).
    pub(super) forget_after_enabled: bool,
    /// Whether this Run adopts newly published Clean-up rules versions at
    /// Safe points (`clean_up.follow_latest`, on in a Continuous crawl and
    /// off elsewhere, ADRs 0047 and 0139).
    pub(super) follow_latest: bool,
    /// Run-level `revisit.policy` fallback for Labels that set none.
    pub(super) run_revisit_policy: RevisitPolicy,
    /// Run-level `revisit.on_error` fallback in ms for Labels that set none.
    pub(super) run_revisit_on_error: u64,
    /// Run-level `revisit.site_hints.*` fallback switches for Labels that set none.
    pub(super) run_site_hints: SiteHintSwitches,
}

/// Reads `revisit.gone_after` from `resolved`, defaulting to 1.
pub(super) fn parse_gone_after(resolved: &Resolved) -> u32 {
    resolved
        .value(&REVISIT_GONE_AFTER)
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v >= 1)
        .unwrap_or(1)
}

/// Feed-level refresh hint switches (`revisit.site_hints.{ttl,sy_update_period}`).
#[derive(Clone, Copy)]
pub(super) struct FeedHintSwitches {
    pub(super) ttl: bool,
    pub(super) sy_update_period: bool,
}

/// Run-level sitemap and syndication date, standing revisit, and hint settings (ADR 0139).
pub(super) struct SitemapReadConfig {
    pub(super) read_lastmod: bool,
    pub(super) changefreq: bool,
    pub(super) priority: bool,
    pub(super) feed_hints: FeedHintSwitches,
    pub(super) lastmod_hint: LastmodHint,
    pub(super) lastmod_trust: TrustThresholds,
    pub(super) revisit: RevisitPolicy,
    pub(super) news_revisit: RevisitPolicy,
    pub(super) syndication_revisit: RevisitPolicy,
    pub(super) max_entry_age: Option<u64>,
}

impl SitemapReadConfig {
    pub(super) fn of(resolved: &Resolved) -> Self {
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
    pub(super) fn of(resolved: &Resolved) -> Self {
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
    pub(super) fn tighten_from(&mut self, resolved: &Resolved) {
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

/// Continuous-crawl revisit plan and conditional validators for one leased
/// work item (ADR 0139).
pub(super) struct LeaseRevisit {
    pub(super) plan: Option<attempt::RevisitPlan>,
    pub(super) conditional: Option<ConditionalRevisit>,
}

/// An attempt assembled from a [`Drawn`] work item with its tiering, WARC
/// capture, revisit plan, `HandOver`, and handling ready to start on a
/// serving Connection.
pub(super) struct PreparedAttempt {
    leased: Leased,
    session: ServingSession,
    in_browser: PooledSession,
    lease: WorkItemLease,
    watch: Watch,
    tiering: Tiering,
    handling: Handling,
    admission: FetchAdmission,
}

impl PreparedAttempt {
    pub(super) fn leased(&self) -> &Leased {
        &self.leased
    }

    pub(super) fn fetches(&self) -> Option<FetchTier> {
        self.tiering
            .tier()
            .or(self.leased.is_source().then_some(FetchTier::Http))
    }

    pub(super) fn into_start(
        self,
        server: usize,
        context: CallContext,
        run: &RunIdentity,
    ) -> Box<Start> {
        Box::new(Start {
            server,
            context,
            leased: self.leased,
            session: self.session,
            in_browser: self.in_browser,
            counted: leased_count(run),
            lease: self.lease,
            watch: self.watch,
            tiering: self.tiering,
            handling: self.handling,
            admission: self.admission,
        })
    }
}

/// The tiers a Run's crawl requests are fetched on: its HTTP tier, and the
/// browser's pages through `tiers`, each request on the tier its Label and
/// the Run's `fetch.tier` choose.
pub(super) struct Fetching {
    pub(super) run: std::sync::Arc<CrawlRun>,
    pub(super) tiers: FetchTiers,
    pub(super) http: Option<HttpTier>,
    /// What every attempt of the Run hands over alike, built once (ADR 0138).
    pub(super) of_run: std::sync::Arc<RunHandOver>,
    /// The interface `egress.local_addresses` names, whose device each
    /// Session's sockets bind (ADR 0044).
    pub(super) interface: Option<String>,
    /// The Labels the crawl declares: their settings and their pools.
    pub(super) labels: std::sync::Arc<labels::Declared>,
    /// The tier the Run's own `fetch.tier` forces.
    pub(super) run_tier: RunTier,
    /// The Run's own `fetch.http_from`.
    pub(super) http_from: HttpFrom,
    /// How forced non-browser tiers run their one-shot consent wall probe
    /// (ADR 0048; issue 1638).
    pub(super) wall_test: ForcedWallTest,
    /// The Run's own `fetch.encoding`, a WHATWG Encoding label.
    pub(super) run_encoding: Option<String>,
    /// The Run's own `crawl.content_types`.
    pub(super) run_content_types: ContentTypes,
    /// Whether the Run races its requests' tiers (`fetch.tier_race`).
    pub(super) races: bool,
    /// Whether the Run allows the `light_browser` tier, which its samples
    /// then also run on (`fetch.light_browser`, ADR 0020).
    pub(super) light: bool,
    /// What a code-free crawl handles its requests with; none when its
    /// program does.
    pub(super) code_free: Option<std::sync::Arc<CodeFree>>,
    /// The crawl's Hooks in code, each stage's chain built once.
    pub(super) hooks: std::sync::Arc<Hooks>,
    /// The requests in flight, as the Run's progress shows them.
    pub(super) in_flight: SharedInFlight,
    /// Active Human pauses per request ID, shared with [`Self::in_flight`] and
    /// handler leases.
    pub(super) paused: PausedRequests,
    /// The readers of the untouched page of each Label, built once.
    pub(super) untouched: Untouched,
    /// What an attempt that escalates from a Session's own transport asks
    /// the crawl's Run state through, for the Session it runs again in
    /// (#2416).
    pub(super) asking: Asking,
    /// Whether this Run is a Continuous crawl (`crawl.continuous`, ADR 0139).
    pub(super) continuous: bool,
    /// Run-level `revisit.change_check` fallback for Labels that set none.
    pub(super) run_change_check: RevisitChangeCheck,
    /// Run-level `revisit.on_unchanged` fallback for Labels that set none.
    pub(super) run_on_unchanged: RevisitOnUnchanged,
    /// Run-level `revisit.gone_after` fallback for Labels that set none.
    pub(super) run_gone_after: u32,
    /// Whether the Run has already emitted [`REVISIT_BROWSER_SIGNATURE`] once.
    pub(super) browser_signature_warned: std::sync::OnceLock<()>,
    /// Sitemap date, standing revisit, and hint settings (ADR 0139).
    pub(super) sitemap: std::sync::Arc<SitemapReadConfig>,
    /// Compiled kept-response config for the Run (ADR 0110, compiled once).
    pub(super) run_kept_responses: KeptResponsesConfig,
    /// Compiled kept-response config per Label overriding the Run's (ADR 0110).
    pub(super) label_kept_responses: BTreeMap<String, KeptResponsesConfig>,
    /// Live crawl handle and row source for feed staging when `dataset.records`
    /// is enabled (`None` when records are off, #4857).
    pub(super) feed_staging: Option<(crate::serving::Crawls, crate::feed_staging::FeedRowSource)>,
}

/// The readers of the untouched page a Run's documents are read by (ADR
/// 0138), built once as its crawl starts: those of the Labels that declare
/// a Page check of their own or that a declared crawl plans, and the
/// Run's, for every other Label.
pub(super) struct Untouched {
    run: std::sync::Arc<UntouchedReaders>,
    labels: BTreeMap<String, std::sync::Arc<UntouchedReaders>>,
}

impl Untouched {
    /// `run`'s readers, of its Labels `labels`: a code-free crawl's
    /// `code_free` links and fields, each Label's own, else the Run's, each
    /// Label's Page check, else the Run's, and the Page signature while the
    /// Run learns; a program's keep each page's tree for its handler.
    pub(super) fn of(
        run: &CrawlRun,
        labels: &labels::Declared,
        code_free: Option<&CodeFree>,
    ) -> Self {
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

impl Fetching {
    /// What the Run's settings say of a Session draw under `settings`, at the
    /// Run's wall clock now.
    pub(super) fn drawing(&self, settings: PoolSettings) -> Drawing<'_> {
        let wall = self.run.identity().clock().wall();
        Drawing {
            labels: &self.labels,
            settings,
            run_tier: self.run_tier.clone(),
            http_from: self.http_from,
            wall_test: self.wall_test,
            races: self.races,
            hooks: &self.hooks,
            reads_site_files: self.http.is_some()
                && self
                    .of_run
                    .site_preferences
                    .reads_robots_txt(goodfetch_fetch_tier::Request::CrawlRequest),
            wall: (wall, goodfetch_frontier::revisit::timestamp_ms(wall)),
            places: self.run.governor().share(),
        }
    }

    /// What an attempt that hands `hand_over` over is handled with: the
    /// crawl's code-free handling, if any, its Hooks in code, and its Label's
    /// feed staging config when `crawl.feed_dataset` is configured.
    fn handling(&self, label: &str, hand_over: std::sync::Arc<HandOver>) -> Handling {
        let feed_staging = self.feed_staging.as_ref().and_then(|(crawls, source)| {
            self.labels
                .feed_staging(label)
                .map(|target| attempt::AttemptFeedStaging {
                    target: target.clone(),
                    crawls: crawls.clone(),
                    source: std::sync::Arc::clone(source),
                })
        });
        Handling {
            hand_over,
            code_free: self.code_free.clone(),
            hooks: std::sync::Arc::clone(&self.hooks),
            feed_staging,
        }
    }

    /// Assembles a [`PreparedAttempt`] directly from a [`Drawn`] work item:
    /// resolves its tiering, session transport, site-file reader, WARC tap,
    /// Continuous-crawl revisit plan, [`HandOver`], and [`Handling`] in one
    /// pass (ADRs 0040, 0044, 0105, 0122, 0138 and 0139).
    pub(super) fn prepare(
        &self,
        state: &RunState,
        pool: PoolSettings,
        drawn: Drawn,
        lease: WorkItemLease,
        permit: Permit,
        revisit: LeaseRevisit,
    ) -> PreparedAttempt {
        let Drawn {
            leased,
            session,
            chosen,
            transport,
            site_files,
            attempt_bytes,
        } = drawn;
        let second_copies = state.second_copies();
        let reserved_send = ReservedSend::at(state.reserved_send(&leased.crawl_request.id));
        let request = &leased.crawl_request;
        let label = request.label.as_str();
        let plan = attempt_plan(state, &leased, chosen);
        let http = self.session_tier(&session.session, session.local);
        let transport = transport.map(|drawn| self.transport_session(drawn));
        let site_files = site_files.map(|drawn| self.site_file_session(drawn));
        let reader = select_reader(
            session.sends_from,
            &session.session,
            http.as_ref(),
            transport.as_ref(),
            site_files.as_ref(),
        );
        let tiering = Tiering::of(
            &self.tiers,
            http.as_ref(),
            plan,
            self.light,
            self.labels.page_check(label).cloned(),
            &second_copies,
        )
        .blocking_off(state.blocking_off(label, &leased.waiting.key))
        .sending(session.sends_from, transport)
        .reading_site_files(site_files.map(|(drawn, _)| drawn))
        .escalating(self.escalating_for(session.sends_from, label, pool))
        // Its Permit is asked once its before-request Hooks ran (#2905).
        .permitting(state.permits_after_hooks().then(|| self.asking.clone()))
        .session_flags(session.status, session.holds_login);
        let (tiering, reader) = attach_warc(&self.run, tiering, reader);
        let tiering = if let Some(plan) = revisit.plan {
            tiering.revisiting(plan)
        } else {
            tiering
        };
        let admission = FetchAdmission::holding(permit);
        let watch = Watch::new(self.run.identity().metrics());
        let (hand_over, _) = build_hand_over(HandOverParts {
            of_run: std::sync::Arc::clone(&self.of_run),
            crawl_request: request.id.clone(),
            lease_epoch: leased.lease_epoch,
            domain_key: leased.waiting.key.clone(),
            second_copies,
            lease: handler_lease(
                &self.run,
                &leased,
                &lease,
                &watch,
                &self.in_flight,
                &self.paused,
            ),
            fetch_admission: admission.clone(),
            reserved_send,
            label,
            labels: &self.labels,
            run_encoding: self.run_encoding.as_deref(),
            run_content_types: &self.run_content_types,
            untouched: std::sync::Arc::clone(self.untouched.of_label(label)),
            kept_config: self.kept_config_for(label),
            warc: tiering.warc().cloned(),
            site_files: reader.as_ref().map(HttpTier::robots_txt_fetch),
            conditional_revisit: revisit.conditional,
            attempt_bytes,
        });
        let handling = self.handling(label, hand_over);
        PreparedAttempt {
            leased,
            session: session.session,
            in_browser: session.in_browser,
            lease,
            watch,
            tiering,
            handling,
            admission,
        }
    }

    fn transport_session(&self, drawn: DrawnSession) -> TransportSession {
        TransportSession {
            http: self.session_tier(&drawn.session, drawn.local),
            session: drawn.session,
            in_browser: drawn.in_browser,
        }
    }

    fn site_file_session(&self, drawn: DrawnSession) -> (ServingSession, Option<HttpTier>) {
        let http = self.session_tier(&drawn.session, drawn.local);
        (drawn.session, http)
    }

    fn escalating_for(
        &self,
        sends_from: SendsFrom,
        label: &str,
        settings: PoolSettings,
    ) -> Option<Escalating> {
        (sends_from == SendsFrom::Transport).then(|| Escalating {
            asking: self.asking.clone(),
            labels: std::sync::Arc::clone(&self.labels),
            pool: self.labels.pool(label),
            settings,
        })
    }

    fn kept_config_for(&self, label: &str) -> Option<KeptResponsesConfig> {
        resolve_kept_config(&self.run_kept_responses, &self.label_kept_responses, label)
    }

    /// The Run's HTTP tier as the pool Session `session`, holding `local`,
    /// sends on it (ADR 0044), through the Session's own proxy when the Run
    /// sets one (#1640): `None`, which fails the attempt's fetch, when the
    /// Session's addresses are no longer held or its transport cannot be
    /// built, rather than sending from an address the OS chooses.
    fn session_tier(&self, session: &ServingSession, local: Local) -> Option<HttpTier> {
        let http = self.http.as_ref()?;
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
    pub(super) async fn close_sessions(&self, sessions: Vec<SessionId>, context: &CallContext) {
        let run = self.run.identity();
        for session in sessions {
            if let Some(http) = &self.http {
                http.forget_session(&session).await;
            }
            if let Err(error) = self.tiers.retire_browser(run.id(), &session, context).await {
                tracing::error!(%error, run_id = %run.id(), session_id = %session.0, "a retired Session's browser context did not close");
            }
        }
    }
}

/// Resolves the tier-execution plan for `leased` from its [`Chosen`] outcome
/// and the Run state's learned race latency (ADR 0040's #945 note).
fn attempt_plan(state: &RunState, leased: &Leased, chosen: Chosen) -> AttemptPlan {
    let request = &leased.crawl_request;
    match chosen {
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
    }
}

/// Picks the HTTP tier whose own transport reads the attempt's site files,
/// keeping that Session's cookies (#2422).
fn select_reader(
    sends_from: SendsFrom,
    session: &ServingSession,
    http: Option<&HttpTier>,
    transport: Option<&TransportSession>,
    site_files: Option<&(ServingSession, Option<HttpTier>)>,
) -> Option<HttpTier> {
    match (sends_from, transport, site_files) {
        (SendsFrom::Browser, Some(sample), _) => {
            sample.http.as_ref().map(|http| (&sample.session.id, http))
        }
        (SendsFrom::Browser, None, Some((drawn, http))) => {
            http.as_ref().map(|http| (&drawn.id, http))
        }
        (SendsFrom::Transport, _, _) | (SendsFrom::Browser, None, None) => {
            http.map(|http| (&session.id, http))
        }
    }
    .map(|(session_id, http)| http.keeping_cookies_of(session_id))
}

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

#[cfg(test)]
mod tests {
    use goodfetch_engine::settings::{Layers, Resolved, Values, resolve};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::settings::SettingsLayer;
    use serde_json::{Value, json};

    use super::skip_forced_wall_test;

    fn resolved_run(run_settings: &Value) -> Resolved {
        let layers = Layers {
            run: Values::read(
                SettingsLayer::Run,
                run_settings.as_object().unwrap(),
                Product::Foxhound,
            )
            .unwrap(),
            ..Layers::default()
        };
        resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap()
    }

    #[test]
    fn forced_wall_test_is_skipped_for_custom_fetch_backend_and_replay() {
        let defaults = resolved_run(&json!({}));
        assert!(
            !skip_forced_wall_test(&defaults, false),
            "default non-replaying Run allows forced wall test"
        );
        assert!(
            skip_forced_wall_test(&defaults, true),
            "replaying Run must skip forced wall test without launching a browser"
        );

        let custom_backend = resolved_run(&json!({
            "fetch": { "backend": "own-http" },
        }));
        assert!(
            skip_forced_wall_test(&custom_backend, false),
            "custom fetch.backend must skip forced wall test without launching a browser"
        );

        let strict_http = resolved_run(&json!({
            "fetch": { "strict_http": true },
        }));
        assert!(skip_forced_wall_test(&strict_http, false));

        let consent_off = resolved_run(&json!({
            "consent": { "handling": "off" },
        }));
        assert!(skip_forced_wall_test(&consent_off, false));
    }
}
