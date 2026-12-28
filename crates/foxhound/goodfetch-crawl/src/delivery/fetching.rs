//! Per-Run fetch settings, untouched-page readers, and per-attempt fetch
//! hand-over assembly for a crawl's delivery (ADRs 0040, 0044, 0048, 0110,
//! 0138 and 0139).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use goodfetch_engine::CallContext;
use goodfetch_engine::admission::{Admission, SecondCopies};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::{Resolved, RunSettings};
use goodfetch_fetch_tier::{
    AttemptBytes, ConditionalRevisit, ContentTypes, FetchAdmission, FetchTiers, HandOver, HttpFrom,
    HttpTier, KeptResponsesConfig, LocalSource, ReservedSend, RunHandOver, RunTier, TierChoice,
    UntouchedDemand, UntouchedReaders,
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
use goodfetch_protocol::foxhound::fetch::{
    DEFAULT_KEPT_RESPONSES_MAX_SIZE, FETCH_BACKEND, FETCH_KEPT_RESPONSES_MAX_SIZE,
    FETCH_KEPT_RESPONSES_URLS, FetchTier, KeptResponseUrl,
};
use goodfetch_protocol::foxhound::session_pool::ServingSession;
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::settings::page_check::PageCheck;
use goodfetch_protocol::settings::{CLEAN_UP_FOLLOW_LATEST, CONSENT_HANDLING};
use goodfetch_session_pool::{PoolSettings, SendsFrom};

use super::attempt::{self, Escalating, Handling, Tiering, TransportSession, handler_lease};
use super::watch::Watch;
use crate::code_free::{self, CodeFree};
use crate::crawl_run::CrawlRun;
use crate::hooks::Hooks;
use crate::labels;
use crate::lease::WorkItemLease;
use crate::policy::CrawlPolicy;
use crate::progress::{PausedRequests, SharedInFlight};
use crate::run_state::{Asking, Chosen, DrawnSession, Local, RunState};
use crate::tier_choice::{AttemptPlan, ForcedWallTest};
use crate::tier_race::Raced;
use crate::work_items::Leased;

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
pub(super) async fn refresh_tightened_caps(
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

/// The tiers a Run's crawl requests are fetched on: its HTTP tier, and the
/// browser's pages through `tiers`, each request on the tier its Label and
/// the Run's `fetch.tier` choose.
pub(super) struct Fetching<'a> {
    pub(super) tiers: &'a FetchTiers,
    pub(super) http: Option<&'a HttpTier>,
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

impl Fetching<'_> {
    /// What an attempt that hands `hand_over` over is handled with: the
    /// crawl's code-free handling, if any, its Hooks in code, and its Label's
    /// feed staging config when `crawl.feed_dataset` is configured.
    pub(super) fn handling(&self, label: &str, hand_over: std::sync::Arc<HandOver>) -> Handling {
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

    /// What the attempt of `leased` of the crawl's live Run `run`, holding
    /// `lease` and watched by `watch`, hands over with its Run's pages,
    /// built once as it is leased: `of_run`, what every attempt of the Run
    /// hands over alike,
    /// with its own room beside the Run's requests, `second_copies`, its
    /// HTTP admission, the send its Permit's grant reserved, what its
    /// request's Label declares, and the tier of
    /// the Session that reads its site files, `site_files`.
    pub(super) fn hand_over(&self, args: HandOverArgs<'_>) -> std::sync::Arc<HandOver> {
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
            lease: handler_lease(
                run,
                leased,
                lease,
                watch,
                &self.in_flight,
                &self.paused,
                &self.asking,
            ),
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
    pub(super) fn served(&self, args: ServedArgs<'_>) -> (Tiering, Option<HttpTier>) {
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
    pub(super) async fn close_sessions(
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

pub(super) struct HandOverArgs<'a> {
    pub(super) run: &'a std::sync::Arc<CrawlRun>,
    pub(super) of_run: &'a std::sync::Arc<RunHandOver>,
    pub(super) leased: &'a Leased,
    pub(super) lease: &'a WorkItemLease,
    pub(super) watch: &'a Watch,
    pub(super) second_copies: SecondCopies,
    pub(super) fetch_admission: FetchAdmission,
    pub(super) reserved_send: ReservedSend,
    pub(super) attempt_bytes: AttemptBytes,
    pub(super) site_files: Option<&'a HttpTier>,
    pub(super) conditional_revisit: Option<ConditionalRevisit>,
    pub(super) warc: Option<goodfetch_fetch_tier::WarcCapture>,
}

pub(super) struct ServedArgs<'a> {
    pub(super) state: &'a RunState,
    pub(super) leased: &'a Leased,
    pub(super) session: &'a ServingSession,
    pub(super) local: Local,
    pub(super) sends_from: SendsFrom,
    pub(super) chosen: Chosen,
    pub(super) transport: Option<DrawnSession>,
    pub(super) site_files: Option<DrawnSession>,
    pub(super) second_copies: &'a SecondCopies,
    pub(super) settings: PoolSettings,
    pub(super) permits_after_hooks: bool,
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
