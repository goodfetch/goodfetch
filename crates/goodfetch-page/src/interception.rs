//! The interception (spec #577; ADRs 0014, 0047, 0085, 0087, 0104, 0117):
//! one pipeline every request of a page passes, in one written order, the
//! same on every browser. On Chromium the `Fetch` domain pauses each request
//! of the page's target before it leaves; on Firefox and `WebKit`,
//! Playwright's routing will (A05-45). The steps, each at its place in
//! [`pipeline`]:
//!
//! Steps 3 to 8, for what the last route sends on, are [`steps`]'s, but
//! for the Response cache (5) and the navigation gate (6), which
//! [`pipeline`] asks once [`steps`] built the request it sends on.
//!
//! 1. A crawl request's own document fetch has its Hooks applied already
//!    (ADR 0104); nothing here runs a Hook. Its method and body, when it
//!    is no bodiless `GET`, replace the browser's on the main-frame
//!    request for its URL, so every route sees the request it is.
//! 2. Page routes, later first, then Session routes; `fulfill` and `abort`
//!    end here.
//! 3. The egress check and the domain policy, on what the last route sends
//!    on: each hop of a redirect, a refresh or a script is a request of its
//!    own and is judged again; a hop the browser sends no request for (a
//!    redirect's `Location` or a scheduled navigation to a scheme other
//!    than HTTP's) is refused as it shows ([`hops`]).
//! 4. The never-block list, the Filter lists and `browser.block_resources`.
//! 5. The Response cache and a replaying Run's Response recording.
//! 6. The page's navigation gate, then its lease check.
//! 7. The engine's own additions, last, so no route reads them: the
//!    Session's cookies, Secret placeholders, the Session's credentials.
//! 8. The network, through the Session's proxy if it has one: an HTTP or
//!    HTTPS proxy's 407 is answered with the Session's credentials once per
//!    request, and a second 407, or one with no credentials to give, fails
//!    the page's navigation with `proxy_auth_failed` (ADR 0053).
//!
//! A route therefore sees exactly what the interception sees, and adding
//! one changes neither caching nor which requests are intercepted.
//!
//! A site's service worker on Chromium (ADR 0121) runs only once the
//! interception holds it, as its Session's browser context chose when the
//! Session's first page opened (`browser.service_workers`): under `allow`
//! its own requests pass the same pipeline as a page's, under the Session's
//! routes alone, since a worker belongs to no page, each recorded in the
//! Run trace; under `block` none runs. A page request the worker's fetch
//! handler answers never reaches the page's interception: what the worker
//! sends on for it is its own request. Routes
//! are armed when their call arrives ([`Interception::arm`]), and each
//! answer is delivered to the request it names when its call arrives
//! ([`Interception::answer`]), so a handler's answer is always read before
//! its reply that it ended. A handler that fails leaves its failure on its
//! page, which the call waiting on the request, or else the next call on
//! the page, raises ([`PageInterception::take_failure`]); one that fails on a
//! service worker's request, which belongs to no page, leaves it on its
//! Session, for the next call on any of its pages.
//!
//! A request the engine sends itself from a page's Session, as
//! `page.request` does through the browser-fetch tier, passes steps 3 to 8
//! as the page's Session chose them ([`PageInterception::engine_requests`]),
//! never a route.
//!
//! Step 4's Filter lists are off for a page while it loads once more with
//! blocking off, and for every page's requests from a document on a domain
//! its Run learned blocking off for (ADR 0047), keyed as ADR 0004 keys a
//! domain; the never-block list and `browser.block_resources` stay. Each
//! page counts the requests the lists blocked, which tell a navigation the
//! lists touched.
//!
//! Each out-of-process frame of a page, and each shared worker of a
//! Session, is held as a service worker is, before it runs: a frame's
//! requests pass its page's pipeline, a shared worker's its Session's.
//!
//! Each page's side of the interception is its own value, which its owner
//! holds ([`PageInterception`], ADR 0146): no table keyed by a page's ID
//! holds it.
//!
//! Size: the one table of the Sessions the interception holds, each page's
//! side and each worker's, and how each is put under it; the pipeline, its steps, routes,
//! answers, hops, pending navigations and the lookups of a browser no
//! relay is under are in their own modules.

mod answers;
pub(crate) mod authentication;
mod clean_up;
pub(crate) use self::clean_up::ConsentHandling;
mod document_list_blocks;
pub(crate) use self::document_list_blocks::ListBlockedRequest;
use self::document_list_blocks::{CancelOutcome, DocumentListBlocks, ListBlockOrigin};
pub(crate) mod hop_steps;
pub(crate) mod hops;
mod hosts;
mod lookups;
mod navigations;
mod pipeline;
mod routes;
pub(crate) mod steps;
#[cfg(test)]
pub(crate) mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::pin::Pin;
use std::sync::{Arc, Weak};

use crate::sync::{
    AtomicBool, AtomicU64, AtomicUsize, Mutex, MutexGuard, Ordering, StaticAtomicU16 as AtomicU16,
};

use data_encoding::BASE64;
use goodfetch_clean_up_rules::matching::{Choices, ResourceKind};
use goodfetch_clean_up_rules::removal::HostCache;
use goodfetch_clean_up_rules::rules::FilterLists;
use goodfetch_engine::CallError;
use goodfetch_engine::client::Client;
use goodfetch_engine::egress::{self, Navigator, Policy, RequestKind};
use goodfetch_engine::governor::RunGovernor;
use goodfetch_engine::host_name;
use goodfetch_engine::net_error::NetError;
use goodfetch_engine::request_signing::RequestSigner;
use goodfetch_engine::response_cache::Caching;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::RunState;
use goodfetch_engine::run_trace::{RequestLog, RunTrace};
use goodfetch_engine::runs::ReportWarnings;
use goodfetch_engine::secrets::RunSecrets;
use goodfetch_engine::settings::{RunSettings, Values};
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::page::route::{RouteId, UrlMatcher};
use goodfetch_protocol::page::{
    BROWSER_BLOCK_RESOURCES, BROWSER_SERVICE_WORKERS, NAVIGATION_FAILED, NavigationFailedDetails,
    PageId, SessionId,
};
use goodfetch_protocol::run::warning::{BLOCK_RESOURCES_VISIBLE, FINGERPRINT_JS_INJECTION};
use goodfetch_protocol::run::{RunId, RunWarning};
use goodfetch_protocol::settings::{FILTER_LISTS_PAGE_SCRIPTLETS, SettingsLayer};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use self::answers::Answers;
pub(crate) use self::answers::{Answer, Fulfillment, Overrides, Reply};
// The values steps 3 to 8 build, which `steps` takes from its parent so the
// benchmark's scenarios hand it their own.
use self::clean_up::CleanUp;
use self::hosts::HostCaches;
pub(crate) use self::lookups::{HeldBrowser, Lookups};
use self::navigations::{NavigatingPage, Pending, PendingNavigation};
use self::pipeline::{PageContext, Sender};
pub(crate) use self::routes::Armed;
use self::routes::{Route, RouteTable};
use crate::approvals::{Approvals, SourceDomains};
use crate::blocks::{BlockClassifier, NoBlocks};
use crate::browser_run::BrowserRun;
use crate::cdp::driver::{AttachedTarget, NavigationGuard, OnWorker, PageDriver, ServiceWorkers};
use crate::cdp::{
    CdpPage, ContinueRequest, FrameDetachReason, Fulfill, Header, InitScriptId, NetworkId,
    PausedId, PausedRequest, RequestHeaders,
};
use crate::clean_up_versions::{ListsRun, Versions};
use crate::page_children::{Child, ChildKind, OnChild};
use crate::page_events::{PageBodies, Refusals};
use crate::page_value::{BrowserSampleFacts, OwnFetch, RemovedFields};
use crate::placeholders::HeaderPlaceholders;
use crate::url_pattern::UrlPattern;

/// `browser.service_workers`'s value that keeps every service worker from
/// running.
const BLOCK: &str = "block";

/// A kind of worker that belongs to no page.
#[derive(Clone, Copy, Debug)]
enum Worker {
    /// A site's service worker (ADR 0121).
    Service,
    /// A site's shared worker.
    Shared,
}

/// What the interception uses of a live Run (ADR 0145): what loading its
/// Filter lists uses, its identity among them; its Secrets, which a held
/// request's view is masked by; and its part of the Resource governor,
/// whose samples empty its host cache. Cloning it is six reference counts.
#[derive(Clone)]
pub(crate) struct RunPowers {
    pub(crate) lists: ListsRun,
    pub(crate) secrets: RunSecrets,
    pub(crate) governor: RunGovernor,
    pub(crate) charging: Option<goodfetch_engine::ledger::RunCharging>,
    pub(crate) blocking_off: Option<goodfetch_engine::blocking_off::BlockingOffSync>,
}

impl RunPowers {
    /// The identity and the powers of a Run that its pages' interception
    /// takes: its state, its trace and its warnings for the Filter lists'
    /// versions, its secrets to mask, and its governor's samples.
    pub(crate) fn new(
        identity: RunIdentity,
        state: RunState,
        trace: RunTrace,
        warnings: ReportWarnings,
        secrets: RunSecrets,
        governor: RunGovernor,
    ) -> Self {
        Self {
            lists: ListsRun {
                identity,
                state,
                trace,
                warnings,
            },
            secrets,
            governor,
            charging: None,
            blocking_off: None,
        }
    }

    /// Attaches the Run's [`RunCharging`] so cache hits charge `cache_hits`
    /// through `ledger::charging` from held Slices (ADR 0046, issue 803).
    pub(crate) fn with_charging(mut self, charging: goodfetch_engine::ledger::RunCharging) -> Self {
        self.charging = Some(charging);
        self
    }

    /// Attaches the engine's cross-host [`BlockingOffSync`] table so learned
    /// blocking-off domains stay synchronized across sibling Browser hosts
    /// (ADR 0047; issue 753).
    pub(crate) fn with_blocking_off(
        mut self,
        blocking_off: goodfetch_engine::blocking_off::BlockingOffSync,
    ) -> Self {
        self.blocking_off = Some(blocking_off);
        self
    }

    /// The Run's identity.
    pub(crate) fn identity(&self) -> &RunIdentity {
        &self.lists.identity
    }

    /// The same powers, with `page`, the Run's identity that starts its
    /// tasks on a page's owner, or a browser's for a worker it attached:
    /// what the page's own requests are answered with, so that the page's
    /// end, or the browser's, waits for their tasks (ADR 0146).
    fn of_page(&self, page: &RunIdentity) -> Self {
        let mut powers = self.clone();
        powers.lists.identity = page.clone();
        powers
    }
}

/// Whose requests a route answers.
#[derive(Clone, Copy)]
pub(crate) enum Scope<'a> {
    /// One page's.
    Page(&'a PageInterception),
    /// Every page's of a Session, after their own routes.
    Session(&'a SessionInterception),
}

/// The engine's interception: what every Session and page shares, the
/// Clean-up rules, each Run's learned domains, served cosmetic rules and
/// host cache, and the requests the route handlers are answering; each
/// Session's and page's own side is its owner's. Clones share it.
#[derive(Clone, Default)]
pub(crate) struct Interception {
    shared: Arc<Shared>,
}

/// The Run powers and page-scoped task owner a started page's interception runs under.
#[derive(Clone, Copy)]
pub(crate) struct PageRun<'a> {
    pub(crate) run: &'a RunPowers,
    pub(crate) page_tasks: &'a RunIdentity,
}

struct WorkerTarget {
    driver: PageDriver,
    sender: Sender,
}

#[derive(Clone)]
struct InterceptionRules {
    policy: Policy,
    blocking: steps::Blocking,
    lookups: Option<Arc<Lookups>>,
}

struct PageStateRules<'a> {
    policy: &'a Policy,
    blocking: &'a steps::Blocking,
    lists_version: Option<String>,
    scriptlets: Option<ScriptletsState>,
}

struct ChildWiring<'a> {
    state: &'a Arc<PageState>,
    answers: Answers,
}

#[derive(Clone, Copy)]
struct WorkerBinding<'a> {
    session: &'a Arc<SessionInterception>,
    worker: Worker,
}

impl Interception {
    /// An interception whose Response cache pipeline classifies documents with
    /// `blocks` so blocked pages never enter the cache (ADR 0046, #871).
    pub(crate) fn with_blocks(blocks: Arc<dyn BlockClassifier>) -> Self {
        Self {
            shared: Arc::new(Shared {
                blocks,
                ..Shared::default()
            }),
        }
    }
}

struct Shared {
    answers: Answers,
    /// The Clean-up rules step 4 matches, loaded once for every Session.
    clean_up: CleanUp,
    /// The domains each live Run learned blocking off for, while any of its
    /// pages holds them.
    learned: Mutex<BTreeMap<RunId, Weak<Learned>>>,
    /// The cosmetic rules each live Run's served documents are read with,
    /// held until the Run ends: a Run whose pages a fetch tier serves may
    /// hold no Session that keeps its Filter lists loaded, and without
    /// this each served document would compile them again.
    served: Arc<Mutex<BTreeMap<RunId, ServedCosmetic>>>,
    /// The host cache each live Run's pages share, held until it ends.
    hosts: Arc<HostCaches>,
    /// The Product's Block classifier, which keeps blocked pages out of the
    /// Response cache (ADR 0046).
    blocks: Arc<dyn BlockClassifier>,
}

impl Default for Shared {
    fn default() -> Self {
        let served: Arc<Mutex<BTreeMap<RunId, ServedCosmetic>>> = Arc::default();
        let hosts = Arc::new(HostCaches::default());
        let served_for_switch = Arc::clone(&served);
        let hosts_for_switch = Arc::clone(&hosts);
        let clean_up = CleanUp::with_on_switch(Arc::new(move |run_id| {
            hosts_for_switch.clear_run(run_id);
            lock(&served_for_switch).remove(run_id);
        }));
        Self {
            answers: Answers::default(),
            clean_up,
            learned: Mutex::default(),
            served,
            hosts,
            blocks: Arc::new(NoBlocks),
        }
    }
}

/// The cosmetic rules of one live Run's served documents, made once.
struct ServedCosmetic {
    /// Cancelled once the Run ends.
    live: tokio_util::sync::CancellationToken,
    cosmetic: Arc<tokio::sync::OnceCell<Option<Cosmetic>>>,
}

impl Shared {
    /// The Product's Block classifier, shared by every page and worker.
    fn blocks(&self) -> Arc<dyn BlockClassifier> {
        Arc::clone(&self.blocks)
    }

    /// The versions of the Clean-up rules the engine's Runs hold to.
    fn versions(&self) -> Arc<Versions> {
        self.clean_up.versions()
    }

    /// Resolves step 4's blocking rules for `choices` under `lists`.
    async fn blocking(
        &self,
        choices: Choices,
        lists: &ListsRun,
    ) -> (steps::Blocking, Option<String>, Option<SettingsLayer>) {
        self.clean_up.blocking(choices, lists).await
    }

    /// Builds cosmetic rules sharing this interception's per-Run host cache.
    fn cosmetic(
        &self,
        blocking: &steps::Blocking,
        version: Option<String>,
        run: &RunPowers,
    ) -> Option<Cosmetic> {
        Cosmetic::of(blocking, version, run, &self.hosts)
    }

    /// Returns a page-scoped answers handle counting held requests into `routed`.
    fn counting_answers(&self, routed: Arc<watch::Sender<usize>>) -> Answers {
        self.answers.counting(routed)
    }

    /// Delivers `answer` to the route handler waiting on `route_id`.
    fn deliver_answer(
        &self,
        route_id: &RouteId,
        answer: Answer,
    ) -> Result<impl Future<Output = Result<Reply, CallError>> + use<>, CallError> {
        self.answers.deliver(route_id, answer)
    }

    /// Builds a [`PageContext`] for a service or shared worker target.
    fn worker_context(
        &self,
        target: WorkerTarget,
        state: Arc<PageState>,
        rules: InterceptionRules,
        run: RunPowers,
    ) -> Arc<PageContext> {
        Arc::new(
            PageContext::new(
                target.driver,
                target.sender,
                state,
                self.answers.clone(),
                rules.policy,
                rules.blocking,
                Refusals::default(),
                run,
            )
            .with_lookups(rules.lookups),
        )
    }

    /// Resolves and caches the cosmetic rules for a fetch-tier served document.
    async fn served_cosmetic(&self, run: &RunPowers) -> Option<Cosmetic> {
        let identity = run.identity();
        // A fetch tier already sent the served document's request, so the
        // lists' cosmetic rules are all it would take from them: under
        // `off` it takes nothing, and the lists are not loaded for it.
        if ConsentHandling::of(identity) == ConsentHandling::Off {
            return None;
        }
        let cell = {
            let mut served = lock(&self.served);
            served.retain(|_, held| !held.live.is_cancelled());
            Arc::clone(
                &served
                    .entry(identity.id().clone())
                    .or_insert_with(|| ServedCosmetic {
                        live: identity.owner().child_token(),
                        cosmetic: Arc::default(),
                    })
                    .cosmetic,
            )
        };
        cell.get_or_init(|| async {
            let choices = clean_up::choices(
                identity.settings().map(RunSettings::resolved),
                &Values::default(),
            );
            let (blocking, version, _) = self.clean_up.blocking(choices, &run.lists).await;
            Cosmetic::of(&blocking, version, run, &self.hosts)
        })
        .await
        .clone()
    }

    /// The domains `run` learned blocking off for, which its pages share.
    fn learned(&self, run: &RunPowers) -> Arc<Learned> {
        let run_id = run.identity().id();
        let mut learned = lock(&self.learned);
        if let Some(held) = learned.get(run_id).and_then(Weak::upgrade) {
            return held;
        }
        learned.retain(|_, held| held.strong_count() > 0);
        let held = Arc::new(Learned {
            local: Mutex::default(),
            has_local: AtomicBool::new(false),
            sync: run
                .blocking_off
                .as_ref()
                .map(|sync| (run_id.clone(), sync.clone())),
        });
        learned.insert(run_id.clone(), Arc::downgrade(&held));
        held
    }
}

/// The domains a Run learned blocking off for (ADR 0047), each keyed as
/// ADR 0004 keys a domain, with optional cross-host sync across sibling
/// Browser hosts.
#[derive(Default)]
struct Learned {
    local: Mutex<BTreeSet<String>>,
    /// Lock-free fast-path flag set when any domain is inserted into `local`.
    has_local: AtomicBool,
    sync: Option<(RunId, goodfetch_engine::blocking_off::BlockingOffSync)>,
}

impl Learned {
    /// Whether any domain has been learned off locally or via cross-host sync,
    /// without locking `local` or parsing a URL when empty (ADR 0140 C4/C5).
    fn has_any(&self) -> bool {
        self.has_local.load(Ordering::Acquire)
            || self
                .sync
                .as_ref()
                .is_some_and(|(run_id, sync)| sync.any_learned(run_id))
    }

    /// Whether blocking was learned off for the domain of `url`.
    fn holds(&self, url: &str) -> bool {
        self.domain_of(url).is_some()
    }

    /// Returns the registrable domain key of `url` when blocking was learned
    /// off for it, without parsing the URL when no domain is learned off
    /// (ADR 0140's C4, case C4-5).
    fn domain_of(&self, url: &str) -> Option<String> {
        if !self.has_any() {
            return None;
        }
        let domain = domain_key(url)?;
        if self.has_local.load(Ordering::Acquire) && lock(&self.local).contains(&domain) {
            return Some(domain);
        }
        self.sync
            .as_ref()
            .is_some_and(|(run_id, sync)| sync.is_learned(run_id, &domain))
            .then_some(domain)
    }
}

/// The domain of `url` as ADR 0004 keys it: the registrable domain of its
/// host under the full Public Suffix List, private entries included, or
/// its address; none for a URL without a host.
pub(crate) fn domain_key(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    Some(match url.host()? {
        url::Host::Domain(host) => {
            host_name::domain_key(host.trim_end_matches('.').to_ascii_lowercase())
        }
        url::Host::Ipv4(address) => address.to_string(),
        url::Host::Ipv6(address) => address.to_string(),
    })
}

/// What step 4's Filter lists do for a page's document (ADR 0047).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Lists {
    /// No Filter list is on for its Session.
    Off,
    /// Its Session's lists are on, but its Run learned blocking off for the
    /// document's domain (carries the already-computed domain key so callers
    /// need not parse the URL and run PSL lookup again; C4-5).
    LearnedOff(String),
    /// Its Session's lists are on.
    On,
}

/// One Session's side of the interception, which its Session holds, so it
/// goes with the Session's owner (ADR 0146): its routes, its pages'
/// pending navigations, which its service workers' requests may carry,
/// whether its Run was warned that `browser.block_resources` shows, its
/// lookups and its signer, and its failure slot.
pub(crate) struct SessionInterception {
    id: SessionId,
    routes: Arc<RouteTable>,
    pending: Arc<Pending>,
    /// Set once its Run was warned that `browser.block_resources` shows.
    warned: AtomicBool,
    /// Set once its Run was warned that `filter_lists.page_scriptlets` injects
    /// into the main world.
    warned_scriptlets: AtomicBool,
    /// Whether this Session's Access mode is `identified`, which exempts it
    /// from the `block_resources_visible` warning (ADR 0047).
    identified: bool,
    /// On a Borrowed browser, or launched with no relay, the lookups its
    /// requests' hosts are resolved through: no relay is under it, so the
    /// interception alone holds it to the policy (ADR 0056; #2435).
    lookups: Option<Arc<Lookups>>,
    /// When it is `identified`, the signer its requests are signed with
    /// (ADR 0045; #1551).
    signing: Option<Arc<RequestSigner>>,
    /// Whether interception step 7 sends `Sec-GPC: 1` (Borrowed browser
    /// with `consent.gpc: on`, ADR 0048, issue 758).
    send_gpc_header: bool,
    /// The Session's own settings, used at step 7 only when a route override
    /// carries `secret_headers` (ADR 0092, ticket #733).
    own_settings: Values,
    /// Where a Session route's handler that failed on a service worker's
    /// request leaves its failure, for the next call on any of its pages.
    failure: LeftFailure,
    /// What its requests are answered from before they leave, and kept in
    /// after, when its Run's cache or recording is on (ADR 0046).
    caching: Option<Arc<Caching>>,
    /// The registrable domains this Session's source binds top-level
    /// navigations and new tabs to (ADR 0056; ticket #745).
    source_domains: Option<Arc<SourceDomains>>,
    /// Shared Human pause approval registry and owning `BrowserRun` for
    /// unlisted-domain approvals on model / Recipe runs (ADR 0056; #745).
    approvals: Option<(Approvals, Arc<BrowserRun>, String)>,
    /// The one init script registered once per page on a replaying Run to fix
    /// `Date` and seed `Math.random` (ADR 0105, issue 801).
    replay_script: Option<Arc<str>>,
    /// The latest [`PageValue`] for this Session's pages, carried by its
    /// service and shared workers so pooled Sessions reused across crawl
    /// attempts never hold a prior attempt's ended lease.
    worker_value: crate::cdp::driver::RequestValue,
    /// Whether this Session suppresses Chromium's implicit `/favicon.ico`
    /// subresource probes in interception (headless, non-stealth,
    /// engine-launched Foxhound pool Sessions; #2100).
    suppress_favicon: bool,
    /// Shared across every page and worker [`PageState`] of this Session:
    /// number of active [`NoCacheStoreGuard`]s (e.g. while temporary
    /// `PageRole::WarmUp` browsing and any abort teardown run, ADR 0046;
    /// #1047). While non-zero, neither page nor worker requests are stored in
    /// the Response cache.
    no_cache_store: Arc<AtomicUsize>,
}

impl SessionInterception {
    /// The side of the Session `id`: held by interception alone through
    /// `lookups` when no relay is under it, its requests signed by
    /// `signing` when it is `identified`, `Sec-GPC: 1` added in step 7
    /// when `send_gpc_header` is set, and exempt from `block_resources_visible`
    /// warnings when `identified` is true.
    pub(crate) fn new(
        id: SessionId,
        lookups: Option<Lookups>,
        signing: Option<Arc<RequestSigner>>,
        send_gpc_header: bool,
        identified: bool,
        own_settings: Values,
    ) -> Self {
        Self {
            id,
            routes: Arc::default(),
            pending: Arc::default(),
            warned: AtomicBool::new(false),
            warned_scriptlets: AtomicBool::new(false),
            identified,
            lookups: lookups.map(Arc::new),
            signing,
            send_gpc_header,
            own_settings,
            failure: LeftFailure::default(),
            caching: None,
            source_domains: None,
            approvals: None,
            replay_script: None,
            worker_value: crate::cdp::driver::RequestValue::new(
                crate::page_value::PageValue::empty(),
            ),
            suppress_favicon: false,
            no_cache_store: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Suppresses Response cache stores across every page and worker of this
    /// Session until all returned [`NoCacheStoreGuard`]s drop (used around
    /// temporary `PageRole::WarmUp` browsing and abort teardown so unjudged
    /// documents, subresources, and worker requests never enter the Response
    /// cache, ADR 0046; #1047).
    pub(crate) fn suppress_cache_stores(&self) -> NoCacheStoreGuard {
        self.no_cache_store.fetch_add(1, Ordering::AcqRel);
        NoCacheStoreGuard {
            count: Arc::clone(&self.no_cache_store),
        }
    }

    /// Updates the [`PageValue`] carried by this Session's service and shared
    /// workers to the live page's value.
    pub(crate) fn replace_worker_value(&self, value: crate::page_value::PageValue) {
        self.worker_value.replace(value);
    }

    /// The same, its requests answered from `caching` before they leave and
    /// kept in it after, when it is some (ADR 0046).
    pub(crate) fn with_caching(self, caching: Option<Arc<Caching>>) -> Self {
        Self { caching, ..self }
    }

    /// The same, binding top-level navigations and new tabs to `source_domains`
    /// and routing model/Recipe unlisted-domain approvals through `approvals`
    /// (ADR 0056; ticket #745).
    pub(crate) fn with_source_domains(
        self,
        source_domains: Option<Arc<SourceDomains>>,
        approvals: Option<(Approvals, Arc<BrowserRun>, String)>,
    ) -> Self {
        Self {
            source_domains,
            approvals,
            ..self
        }
    }

    /// The same, registering `replay_script` once on each page opened in the
    /// Session when its Run replays a Response recording (ADR 0105, issue 801).
    pub(crate) fn with_replay_script(self, replay_script: Option<String>) -> Self {
        Self {
            replay_script: replay_script.map(Arc::from),
            ..self
        }
    }

    /// The same, suppressing Chromium's implicit `/favicon.ico` subresource
    /// probes on this Session's pages when `suppress_favicon` is true (#2100).
    pub(crate) fn with_suppress_favicon(self, suppress_favicon: bool) -> Self {
        Self {
            suppress_favicon,
            ..self
        }
    }

    /// What its requests are answered from and kept in, when its Run's
    /// cache or recording is on: what it kept in its own partition is
    /// forgotten as it ends.
    pub(crate) fn caching(&self) -> Option<&Arc<Caching>> {
        self.caching.as_ref()
    }

    /// The source domain bounds of this Session, when opened from a bound
    /// source (`running_browser`, `profile_directory`, or `cdp_url` naming
    /// `domains`; ADRs 0056 and 0092).
    pub(crate) fn source_domains(&self) -> Option<&Arc<SourceDomains>> {
        self.source_domains.as_ref()
    }

    /// The time-and-randomness init script to register once on each opened
    /// page of a replaying Run (ADR 0105, issue 801).
    pub(crate) fn replay_script(&self) -> Option<&str> {
        self.replay_script.as_deref()
    }

    /// Whether one of its pages started a main-frame navigation, whoever
    /// started it, that its `load` has not ended.
    pub(crate) fn navigation_pending(&self) -> bool {
        self.pending.any()
    }

    /// Closes it, as its Session ends, once its pages' sides closed: every
    /// Session route ends its subscription.
    pub(crate) fn close(&self) {
        self.routes.close();
    }

    /// Like [`Self::close`], for `Drop` clean-up guards (ADR 0148).
    pub(crate) fn close_on_drop(&self) {
        self.routes.close_on_drop();
    }

    /// Enables CDP `Fetch` on every currently open clean page of this Session
    /// after a Session-level route is armed (#1895).
    pub(crate) async fn ensure_fetch_all(&self) -> Result<(), CallError> {
        for page in self.pending.pages() {
            page.ensure_fetch().await?;
        }
        Ok(())
    }
}

/// Where a handler's failure waits for the call it blocked, or else the
/// next call: the first one left, until a call takes it.
pub(super) type LeftFailure = Arc<Mutex<Option<CallError>>>;

/// One page's side of the interception, or one service worker's: its
/// routes, its Session's, and the first failure a handler left for the
/// next call on the page, or for a worker on any page of its Session.
pub(super) struct PageState {
    routes: Arc<RouteTable>,
    session: Arc<RouteTable>,
    /// The Session's own settings, used at step 7 only when a route override
    /// carries `secret_headers` (ADR 0092, ticket #733).
    own_settings: Values,
    /// Where its handlers' failures wait: the page's own slot, or a
    /// worker's Session's.
    failure: LeftFailure,
    /// Its Session's slot, which a call on the page takes from after the
    /// page's own.
    session_failure: LeftFailure,
    /// The cosmetic rules its Session's Filter lists hold, when any is on.
    cosmetic: Option<Cosmetic>,
    /// Steps 3 to 8 as its Session chose them, for the engine's own
    /// requests from the Session.
    engine_requests: EngineRequests,
    /// Its main frame's navigation, while one is pending.
    navigation: PendingNavigation,
    /// What a service worker's request carrying one of its navigations is
    /// admitted and refused through; none for a service worker's own.
    navigating: Option<NavigatingPage>,
    /// Who asked for the navigation call going on, while it may load a
    /// `file:` URL.
    files: Mutex<Option<Navigator>>,
    /// The method and body of the crawl request whose own document the
    /// navigation call going on fetches, when it is no bodiless `GET`.
    own: Mutex<Option<OwnSent>>,
    /// Whether its Session turns any Filter list on.
    lists_on: bool,
    /// Whether Filter-list blocking is turned off for this page's lifetime
    /// (a sample comparison's blocking-off sample, or a Label that learned
    /// blocking off; ADR 0047, issue 1637).
    filter_lists_off: AtomicBool,
    /// The Clean-up rules version digest held by this page when lists are on.
    lists_version: Option<String>,
    /// Present only when `filter_lists.page_scriptlets` is enabled for this
    /// page's Session (ADR 0047).
    scriptlets: Option<ScriptletsState>,
    /// Whether it is loading once more with blocking off.
    retrying: AtomicBool,
    /// How many of its requests the Filter lists blocked or redirected to a
    /// stand-in.
    lists_blocked: AtomicU64,
    /// `lists_blocked` total captured when the previous main-frame document
    /// settled on this page (ADR 0047, #5213).
    lists_blocked_watermark: AtomicU64,
    /// Document-scoped Filter-list-blocked requests and owning top-level
    /// document tracking, bounded by `MAX_DOCUMENT_LIST_BLOCKS`. Read only when
    /// `has_document_list_blocks` is true, so ordinary navigations with zero
    /// blocked requests pay one acquire atomic load and zero locks (ADR 0140 C5).
    document_list_blocks: Mutex<DocumentListBlocks>,
    /// Lock-free fast-path flag for `document_list_blocks`, always updated
    /// strictly inside `lock(&self.document_list_blocks)`.
    has_document_list_blocks: AtomicBool,
    /// Monotonic generation bumped in [`PageInterception::replace_request`] so
    /// [`PageContext`]'s `in_flight` document URL from an earlier pooled
    /// request is invalidated immediately on reuse (`SparePageMode::Live`, #1065).
    reset_generation: AtomicU64,
    /// How many of those blocked requests were known Wall vendor scripts
    /// (ADR 0052, issue 1637).
    lists_blocked_wall: AtomicU64,
    /// The `page.formats` fields ADR 0047's removal took elements out of on
    /// this page (`RemovedFields` bits; issue 1637).
    removed_fields: AtomicU16,
    /// The domains its Run learned blocking off for.
    learned: Arc<Learned>,
    /// URL patterns blocked on this page by a Hook (`page.block_url`, ADR 0088,
    /// issue 954). Checked only when `has_hook_blocks` is true, so empty `hooks`
    /// pays one relaxed atomic load and zero allocations.
    hook_blocked: Mutex<Vec<UrlPattern>>,
    /// Lock-free fast-path flag for `hook_blocked`.
    has_hook_blocks: AtomicBool,
    /// What it does with each document its main frame receives, when a
    /// program opened it; none for a service worker's own.
    on_document: Option<Arc<dyn OnDocument>>,
    /// Sends the single verification GET for a chunked or content-coded
    /// document on the charset path (ADR 0118, D13, #1783); present only on
    /// pages carrying a document reader.
    charset_refetch: Option<Arc<dyn CharsetRefetch>>,
    /// Handle into the page's events for staging response-stage wire bytes
    /// and checking whether a non-document request's response is wanted.
    pub(super) bodies: PageBodies,
    /// Active discovery-click capture (issue 1087): when set, main-frame
    /// navigations, popup first requests and unsafe requests (`method` not
    /// `GET`/`HEAD`/`OPTIONS`) are recorded and aborted unsent inline on the
    /// interception reader task with no task spawned.
    discovery: Mutex<Option<DiscoverySlot>>,
    /// Its Session's [`SessionInterception::caching`].
    caching: Option<Arc<Caching>>,
    /// Main-frame navigation response held in memory until Block
    /// classification, Page check and consent handling pass (ADRs 0006, 0046,
    /// 0048; issue 795).
    pending_cache: Mutex<Option<PendingCacheStore>>,
    /// `Set-Cookie` values reported by `Network.responseReceivedExtraInfo`,
    /// keyed by CDP `requestId` and bounded so Chromium's omission of
    /// `Set-Cookie` from `Fetch.requestPaused.responseHeaders` never leaks a
    /// cookie-setting response into the `public` Response cache partition
    /// (ADR 0046; issue 795).
    set_cookie_headers: Mutex<std::collections::BTreeMap<String, Vec<String>>>,
    /// Its Product's Block classifier, which keeps blocked responses out of
    /// the Response cache (ADR 0046).
    blocks: Arc<dyn BlockClassifier>,
    /// Set when the current main-frame navigation was answered from the
    /// Response cache so `page.goto` settles its `requests` reservation at 0
    /// and counts only `cache_hits` (ADR 0046, issue 803).
    navigation_cache_hit: AtomicBool,
    /// Original observation times keyed by main-frame `network_id` (Chromium's
    /// `loaderId`), bounded to [`MAX_NAVIGATION_OBSERVATIONS`], when answered
    /// from the Response cache, a Response recording, or routed replay
    /// (ADR 0123). Absence defaults to [`NavigationObservation::Live`].
    pub(super) navigation_observations:
        Mutex<std::collections::VecDeque<(String, NavigationObservation)>>,
    /// Active Wall refetch phase on this page: cache bypass during the single
    /// refetch, stray reload suppression while classifying the reloaded page,
    /// and local first-served document restoration on refusal (ADR 0052; #1071).
    wall_refetch: Mutex<Option<WallRefetchPhase>>,
    /// Whether CDP `Fetch` is wanted on this page (set at start for any page
    /// with rules, or lazily when a route, hook block, discovery capture,
    /// response listener/waiter, or non-plain own fetch is armed on a clean
    /// relayed page; #1895).
    fetch_wanted: AtomicBool,
    /// Initialized once CDP `Fetch.enable` has succeeded on this page (#1895).
    fetch_active: tokio::sync::OnceCell<()>,
    /// The page's driver kept while CDP `Fetch.enable` is deferred on a clean
    /// relayed page (#1895). Cloned (never consumed) on `ensure_fetch()` so
    /// CDP failures and cancellation remain retryable; cleared once `Fetch` is
    /// enabled or on page close.
    deferred_driver: Mutex<Option<PageDriver>>,
    /// Out-of-process child frames attached while `Fetch` was deferred on a
    /// clean relayed page, paired with `fetch_enabled` under one lock so
    /// `children_of` and `ensure_fetch` hand off atomically without dropping
    /// any concurrent child frame (#1895).
    deferred_frames: Mutex<DeferredFrames>,
    /// Whether this page suppresses Chromium's implicit `/favicon.ico`
    /// subresource probes in interception (#2100); always false for workers.
    pub(super) suppress_favicon: bool,
    /// Shared with the owning [`SessionInterception`]: number of active
    /// [`NoCacheStoreGuard`]s (e.g. while temporary `PageRole::WarmUp`
    /// browsing and abort teardown run, ADR 0046; #1047). While non-zero,
    /// neither page nor worker requests are stored in the Response cache.
    pub(super) no_cache_store: Arc<AtomicUsize>,
    /// Cancelled when this page closes (`PageInterception::close` or
    /// `clear_on_close`) so any in-flight `route.fetch` ends promptly with
    /// `closed`.
    pub(super) closed: tokio_util::sync::CancellationToken,
    /// How many of this page's requests (its out-of-process frames' included)
    /// currently wait on a route handler (ADR 0085).
    pub(super) routed: Arc<watch::Sender<usize>>,
}

/// Maximum main-frame navigation observation entries kept on [`PageState`]
/// before evicting the oldest (ADR 0123).
const MAX_NAVIGATION_OBSERVATIONS: usize = 16;

/// When a main-frame navigation's document was originally observed
/// (ADR 0123): live (captured from the page clock), preserved from a Response
/// cache hit or Response recording, or explicitly unknown (e.g. a WARC entry
/// lacking a date).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum NavigationObservation {
    #[default]
    Live,
    At(std::time::SystemTime),
    Unknown,
}

/// Synchronizes lazy `Fetch.enable` between `PageState::ensure_fetch` and
/// concurrent out-of-process child frame attachments in `children_of` (#1895).
struct DeferredFrames {
    fetch_enabled: bool,
    frames: Vec<PageDriver>,
}

/// Whether a page needs CDP `Fetch.enable` upfront or can skip it on a clean
/// relayed Session (#1895).
fn page_needs_fetch(
    session: &SessionInterception,
    driver: &PageDriver,
    blocking: &steps::Blocking,
    page_scriptlets: bool,
    hooks: &PageHooks,
) -> bool {
    let relay_enforces = driver.relay().is_some_and(|relay| !relay.has_exceptions());
    !relay_enforces
        || blocking.lists.is_some()
        || !blocking.choices.block_resources.is_empty()
        || page_scriptlets
        || !session.routes.is_empty()
        || session.signing.is_some()
        || session.send_gpc_header
        || session.caching.is_some()
        || session.source_domains.is_some()
        || driver.value().gate().is_some()
        || driver.reader().is_some()
        || driver.proxy().is_some()
        || driver.egress_handle().http_credentials.is_some()
        || hooks.on_document.is_some()
        || hooks.charset_refetch.is_some()
        || hooks.bodies.has_response_observers()
}

fn scriptlets_state(
    resolved: Option<&goodfetch_engine::settings::Resolved>,
    session: &SessionInterception,
    extra_layer: Option<SettingsLayer>,
    page_scriptlets: bool,
) -> Option<ScriptletsState> {
    let exposed = resolved.is_some_and(goodfetch_engine::settings::Resolved::on_an_exposed_daemon);
    let accounts_enabled = goodfetch_engine::accounts::enabled(resolved, exposed);
    let extra_for_model = resolved
        .and_then(|r| r.effective(&goodfetch_protocol::settings::FILTER_LISTS_EXTRA))
        .is_some_and(|effective| effective.for_model);
    page_scriptlets.then(|| ScriptletsState {
        session_id: session.id.clone(),
        extra_layer,
        extra_for_model,
        accounts_enabled,
        installed: Mutex::new(None),
        pending_record: Mutex::new(None),
    })
}

/// Builds the [`PageState`] owned by a service or shared worker target.
fn worker_page_state(
    shared: &Shared,
    session: &SessionInterception,
    run: &RunPowers,
    policy: &Policy,
    blocking: &steps::Blocking,
) -> Arc<PageState> {
    let owner = run.identity().owner().state_owner();
    Arc::new(PageState {
        routes: Arc::new(RouteTable::owned(owner.clone())),
        session: Arc::clone(&session.routes),
        own_settings: session.own_settings.clone(),
        navigation: PendingNavigation::default(),
        navigating: None,
        failure: Arc::clone(&session.failure),
        session_failure: Arc::clone(&session.failure),
        files: Mutex::owned(None, owner.clone()),
        own: Mutex::owned(None, owner.clone()),
        lists_on: blocking.lists.is_some(),
        filter_lists_off: AtomicBool::new(false),
        lists_version: None,
        scriptlets: None,
        retrying: AtomicBool::new(false),
        lists_blocked: AtomicU64::new(0),
        lists_blocked_watermark: AtomicU64::new(0),
        document_list_blocks: Mutex::owned(DocumentListBlocks::new(), owner.clone()),
        has_document_list_blocks: AtomicBool::new(false),
        reset_generation: AtomicU64::new(0),
        lists_blocked_wall: AtomicU64::new(0),
        removed_fields: AtomicU16::new(0),
        learned: shared.learned(run),
        cosmetic: None,
        engine_requests: EngineRequests {
            policy: policy.clone(),
            blocking: blocking.clone(),
            signing: session.signing.clone(),
            send_gpc_header: session.send_gpc_header,
            caching: session.caching.clone(),
            trace: Some(run.lists.trace.clone()),
        },
        hook_blocked: Mutex::new(Vec::new()),
        has_hook_blocks: AtomicBool::new(false),
        on_document: None,
        charset_refetch: None,
        bodies: PageBodies::default(),
        discovery: Mutex::owned(None, owner.clone()),
        caching: session.caching.clone(),
        pending_cache: Mutex::owned(None, owner.clone()),
        wall_refetch: Mutex::owned(None, owner.clone()),
        set_cookie_headers: Mutex::owned(std::collections::BTreeMap::new(), owner.clone()),
        blocks: shared.blocks(),
        navigation_cache_hit: AtomicBool::new(false),
        navigation_observations: Mutex::owned(std::collections::VecDeque::new(), owner.clone()),
        fetch_wanted: AtomicBool::new(true),
        fetch_active: tokio::sync::OnceCell::from(()),
        deferred_driver: Mutex::owned(None, owner.clone()),
        deferred_frames: Mutex::owned(
            DeferredFrames {
                fetch_enabled: true,
                frames: Vec::new(),
            },
            owner,
        ),
        suppress_favicon: false,
        no_cache_store: Arc::clone(&session.no_cache_store),
        closed: tokio_util::sync::CancellationToken::new(),
        routed: Arc::new(watch::Sender::new(0)),
    })
}

/// A main-frame navigation response waiting for post-load checks (Block
/// classification, Page check, consent wall) before entering the Response
/// cache (ADR 0046).
pub(super) struct PendingCacheStore {
    pub(super) network_id: Option<String>,
    pub(super) request: goodfetch_engine::response_cache::CacheRequest,
    pub(super) head: goodfetch_engine::response_cache::ResponseHead,
    pub(super) body: bytes::Bytes,
    pub(super) scope: goodfetch_engine::response_cache::EntryScope,
}

/// Whether `method` is a safe read-only HTTP method allowed during discovery
/// clicks (issue 1087): `GET`, `HEAD` or `OPTIONS`.
pub(crate) fn is_safe_discovery_method(method: &str) -> bool {
    method.eq_ignore_ascii_case("GET")
        || method.eq_ignore_ascii_case("HEAD")
        || method.eq_ignore_ascii_case("OPTIONS")
}

/// One page's attachment to a [`DiscoveryCapture`].
#[derive(Clone)]
pub(super) struct DiscoverySlot {
    pub(super) capture: Arc<DiscoveryCapture>,
    pub(super) is_popup: bool,
}

/// Recorded state shared between a discovery click on a page and any popup it
/// opens while armed (issue 1087).
pub(crate) struct DiscoveryCapture {
    recorded: Mutex<DiscoveryRecorded>,
    pending_popups: AtomicUsize,
    changed: tokio::sync::watch::Sender<u64>,
}

impl Default for DiscoveryCapture {
    fn default() -> Self {
        let (changed, _) = tokio::sync::watch::channel(0);
        Self {
            recorded: Mutex::new(DiscoveryRecorded::default()),
            pending_popups: AtomicUsize::new(0),
            changed,
        }
    }
}

#[derive(Default)]
struct DiscoveryRecorded {
    urls: Vec<String>,
    aborted: Vec<(String, String)>,
    popups: Vec<PageId>,
}

impl DiscoveryCapture {
    /// Creates an empty capture for one discovery click.
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Notes that the click opened `popup` so it is closed after the click
    /// settles, and marks its first request as pending.
    pub(crate) fn popup_opened(&self, popup: PageId) {
        self.pending_popups.fetch_add(1, Ordering::AcqRel);
        lock(&self.recorded).popups.push(popup);
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Records a discovered navigation or popup URL and wakes any waiter.
    pub(super) fn record_url(&self, url: &str, from_popup: bool) {
        lock(&self.recorded).urls.push(url.to_owned());
        if from_popup {
            let _ = self
                .pending_popups
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    Some(n.saturating_sub(1))
                });
        }
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Records an unsafe request aborted unsent and wakes any waiter.
    pub(super) fn record_aborted(&self, method: &str, url: &str, from_popup: bool) {
        lock(&self.recorded)
            .aborted
            .push((method.to_ascii_uppercase(), url.to_owned()));
        if from_popup {
            let _ = self
                .pending_popups
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    Some(n.saturating_sub(1))
                });
        }
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Whether any navigation URL or aborted unsafe request has been captured.
    pub(crate) fn has_activity(&self) -> bool {
        let recorded = lock(&self.recorded);
        !recorded.urls.is_empty() || !recorded.aborted.is_empty()
    }

    /// How many popups opened by this click are still awaiting their first
    /// intercepted request.
    pub(crate) fn pending_popups(&self) -> usize {
        self.pending_popups.load(Ordering::Acquire)
    }

    /// Subscribes to discovery capture changes before checking state so no
    /// wakeup can be missed between check and await.
    pub(crate) fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// Takes the URLs, aborted unsafe requests and opened popup IDs recorded.
    pub(crate) fn take_all(&self) -> (Vec<String>, Vec<(String, String)>, Vec<PageId>) {
        let mut recorded = lock(&self.recorded);
        (
            std::mem::take(&mut recorded.urls),
            std::mem::take(&mut recorded.aborted),
            std::mem::take(&mut recorded.popups),
        )
    }
}

/// Per-page state for `filter_lists.page_scriptlets: true`.
struct ScriptletsState {
    session_id: SessionId,
    /// The layer that set `filter_lists.extra`, when non-empty.
    extra_layer: Option<SettingsLayer>,
    /// Whether `filter_lists.extra` was supplied by a Client acting for a model.
    extra_for_model: bool,
    /// Whether the Daemon has accounts enabled (`accounts::enabled`).
    accounts_enabled: bool,
    /// The init-script installed for the current document's host, so a later
    /// navigation to another host removes it before installing its own, and
    /// same-host navigations avoid redundant CDP round-trips.
    installed: Mutex<Option<InstalledScriptlets>>,
    /// The most recent scriptlets applied for a main-frame navigation, waiting
    /// to be recorded in Provenance and the Audit log once the document arrives.
    pending_record: Mutex<Option<(String, AppliedScriptlets)>>,
}

struct InstalledScriptlets {
    host: Option<String>,
    id: InitScriptId,
    applied: AppliedScriptlets,
}

/// Filter-list scriptlets installed for an upcoming navigation, to record in
/// Provenance once the document arrives (ADR 0047).
#[derive(Clone)]
pub(crate) struct AppliedScriptlets {
    pub(crate) session_id: SessionId,
    pub(crate) extra_layer: Option<SettingsLayer>,
    pub(crate) built_in: Vec<String>,
    pub(crate) extra: Vec<String>,
}

/// What a crawl request's own document fetch sends in place of the
/// browser's bodiless `GET` (issue 2471).
struct OwnSent {
    /// Its URL, without the fragment no request carries.
    url: url::Url,
    /// Its method and its body.
    overrides: Overrides,
    /// Extra headers merged onto the browser's request headers.
    extra_headers: BTreeMap<String, String>,
    /// Secret placeholder headers returned by `before_request` Hooks or
    /// carried on the crawl request, checked and resolved at every hop of the
    /// main-frame navigation (ADRs 0092 and 0104).
    secret_headers: Option<Arc<HeaderPlaceholders>>,
    /// The origin of the most recent hop of this navigation, used to drop
    /// `Authorization` permanently once any hop goes cross-origin (ADR 0118).
    last_origin: url::Origin,
    /// Whether a cross-origin hop has already occurred in this navigation's
    /// redirect chain, so `Authorization` stays dropped on every subsequent hop.
    authorization_dropped: bool,
    /// Whether the first main-frame request of this own fetch has already been
    /// admitted as `NavigationKind::OwnDocument` (#1621).
    first_admitted: bool,
}

impl PageState {
    /// Whether Response cache stores are currently suppressed on this page's
    /// owning Session (ADR 0046; #1047).
    pub(super) fn cache_store_suppressed(&self) -> bool {
        self.no_cache_store.load(Ordering::Acquire) > 0
    }

    /// Whether `url` matches a subresource block pattern added by a Hook on
    /// this page.
    pub(super) fn blocked_by_hook(&self, url: &str) -> bool {
        if !self.has_hook_blocks.load(Ordering::Relaxed) {
            return false;
        }
        lock(&self.hook_blocked)
            .iter()
            .any(|pattern| pattern.matches(url))
    }

    /// The overrides of the crawl request's own document fetch for the
    /// main-frame request to `url` that no redirect sent, when the
    /// navigation call going on fetches that document.
    fn own(&self, url: &str, paused_headers: RequestHeaders<'_>) -> Option<Overrides> {
        let mut own = lock(&self.own);
        let own = own.as_mut()?;
        let mut url = url::Url::parse(url).ok()?;
        url.set_fragment(None);
        if url != own.url {
            return None;
        }
        own.last_origin = own.url.origin();
        own.authorization_dropped = false;
        let mut overrides = own.overrides.clone();
        if !own.extra_headers.is_empty() {
            let mut merged = paused_headers.by_name();
            for (name, value) in &own.extra_headers {
                merged.retain(|existing, _| !existing.eq_ignore_ascii_case(name));
                merged.insert(name.clone(), value.clone());
            }
            overrides.headers = Some(merged.into_iter().collect());
        }
        Some(overrides)
    }

    /// Extra headers carried across a redirect hop of the crawl request's own
    /// document fetch (ADR 0118): preserves `Content-Type` and other request
    /// headers when a 307/308 keeps the method and body, drops request-body
    /// headers once a 301/302/303 turns the hop into `GET`/`HEAD`, and drops
    /// `Authorization` permanently once the chain goes cross-origin.
    fn own_redirect(
        &self,
        url: &str,
        method: &str,
        paused_headers: RequestHeaders<'_>,
    ) -> Option<Overrides> {
        let mut own = lock(&self.own);
        let own = own.as_mut()?;
        if let Ok(parsed) = url::Url::parse(url) {
            let origin = parsed.origin();
            if origin != own.last_origin {
                own.authorization_dropped = true;
                own.last_origin = origin;
            }
        }
        if own.extra_headers.is_empty() {
            return None;
        }
        let drop_body = matches!(method, "GET" | "HEAD");
        let mut merged = paused_headers.by_name();
        let mut changed = false;
        for (name, value) in &own.extra_headers {
            let is_body_header = [
                "content-encoding",
                "content-language",
                "content-location",
                "content-type",
                "content-length",
            ]
            .iter()
            .any(|header| name.eq_ignore_ascii_case(header));
            if (drop_body && is_body_header)
                || (own.authorization_dropped && name.eq_ignore_ascii_case("authorization"))
            {
                continue;
            }
            merged.retain(|existing, _| !existing.eq_ignore_ascii_case(name));
            merged.insert(name.clone(), value.clone());
            changed = true;
        }
        changed.then(|| Overrides {
            headers: Some(merged.into_iter().collect()),
            ..Overrides::default()
        })
    }

    /// Whether this page is currently loading a crawl request's own document
    /// fetch (ADRs 0093 and 0104).
    pub(super) fn is_own_fetch(&self) -> bool {
        lock(&self.own).is_some()
    }

    /// Returns `true` once for the first main-frame request matching `own.url`
    /// of a crawl request's own document fetch (#1621).
    fn take_own_lead(&self, url: &str) -> bool {
        let mut own = lock(&self.own);
        let Some(own) = own.as_mut() else {
            return false;
        };
        if own.first_admitted {
            return false;
        }
        let Ok(mut parsed) = url::Url::parse(url) else {
            return false;
        };
        parsed.set_fragment(None);
        if parsed != own.url {
            return false;
        }
        own.first_admitted = true;
        true
    }

    /// Sets the crawl request's own document fetch state for this page's main
    /// frame (issue 2471).
    fn set_own(&self, own: OwnFetch<'_>, secret_headers: Option<HeaderPlaceholders>) -> bool {
        let Ok(mut url) = url::Url::parse(own.url) else {
            return false;
        };
        url.set_fragment(None);
        let needs_fetch = own.method != "GET"
            || own.body.is_some()
            || own.headers.is_some_and(|headers| !headers.is_empty())
            || secret_headers.is_some();
        if needs_fetch {
            self.want_fetch();
        }
        let last_origin = url.origin();
        *lock(&self.own) = Some(OwnSent {
            url,
            overrides: Overrides {
                method: (own.method != "GET").then(|| own.method.to_owned()),
                post_data: own.body.map(|body| BASE64.encode(body)),
                ..Overrides::default()
            },
            extra_headers: own.headers.cloned().unwrap_or_default(),
            secret_headers: secret_headers.map(Arc::new),
            last_origin,
            authorization_dropped: false,
            first_admitted: false,
        });
        true
    }

    /// Secret placeholder headers active on the current crawl request's own
    /// main-frame navigation, without advancing cross-origin state (used to
    /// hide secret header names from route views).
    fn own_secrets(&self) -> Option<Arc<HeaderPlaceholders>> {
        lock(&self.own)
            .as_ref()
            .and_then(|own| own.secret_headers.as_ref().map(Arc::clone))
    }

    /// Secret placeholder headers active on the current crawl request's own
    /// main-frame navigation for a hop to `url`, together with whether
    /// `Authorization` has been dropped by a cross-origin hop (ADRs 0104 and
    /// 0118).
    fn own_secrets_for_hop(&self, url: &str) -> Option<(Arc<HeaderPlaceholders>, bool)> {
        let mut guard = lock(&self.own);
        let own = guard.as_mut()?;
        let secrets = own.secret_headers.as_ref().map(Arc::clone)?;
        if let Ok(parsed) = url::Url::parse(url) {
            let origin = parsed.origin();
            if origin != own.last_origin {
                own.authorization_dropped = true;
                own.last_origin = origin;
            }
        }
        Some((secrets, own.authorization_dropped))
    }

    /// Records `Set-Cookie` headers delivered by
    /// `Network.responseReceivedExtraInfo` for `network_id`, attaching them
    /// immediately to any matching pending main-frame cache store or keeping
    /// them (bounded to 256 entries) for `answered_from_store`.
    pub(super) fn note_set_cookie(&self, network_id: String, values: Vec<String>) {
        if let Some(pending) = lock(&self.pending_cache).as_mut()
            && pending.network_id.as_deref() == Some(network_id.as_str())
        {
            for value in values {
                pending.head.headers.push(("set-cookie".to_owned(), value));
            }
            return;
        }
        let mut map = lock(&self.set_cookie_headers);
        if map.len() >= 256
            && let Some(oldest) = map.keys().next().cloned()
        {
            map.remove(&oldest);
        }
        map.entry(network_id).or_default().extend(values);
    }

    /// Marks that the current main-frame navigation was answered from the
    /// Response cache (ADR 0046, issue 803).
    pub(super) fn mark_navigation_cache_hit(&self) {
        self.navigation_cache_hit.store(true, Ordering::Release);
    }

    /// Records the observation time reported by the Response cache, Response
    /// recording, or routed replay for the main-frame navigation identified by
    /// `network_id` (Chromium's `loaderId`, bounded to
    /// [`MAX_NAVIGATION_OBSERVATIONS`]; ADR 0123). Recording `Live` removes any
    /// stored entry for `network_id`, since absence defaults to `Live`.
    pub(super) fn note_navigation_observation(
        &self,
        network_id: Option<&str>,
        observation: NavigationObservation,
    ) {
        let Some(network_id) = network_id else {
            return;
        };
        let mut observations = lock(&self.navigation_observations);
        if let Some(pos) = observations.iter().position(|(id, _)| id == network_id) {
            observations.remove(pos);
        }
        if observation != NavigationObservation::Live {
            if observations.len() >= MAX_NAVIGATION_OBSERVATIONS {
                observations.pop_front();
            }
            observations.push_back((network_id.to_owned(), observation));
        }
    }

    /// Takes any `Set-Cookie` values recorded for `network_id`.
    pub(super) fn take_set_cookie(&self, network_id: Option<&str>) -> Vec<String> {
        let Some(network_id) = network_id else {
            return Vec::new();
        };
        lock(&self.set_cookie_headers)
            .remove(network_id)
            .unwrap_or_default()
    }

    /// Active discovery-click slot, if armed.
    pub(super) fn discovery_slot(&self) -> Option<DiscoverySlot> {
        lock(&self.discovery).clone()
    }

    /// Whether an active discovery-click capture handles and aborts this
    /// request inline on the reader task (zero tasks spawned, `C5.spawns`).
    pub(super) fn discovery_handles(&self, method: &str, navigation: bool) -> bool {
        lock(&self.discovery).is_some() && (navigation || !is_safe_discovery_method(method))
    }

    /// Installs matching Filter-list scriptlets for `url` when
    /// `filter_lists.page_scriptlets` is enabled on this page, replacing any
    /// prior host's scriptlet while reusing an already-installed scriptlet for
    /// the same host.
    pub(super) async fn prepare_page_scriptlets(
        &self,
        cdp: &CdpPage,
        url: &str,
    ) -> Option<AppliedScriptlets> {
        let scriptlets = self.scriptlets.as_ref()?;
        let target_host = url::Url::parse(url)
            .ok()
            .and_then(|parsed| parsed.host_str().map(str::to_ascii_lowercase));
        if self.lists_off(url, false) {
            let previous = lock(&scriptlets.installed).take();
            if let Some(previous) = previous {
                cdp.remove_init_script(previous.id).await;
            }
            *lock(&scriptlets.pending_record) = None;
            return None;
        }
        if let Some(reused) = lock(&scriptlets.installed)
            .as_ref()
            .filter(|installed| installed.host == target_host)
            .map(|installed| installed.applied.clone())
        {
            *lock(&scriptlets.pending_record) = Some((url.to_owned(), reused.clone()));
            return Some(reused);
        }
        let previous = lock(&scriptlets.installed).take();
        if let Some(previous) = previous {
            cdp.remove_init_script(previous.id).await;
        }
        let lists = self.engine_requests.blocking.lists.as_ref()?;
        let allow_extra = !scriptlets.extra_for_model
            && scriptlets.extra_layer.is_some_and(|layer| {
                crate::clean_up_versions::scriptlets_allowed(layer, scriptlets.accounts_enabled)
            });
        let matched = goodfetch_clean_up_rules::cosmetic::PageScriptlets::of(
            lists,
            &self.engine_requests.blocking.choices,
            url,
            allow_extra,
        );
        if matched.is_empty() {
            *lock(&scriptlets.pending_record) = None;
            return None;
        }
        let mut combined = String::new();
        if !matched.built_in.is_empty() {
            combined.push_str(&matched.built_in.script);
            combined.push('\n');
        }
        if !matched.extra.is_empty() {
            combined.push_str(&matched.extra.script);
            combined.push('\n');
        }
        let source = match target_host
            .as_deref()
            .and_then(|host| serde_json::to_string(host).ok())
        {
            Some(host_json) => {
                format!(
                    "(() => {{ if (location.hostname.toLowerCase() !== {host_json}) return;\n{combined}}})();"
                )
            }
            None => format!("(() => {{\n{combined}}})();"),
        };
        match cdp
            .add_init_script(source, "filter_lists.page_scriptlets")
            .await
        {
            Ok(id) => {
                let applied = AppliedScriptlets {
                    session_id: scriptlets.session_id.clone(),
                    extra_layer: scriptlets.extra_layer,
                    built_in: matched.built_in.invocations,
                    extra: matched.extra.invocations,
                };
                *lock(&scriptlets.installed) = Some(InstalledScriptlets {
                    host: target_host,
                    id,
                    applied: applied.clone(),
                });
                *lock(&scriptlets.pending_record) = Some((url.to_owned(), applied.clone()));
                Some(applied)
            }
            Err(failure) => {
                tracing::debug!(
                    %failure,
                    "the page went before its Filter-list scriptlets were installed"
                );
                None
            }
        }
    }

    /// Takes the most recently prepared scriptlets waiting for Provenance /
    /// Audit recording.
    pub(super) fn take_pending_scriptlets(&self) -> Option<(String, AppliedScriptlets)> {
        let scriptlets = self.scriptlets.as_ref()?;
        lock(&scriptlets.pending_record).take()
    }

    /// The registrable domain of an active Wall refetch on this page, if any
    /// (bypassing cache reads and tagging cache stores as `wall_refetch`;
    /// returns `None` while restoring the first-served document so restore
    /// never touches the Response cache).
    pub(super) fn wall_refetch_domain(&self) -> Option<String> {
        match lock(&self.wall_refetch).as_ref()? {
            WallRefetchPhase::Refetching { domain, .. }
            | WallRefetchPhase::SuppressingReloads { domain, .. } => Some(domain.clone()),
            WallRefetchPhase::Restoring(_) => None,
        }
    }

    /// Whether a Wall refetch is currently suppressing stray reloads or
    /// restoring the first-served document, so scheduled disallowed-scheme
    /// navigations from the refused page must not leave stale page failures
    /// (ADR 0052; #1071).
    pub(super) fn is_wall_refetch_suppressing_or_restoring(&self) -> bool {
        matches!(
            lock(&self.wall_refetch).as_ref(),
            Some(WallRefetchPhase::SuppressingReloads { .. } | WallRefetchPhase::Restoring(_))
        )
    }

    /// Captures the decoded main-frame response body read at Fetch Response
    /// stage during an active Wall refetch so S6/S7 classification still has
    /// the original HTTP body even if a non-HTTP replacement (`about:blank` /
    /// `blob:` / `data:`) evicts `PageEvents::staged` and Chromium's
    /// `Network.getResponseBody` buffer (ADR 0052; #1071).
    pub(super) fn note_wall_refetch_body(&self, network_id: &str, bytes: &bytes::Bytes) {
        if let Some(WallRefetchPhase::Refetching { body, .. }) = lock(&self.wall_refetch).as_mut() {
            *body = Some((network_id.to_owned(), bytes.clone()));
        }
    }

    /// Synchronously decides how `dispatch_paused` handles a main-frame
    /// document request while a Wall refetch is active (ADR 0052; #1071):
    /// - in `Refetching`, admits the first non-redirect request and any 3xx
    ///   redirect hop chained from it (matching `network_id` or
    ///   `last_paused_id`), suppressing every other main-frame navigation
    ///   inline (`AbortReason::Aborted`, zero `C5.spawns`);
    /// - in `SuppressingReloads`, suppresses every main-frame navigation;
    /// - in `Restoring`, fulfills the first-served URL locally from memory
    ///   and suppresses every other main-frame navigation.
    pub(super) fn wall_refetch_action(&self, paused: &PausedRequest) -> Option<WallRefetchAction> {
        let mut guard = lock(&self.wall_refetch);
        let phase = guard.as_mut()?;
        match phase {
            WallRefetchPhase::Refetching { admitted, .. } => {
                let network_id = paused.network_id().map(NetworkId::as_str);
                let paused_id = paused.id().as_str();
                match admitted {
                    None if !paused.redirected() => {
                        *admitted = Some(AdmittedRefetch {
                            network_id: network_id.map(str::to_owned),
                            last_paused_id: paused_id.to_owned(),
                        });
                        None
                    }
                    Some(prev)
                        if paused.redirected()
                            && (prev
                                .network_id
                                .as_deref()
                                .is_some_and(|id| network_id == Some(id))
                                || paused.redirected_from()
                                    == Some(prev.last_paused_id.as_str())) =>
                    {
                        if prev.network_id.is_none() {
                            prev.network_id = network_id.map(str::to_owned);
                        }
                        paused_id.clone_into(&mut prev.last_paused_id);
                        None
                    }
                    _ => Some(WallRefetchAction::Suppress),
                }
            }
            WallRefetchPhase::SuppressingReloads { .. } => Some(WallRefetchAction::Suppress),
            WallRefetchPhase::Restoring(restore) => {
                let matches = url::Url::parse(paused.url()).is_ok_and(|mut parsed| {
                    parsed.set_fragment(None);
                    parsed == restore.url
                });
                if matches {
                    Some(WallRefetchAction::Restore(restore.clone()))
                } else {
                    Some(WallRefetchAction::Suppress)
                }
            }
        }
    }

    /// Marks that CDP `Fetch` is wanted on this page.
    pub(super) fn want_fetch(&self) {
        self.fetch_wanted.store(true, Ordering::Release);
    }

    /// Whether CDP `Fetch.enable` is active on this page.
    pub(super) fn is_fetch_active(&self) -> bool {
        self.fetch_active.initialized()
    }

    /// Lazily enables CDP `Fetch` on this page (and any already-attached
    /// out-of-process child frames) if it started as a clean relayed page
    /// without `Fetch` (#1895). `pipeline::dispatch` is already running on the
    /// page and its child frames. Cancel-safe and retryable on CDP failure.
    pub(super) async fn ensure_fetch(self: &Arc<Self>) -> Result<(), CallError> {
        self.want_fetch();
        if self.fetch_active.initialized() {
            return Ok(());
        }
        self.fetch_active
            .get_or_try_init(|| async {
                let Some(driver) = lock(&self.deferred_driver).clone() else {
                    return Ok(());
                };
                let cdp = CdpPage::of(&driver);
                cdp.pause_requests_opening().await?;
                let frames = {
                    let mut deferred = lock(&self.deferred_frames);
                    deferred.fetch_enabled = true;
                    std::mem::take(&mut deferred.frames)
                };
                lock(&self.deferred_driver).take();
                for frame in frames {
                    let frame_cdp = CdpPage::of(&frame);
                    if let Err(failure) = frame_cdp.pause_requests().await {
                        tracing::debug!(%failure, "a deferred child frame went before Fetch was enabled");
                    }
                }
                Ok(())
            })
            .await
            .map(|&()| ())
    }
}

/// What a page a program opened does with each document its main frame
/// receives from the site, whatever started its navigation: its Session's
/// side reads its origin's robots.txt for it (ADR 0086). A handler's page
/// has none: its navigation gate judges its documents (ADR 0087).
pub(crate) trait OnDocument: Send + Sync {
    /// The main frame received the document at `url`, its response arrived;
    /// `steps` are its Session's steps 3 to 8 for the engine's own requests.
    fn received(&self, url: &str, steps: &EngineRequests);
}

/// Outcome of verifying whether a chunked or content-coded document on the
/// browser tier's charset path was cut (ADR 0118, D13, #1783).
pub(crate) enum CharsetVerification {
    /// The second GET delivered a whole body.
    Whole,
    /// The second GET broke off before finishing its body.
    Cut {
        received: u64,
        expected: Option<u64>,
    },
    /// The second GET failed before finishing (lease ended, limit reached, or
    /// network failure).
    Failed(CallError),
    /// The originating navigation was cancelled, timed out, or superseded
    /// before verification finished; withhold the paused response without
    /// storing a stale refusal for a later call (#4914).
    Abandoned,
}

/// What the first intercepted response delivered on the charset path, which
/// the single verification GET must match before the original document is
/// fulfilled (#4914).
#[derive(Clone, Copy, Debug)]
pub(crate) struct CharsetExpected<'a> {
    pub(crate) url: &'a str,
    pub(crate) status: u16,
    pub(crate) body: &'a [u8],
}

/// Sends a single verification GET for a chunked or content-coded document
/// whose charset the document reader supplies (ADR 0118, D13, #1783, #4914).
pub(crate) trait CharsetRefetch: Send + Sync {
    /// Verifies `expected` with a single GET using `steps`, bound to the
    /// originating navigation's `nav` guard captured at Request stage.
    fn verify<'a>(
        &'a self,
        expected: CharsetExpected<'a>,
        steps: &'a EngineRequests,
        nav: NavigationGuard,
    ) -> Pin<Box<dyn Future<Output = CharsetVerification> + Send + 'a>>;
}

/// Async hook invoked after dynamic Session source metadata (such as runtime
/// person-approved `source_domains`) changes so the Session can re-seal
/// `page_sessions.source` (#4784).
pub(crate) type OnSourceChanged =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Per-page document hooks wired into interception when a page opens.
pub(crate) struct PageHooks {
    pub(crate) refusals: Refusals,
    pub(crate) bodies: PageBodies,
    pub(crate) on_document: Option<Arc<dyn OnDocument>>,
    pub(crate) charset_refetch: Option<Arc<dyn CharsetRefetch>>,
    pub(crate) on_source_changed: Option<OnSourceChanged>,
}

/// Steps 3 to 8 of a page's pipeline, as its Session chose them, for a
/// request the engine sends itself from the page's Session: the
/// browser-fetch tier's, which `page.request` sends (ADRs 0020 and 0121).
/// No route sees such a request, as none sees Playwright's
/// `APIRequestContext`'s.
#[derive(Clone)]
pub(crate) struct EngineRequests {
    policy: Policy,
    blocking: steps::Blocking,
    /// An `identified` Session's signer, step 7's last addition.
    signing: Option<Arc<RequestSigner>>,
    /// Whether step 7 injects `Sec-GPC: 1` (Borrowed browser with
    /// `consent.gpc: on`, ADR 0048, issue 758).
    send_gpc_header: bool,
    /// The Session's Response cache and recording source, consulted at step 5.
    caching: Option<Arc<Caching>>,
    /// The Run's trace, where Provenance marks for replayed/cached responses
    /// are recorded when `provenance.log` is on (ADR 0105, issue 802).
    trace: Option<RunTrace>,
}

/// A request the engine sent itself, paused at `id`, as the browser sent
/// it.
pub(crate) struct EngineRequest<'a> {
    pub(crate) id: &'a PausedId,
    pub(crate) url: &'a str,
    pub(crate) method: &'a str,
    pub(crate) headers: RequestHeaders<'a>,
}

impl EngineRequests {
    /// Step 7's engine-owned additions (borrowed GPC header and request signing).
    pub(super) fn additions(&self) -> steps::Additions<'_> {
        steps::Additions {
            signing: self.signing.as_deref(),
            send_gpc_header: self.send_gpc_header,
        }
    }

    /// The Session's egress and domain policy, used to judge redirect hops
    /// before following them.
    pub(crate) fn policy(&self) -> &Policy {
        &self.policy
    }

    /// The Session's Response cache and recording source, if enabled.
    pub(crate) fn caching(&self) -> Option<&Arc<Caching>> {
        self.caching.as_ref()
    }

    /// The same steps with Response cache and `mode: "record"` capture
    /// detached while preserving strict `mode: "replay"` recording
    /// restrictions, so a charset verification GET checks loopback-mapped
    /// hosts live without double-storing and refuses any redirect hop to a
    /// replay-restricted URL unsent (#1783, #4914).
    #[must_use]
    pub(crate) fn without_cache_and_capture(&self) -> Self {
        let mut copy = self.clone();
        copy.caching = self
            .caching
            .as_ref()
            .filter(|caching| caching.replaying() && !caching.recording())
            .cloned();
        copy
    }

    /// The Run's trace for recording Provenance entries.
    pub(crate) fn trace(&self) -> Option<&RunTrace> {
        self.trace.as_ref()
    }

    /// Whether `url` is answered from the Run's Response recording rather than
    /// reached live (ADR 0105, issue 801).
    pub(crate) fn replays_url(&self, url: &str) -> bool {
        self.caching
            .as_ref()
            .is_some_and(|caching| caching.replays_url(url))
    }

    /// Steps 3 to 7 for the request `paused`, sent with `overrides`, and
    /// step 8's command, which pauses its response; its source is its own
    /// URL, since no document of the page sent it.
    ///
    /// # Errors
    ///
    /// `egress_refused` when the domain policy refuses it, and
    /// `navigation_failed` naming `net::ERR_BLOCKED_BY_CLIENT` when the
    /// Filter lists or `browser.block_resources` block it: it goes no
    /// further, and its caller fails it.
    pub(crate) fn send_on(
        &self,
        paused: &EngineRequest<'_>,
        overrides: &Overrides,
    ) -> Result<ContinueRequest, CallError> {
        let url = overrides.url.as_deref().unwrap_or(paused.url);
        let request = steps::Paused {
            id: paused.id,
            url,
            method: overrides.method.as_deref().unwrap_or(paused.method),
            overrides,
            headers: paused.headers,
            kind: ResourceKind::Xhr,
            source_url: url,
            egress: RequestKind::Page,
        };
        let additions = steps::Additions {
            signing: self.signing.as_deref(),
            send_gpc_header: self.send_gpc_header,
        };
        let stepped = if self.replays_url(url) {
            steps::send_on_replaying(&request, &self.policy, &self.blocking, additions, true)
        } else {
            steps::send_on(&request, &self.policy, &self.blocking, additions, true)
        };
        match stepped {
            Ok(steps::Sent::Continue(command)) => Ok(command),
            Ok(steps::Sent::StandIn { .. }) | Err(steps::Stopped::Blocked { .. }) => {
                Err(CallError::new(
                    &NAVIGATION_FAILED,
                    format!(
                        "{url} was blocked by the Session's Filter lists or `browser.block_resources`"
                    ),
                    &NavigationFailedDetails {
                        url: Some(url.to_owned()),
                        error: Some(NetError::BlockedByClient.name().to_owned()),
                    },
                ))
            }
            Err(steps::Stopped::Refused(refused)) => Err(refused.error()),
        }
    }
}

/// The cosmetic rules a page's Session holds (ADR 0047): the embedded
/// Filter lists, shared, and which of them its settings turn on; live
/// hiding and extraction-side removal read them.
#[derive(Clone)]
pub(crate) struct Cosmetic {
    /// The Filter lists of the version the page's Run holds to.
    pub(crate) lists: Arc<FilterLists>,
    /// That version's digest, which keys their selectors in the engine's
    /// cache of compilations.
    pub(crate) version: String,
    /// What the Session's settings choose of them.
    pub(crate) choices: Choices,
    /// The rule lists its Run's pages built, by host.
    pub(crate) hosts: Arc<HostCache>,
}

impl Cosmetic {
    /// The cosmetic rules of step 4's `blocking`, its Filter lists of the
    /// version `version`, when any list is on and `run`'s
    /// `consent.handling` is not `off`, under which no cosmetic rule acts,
    /// live or in extracted content, while the lists still block requests
    /// (#2434); read through `run`'s host cache of `hosts`.
    fn of(
        blocking: &steps::Blocking,
        version: Option<String>,
        run: &RunPowers,
        hosts: &HostCaches,
    ) -> Option<Self> {
        if ConsentHandling::of(run.identity()) == ConsentHandling::Off {
            return None;
        }
        blocking
            .lists
            .as_ref()
            .zip(version)
            .map(|(lists, version)| Self {
                lists: Arc::clone(lists),
                version,
                choices: blocking.choices.clone(),
                hosts: hosts.of(run),
            })
    }
}

/// What a page's Session chose of the Clean-up rules beside its requests'
/// blocking: its cosmetic rules, and its `live_view.hiding`.
pub(crate) struct PageCleanUp {
    /// Its cosmetic rules, when any Filter list is on.
    pub(crate) cosmetic: Option<Cosmetic>,
    /// Its `live_view.hiding`: `auto`, `off` or `always`.
    pub(crate) live_hiding: String,
}

/// A page the interception holds: what its Session chose of the Clean-up
/// rules, what the interception does with each of its children before it
/// runs, and how many of its requests, its out-of-process frames'
/// included, wait on a route handler now.
pub(crate) struct HeldPage {
    pub(crate) page: PageInterception,
    pub(crate) clean_up: PageCleanUp,
    pub(crate) children: OnChild,
    pub(crate) routed: watch::Receiver<usize>,
}

/// A page's side of the interception, as its owner holds it (ADR 0146):
/// its routes, its Filter lists' state, its handlers' failures and its
/// pending navigation, the first and the last two its request part's.
/// Clones share it. Once closed, it answers as for a page the interception
/// does not hold.
#[derive(Clone)]
pub(crate) struct PageInterception {
    state: Arc<PageState>,
    /// The Page ID of the request the page serves now, which its route
    /// handlers' requests and its errors name: its request part's one cell.
    page_id: watch::Receiver<PageId>,
}

impl PageState {
    /// Leaves `error` for the call waiting on the request, or else the next
    /// call on the page, unless an earlier failure waits already.
    fn leave(&self, error: CallError) {
        lock(&self.failure).get_or_insert(error);
    }

    /// Whether step 4's Filter lists are off for a request sent from the
    /// document at `source`: disabled for this page, while the page loads
    /// once more with blocking off, or on a domain its Run learned blocking
    /// off for — checking both `source` and, for non-navigation requests
    /// (`include_top_document`), the owning page's top-level document URL so
    /// cross-origin frames stay unblocked on a learned-off page (ADR 0047
    /// "document or frames").
    fn lists_off(&self, source: &str, include_top_document: bool) -> bool {
        if !self.lists_on {
            return false;
        }
        if self.filter_lists_off.load(Ordering::Acquire) || self.retrying.load(Ordering::Acquire) {
            return true;
        }
        if !self.learned.has_any() {
            return false;
        }
        if self.learned.holds(source) {
            return true;
        }
        if !include_top_document {
            return false;
        }
        let top = lock(&self.document_list_blocks).top_document();
        !top.is_empty() && self.learned.holds(&top)
    }

    /// Current request-replacement generation read by [`PageContext`] to
    /// invalidate stale `in_flight.document` URLs after `replace_request()`.
    fn reset_generation(&self) -> u64 {
        self.reset_generation.load(Ordering::Acquire)
    }

    /// Current main-frame navigation epoch for attaching out-of-process frames.
    fn navigation_epoch(&self) -> u64 {
        lock(&self.document_list_blocks).navigation_epoch()
    }

    /// Counts a request the Filter lists blocked or redirected to a stand-in
    /// and marks it in memory for the current document when `origin` belongs
    /// to it (ADR 0047, ADR 0140 C5; ticket #1065).
    fn blocked_by_lists_with_origin(
        &self,
        url: &str,
        list: goodfetch_clean_up_rules::list::List,
        origin: &ListBlockOrigin<'_>,
    ) {
        let seq = self.lists_blocked.fetch_add(1, Ordering::AcqRel) + 1;
        let mut blocks = lock(&self.document_list_blocks);
        let _ = blocks.record(seq, url, list, origin);
        self.has_document_list_blocks
            .store(blocks.has_any(), Ordering::Release);
    }

    /// Begins tracking a pending main-frame navigation to `url` (with optional
    /// CDP `loader_id`) without mutating committed document state.
    fn begin_navigation_list_blocks(&self, url: &str, loader_id: Option<&str>) {
        let mut blocks = lock(&self.document_list_blocks);
        blocks.begin_navigation(url, loader_id);
        self.has_document_list_blocks
            .store(blocks.has_any(), Ordering::Release);
    }

    /// Cancels a pending main-frame navigation matching `loader_id` when it
    /// ends without committing (`204`/`205`, abort, or load failure), returning
    /// [`CancelOutcome`] so `in_flight.document` is restored even on
    /// `FreshInitial` or `ParkedAfterReset`.
    fn cancel_pending_navigation_list_blocks(&self, loader_id: Option<&str>) -> CancelOutcome {
        let mut blocks = lock(&self.document_list_blocks);
        let outcome = blocks.cancel_pending_navigation(loader_id);
        self.has_document_list_blocks
            .store(blocks.has_any(), Ordering::Release);
        outcome
    }

    /// Cancels a pending main-frame navigation matching `url` when
    /// `Page.downloadWillBegin` converts it into a download, returning
    /// [`CancelOutcome`] so `in_flight.document` is restored.
    fn cancel_pending_navigation_by_url(&self, url: &str) -> CancelOutcome {
        let mut blocks = lock(&self.document_list_blocks);
        let outcome = blocks.cancel_pending_navigation_by_url(url);
        self.has_document_list_blocks
            .store(blocks.has_any(), Ordering::Release);
        outcome
    }

    /// Commits a main-frame document (`Page.frameNavigated`), promoting
    /// matching pending blocks and advancing `navigation_epoch`.
    fn commit_document_list_blocks(&self, loader_id: &str, url: &str) {
        let mut blocks = lock(&self.document_list_blocks);
        blocks.commit(loader_id, url);
        self.has_document_list_blocks
            .store(blocks.has_any(), Ordering::Release);
    }

    /// Updates the committed main-frame document URL after same-document
    /// navigation (`history.pushState`/`replaceState`), returning `true` iff
    /// `in_flight.document` should also be updated (`Committed && pending.is_none()`).
    fn update_committed_url_within_document(&self, url: &str) -> bool {
        lock(&self.document_list_blocks).update_committed_url_within_document(url)
    }

    /// Records a main-frame subrequest `networkId -> loaderId` association and
    /// reconciles any buffered unconfirmed block strictly under the mutex.
    fn observe_request_loader(&self, network_id: String, loader_id: &str) {
        let mut blocks = lock(&self.document_list_blocks);
        blocks.observe_request_loader(network_id, loader_id);
        self.has_document_list_blocks
            .store(blocks.has_any(), Ordering::Release);
    }

    /// Tracks a same-process subframe observed via `Page.frameAttached` or
    /// `Page.frameNavigated` carrying authoritative `parent_id`.
    fn observe_subframe(&self, frame_id: &str, parent_id: Option<&str>, loader_id: Option<&str>) {
        lock(&self.document_list_blocks).observe_subframe(frame_id, parent_id, loader_id);
    }

    /// Detaches a subframe reported by `Page.frameDetached(frame_id, reason)`.
    fn detach_subframe(&self, frame_id: &str, reason: FrameDetachReason) {
        lock(&self.document_list_blocks).detach_subframe(frame_id, reason);
    }

    /// Resets per-document blocks and navigation scope on request replacement
    /// (`PageInterception::replace_request`, ADR 0146).
    fn reset_document_list_blocks(&self) {
        let mut blocks = lock(&self.document_list_blocks);
        blocks.reset();
        self.has_document_list_blocks
            .store(false, Ordering::Release);
    }

    /// Reads the in-memory Filter-list-blocked requests recorded for the
    /// current document (optionally restricted to blocks strictly after
    /// `since_seq`). Lock-free when nothing was blocked.
    fn document_list_blocks(&self, since_seq: Option<u64>) -> Vec<ListBlockedRequest> {
        if !self.has_document_list_blocks.load(Ordering::Acquire) {
            return Vec::new();
        }
        lock(&self.document_list_blocks).snapshot(since_seq)
    }

    /// Counts a blocked request that matched a known Wall vendor script
    /// (ADR 0052).
    fn blocked_wall_script(&self) {
        self.lists_blocked_wall.fetch_add(1, Ordering::AcqRel);
    }
}

/// A page loading with blocking off, until it goes (ADR 0047).
pub(crate) struct ListsOff(Option<Arc<PageState>>);

impl Drop for ListsOff {
    fn drop(&mut self) {
        if let Some(state) = &self.0 {
            state.retrying.store(false, Ordering::Release);
        }
    }
}

/// Locks `mutex`, panicking and ending its owner if an earlier panic
/// interrupted its state (ADR 0148).
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock()
}

impl Interception {
    /// The versions of the Clean-up rules the engine's Runs hold to, which
    /// choose each new Run's (ADR 0047).
    pub(crate) fn versions(&self) -> Arc<Versions> {
        self.shared.versions()
    }

    /// Puts the page whose request's Page ID `page_id` holds, of the
    /// Session whose side is `session`, which `driver` drives for `run`,
    /// under the interception, its own requests and its
    /// frames' answered on `page_tasks`, the Run's identity that starts
    /// tasks on the page's owner: every request of its
    /// target is paused and passes the pipeline from now on, its Clean-up
    /// rules chosen by `own`, the Session's own settings, over the Run's,
    /// each refusal left in `refusals` for the request's failure to carry,
    /// each document its main frame receives handed to `on_document`. It
    /// answers what the Session chose of the Clean-up rules beside its
    /// requests' blocking, and what becomes of the page's children: each
    /// out-of-process frame's requests pass the page's pipeline too, from
    /// before it runs. The responses a response observer keeps are the
    /// page's events' to pass on, never the interception's.
    ///
    /// # Errors
    ///
    /// `setting_invalid` for a domain list of the Run's that holds no host,
    /// and the code of opening a page when the browser refuses to pause its
    /// requests.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the page's requests paused unanswered.
    pub(crate) async fn start(
        &self,
        page_id: &watch::Receiver<PageId>,
        session: &Arc<SessionInterception>,
        driver: &PageDriver,
        PageRun { run, page_tasks }: PageRun<'_>,
        own: &Values,
        hooks: PageHooks,
    ) -> Result<HeldPage, CallError> {
        let resolved = run.identity().settings().map(RunSettings::resolved);
        let policy =
            Policy::of_optional(resolved).map_err(|invalid| invalid.into_call_error(None))?;
        let choices = clean_up::choices(resolved, own);
        let page_scriptlets = clean_up::page_scriptlets(resolved, own);
        let blocked = (!choices.block_resources.is_empty())
            .then(|| clean_up::effective(resolved, own, &BROWSER_BLOCK_RESOURCES).to_string());
        let (blocking, version, extra_layer) = self.shared.blocking(choices, &run.lists).await;
        let clean_up = PageCleanUp {
            cosmetic: self.shared.cosmetic(&blocking, version.clone(), run),
            live_hiding: clean_up::live_hiding(resolved, own),
        };
        if let Some(blocked) = blocked {
            Self::warn_of_blocked_resources(session, run, &blocked).await;
        }
        if page_scriptlets {
            Self::warn_of_page_scriptlets(session, run).await;
        }
        let scriptlets = scriptlets_state(resolved, session, extra_layer, page_scriptlets);
        let (refusals, on_source_changed) =
            (hooks.refusals.clone(), hooks.on_source_changed.clone());
        let needs_fetch = page_needs_fetch(session, driver, &blocking, page_scriptlets, &hooks);
        let state_rules = PageStateRules {
            policy: &policy,
            blocking: &blocking,
            lists_version: version,
            scriptlets,
        };
        let (state, lookups) = self.page_state(
            session,
            NavigatingPage {
                driver: driver.clone(),
                refusals: refusals.clone(),
            },
            run,
            state_rules,
            clean_up.cosmetic.clone(),
            hooks,
            needs_fetch,
        );
        let cdp = CdpPage::of(driver);
        // Subscribe before enabling Fetch or priming relay auth so no
        // non-Fetch event (NavigationScheduled, LoadingFailed,
        // NavigationStarted, WebSocketCreated, 3xx redirect) or paused event
        // is missed on clean relayed pages (#1895).
        let events = cdp.paused_events(true);
        if needs_fetch {
            cdp.pause_requests_opening().await?;
            let _ = state.fetch_active.set(());
        } else {
            // A clean relayed page pauses nothing: prime the Session's browser
            // context with the relay's credentials once so requests go straight
            // through the relay with zero CDP Fetch messages (#1895, #2337).
            driver.prime_relay_auth().await?;
        }
        let rules = InterceptionRules {
            policy: policy.clone(),
            blocking: blocking.clone(),
            lookups: lookups.clone(),
        };
        self.configure_workers(resolved, own, session, driver, run, rules.clone())
            .await?;
        let answers = self.shared.counting_answers(Arc::clone(&state.routed));
        let run = &run.of_page(page_tasks);
        let wiring = ChildWiring {
            state: &state,
            answers: answers.clone(),
        };
        let children = Self::children_of(page_id, wiring, driver, run, rules);
        let context = Arc::new(
            PageContext::new(
                driver.clone(),
                Sender::Page(page_id.clone()),
                Arc::clone(&state),
                answers,
                policy,
                blocking,
                refusals,
                run.clone(),
            )
            .with_lookups(lookups)
            .with_source_domains(
                session.id.clone(),
                session.source_domains.clone(),
                session.approvals.clone(),
                on_source_changed,
            ),
        );
        run.identity().spawn(context.dispatch(events));
        // Join `session.pending` only once `deferred_driver` and
        // `PageContext::dispatch` are live, then recheck `session.routes` in case
        // a concurrent `session.route` arrived while priming auth.
        let page = PageInterception::joined(page_id, &session.pending, &state);
        if !needs_fetch
            && (!session.routes.is_empty() || state.fetch_wanted.load(Ordering::Acquire))
        {
            state.ensure_fetch().await?;
        }
        Ok(HeldPage {
            page,
            clean_up,
            children,
            routed: state.routed.subscribe(),
        })
    }

    /// Configures service and shared worker interception before the page loads.
    async fn configure_workers(
        &self,
        resolved: Option<&goodfetch_engine::settings::Resolved>,
        own: &Values,
        session: &Arc<SessionInterception>,
        driver: &PageDriver,
        run: &RunPowers,
        rules: InterceptionRules,
    ) -> Result<(), CallError> {
        session.replace_worker_value(crate::page_value::PageValue::clone(&driver.value()));
        session
            .pending
            .record_worker_browser(driver.worker_browser());
        let workers = match clean_up::effective(resolved, own, &BROWSER_SERVICE_WORKERS).as_str() {
            Some(BLOCK) => ServiceWorkers::Block,
            _ => ServiceWorkers::Allow(self.workers_of(
                WorkerBinding {
                    session,
                    worker: Worker::Service,
                },
                driver,
                run,
                rules.clone(),
            )),
        };
        driver.shared_workers(self.workers_of(
            WorkerBinding {
                session,
                worker: Worker::Shared,
            },
            driver,
            run,
            rules,
        ));
        driver.service_workers(workers).await
    }

    /// The interception's side of a page of the Session whose side is
    /// `session`, which `navigating` names, for `run`, under the Session's
    /// `policy` and `blocking`, its cosmetic rules `cosmetic` and each
    /// document its main frame receives handed to `on_document`; and the
    /// Session's lookups of an interception-only Session.
    #[expect(
        clippy::too_many_arguments,
        reason = "constructs PageState from start()'s already-resolved interception state"
    )]
    fn page_state(
        &self,
        session: &SessionInterception,
        navigating: NavigatingPage,
        run: &RunPowers,
        rules: PageStateRules<'_>,
        cosmetic: Option<Cosmetic>,
        hooks: PageHooks,
        needs_fetch: bool,
    ) -> (Arc<PageState>, Option<Arc<Lookups>>) {
        let PageStateRules {
            policy,
            blocking,
            lists_version,
            scriptlets,
        } = rules;
        let PageHooks {
            refusals: _,
            bodies,
            on_document,
            charset_refetch,
            on_source_changed: _,
        } = hooks;
        let owner = run.identity().owner().state_owner();
        let deferred_driver = (!needs_fetch).then(|| navigating.driver.clone());
        let state = Arc::new(PageState {
            routes: Arc::new(RouteTable::owned(owner.clone())),
            session: Arc::clone(&session.routes),
            own_settings: session.own_settings.clone(),
            navigation: PendingNavigation::default(),
            navigating: Some(navigating),
            failure: LeftFailure::default(),
            session_failure: Arc::clone(&session.failure),
            files: Mutex::owned(None, owner.clone()),
            own: Mutex::owned(None, owner.clone()),
            lists_on: blocking.lists.is_some(),
            filter_lists_off: AtomicBool::new(false),
            lists_version,
            scriptlets,
            retrying: AtomicBool::new(false),
            lists_blocked: AtomicU64::new(0),
            lists_blocked_watermark: AtomicU64::new(0),
            document_list_blocks: Mutex::owned(DocumentListBlocks::new(), owner.clone()),
            has_document_list_blocks: AtomicBool::new(false),
            reset_generation: AtomicU64::new(0),
            lists_blocked_wall: AtomicU64::new(0),
            removed_fields: AtomicU16::new(0),
            learned: self.shared.learned(run),
            cosmetic,
            engine_requests: EngineRequests {
                policy: policy.clone(),
                blocking: blocking.clone(),
                signing: session.signing.clone(),
                send_gpc_header: session.send_gpc_header,
                caching: session.caching.clone(),
                trace: Some(run.lists.trace.clone()),
            },
            hook_blocked: Mutex::new(Vec::new()),
            has_hook_blocks: AtomicBool::new(false),
            on_document,
            charset_refetch,
            bodies,
            discovery: Mutex::owned(None, owner.clone()),
            caching: session.caching.clone(),
            pending_cache: Mutex::owned(None, owner.clone()),
            wall_refetch: Mutex::owned(None, owner.clone()),
            set_cookie_headers: Mutex::owned(std::collections::BTreeMap::new(), owner.clone()),
            blocks: self.shared.blocks(),
            navigation_cache_hit: AtomicBool::new(false),
            navigation_observations: Mutex::owned(std::collections::VecDeque::new(), owner.clone()),
            fetch_wanted: AtomicBool::new(needs_fetch),
            fetch_active: tokio::sync::OnceCell::new(),
            deferred_driver: Mutex::owned(deferred_driver, owner.clone()),
            deferred_frames: Mutex::owned(
                DeferredFrames {
                    fetch_enabled: needs_fetch,
                    frames: Vec::new(),
                },
                owner,
            ),
            suppress_favicon: session.suppress_favicon,
            no_cache_store: Arc::clone(&session.no_cache_store),
            closed: tokio_util::sync::CancellationToken::new(),
            routed: Arc::new(watch::Sender::new(0)),
        });
        (state, session.lookups.clone())
    }

    /// What the page `page_id`, whose side of the interception is `state`,
    /// whose route answers count its held requests as `answers` does, and
    /// whose driver is `page`, does with each of its children before it
    /// runs: an out-of-process frame's requests pause on its own target and
    /// pass the page's pipeline, under the page's routes, its Session's and
    /// the same steps, each refused one recorded in the Run trace, since
    /// the page's events never see them; a frame whose requests cannot be
    /// paused never runs. A dedicated worker's requests pass its page's
    /// own pipeline already.
    fn children_of(
        page_id: &watch::Receiver<PageId>,
        wiring: ChildWiring<'_>,
        page: &PageDriver,
        run: &RunPowers,
        rules: InterceptionRules,
    ) -> OnChild {
        let ChildWiring { state, answers } = wiring;
        let InterceptionRules {
            policy,
            blocking,
            lookups,
        } = rules;
        let (page_id, state, page, run) = (
            page_id.clone(),
            Arc::clone(state),
            page.clone(),
            run.clone(),
        );
        Arc::new(move |child: &Child| {
            let frame = (child.kind == ChildKind::Frame)
                .then(|| (page.on_child(child.session.clone()), child.url.clone()));
            let frame_epoch = frame.as_ref().map(|_| state.navigation_epoch());
            let gone = child.gone.clone();
            let (page_id, state, answers, run) = (
                page_id.clone(),
                Arc::clone(&state),
                answers.clone(),
                run.clone(),
            );
            let (policy, blocking, lookups) = (policy.clone(), blocking.clone(), lookups.clone());
            Box::pin(async move {
                let Some((frame, url)) = frame else {
                    return true;
                };
                let frame_epoch = frame_epoch.unwrap_or(0);
                let cdp = CdpPage::of(&frame);
                let events = cdp.paused_events(false);
                // Its WebSockets, which no interception sees, are judged as
                // they open.
                if let Err(failure) = cdp.follow_web_sockets().await {
                    tracing::debug!(%failure, "an out-of-process frame went before its WebSockets were followed");
                }
                let needs_pause = {
                    let mut deferred = lock(&state.deferred_frames);
                    if deferred.fetch_enabled {
                        true
                    } else {
                        deferred.frames.push(frame.clone());
                        false
                    }
                };
                if needs_pause && let Err(failure) = cdp.pause_requests().await {
                    tracing::warn!(%failure, "an out-of-process frame's requests could not be paused, so it does not run");
                    return false;
                }
                if gone.is_cancelled() {
                    return false;
                }
                let context = Arc::new(
                    PageContext::new(
                        frame,
                        Sender::Frame(page_id),
                        state,
                        answers,
                        policy,
                        blocking,
                        Refusals::default(),
                        run.clone(),
                    )
                    .with_frame_origin(frame_epoch, gone)
                    .with_lookups(lookups)
                    .with_document(&url),
                );
                run.identity().spawn(context.dispatch(events));
                true
            })
        })
    }

    /// What the Session whose side is `session`, whose page `page` of `run`
    /// its context chose for, does with each service or shared worker of
    /// its sites, as `worker` says, before it runs (ADRs 0014 and 0121): its
    /// requests pause and pass the pipeline as a page's do, under the
    /// Session's routes alone and the same domain policy and Filter lists,
    /// until the worker goes; a service worker's are each recorded in the
    /// Run trace, a shared worker's when refused. Once the Session ended, a
    /// worker does not run. Its requests are answered on the owner of the
    /// browser that attached it (ADR 0146).
    fn workers_of(
        &self,
        binding: WorkerBinding<'_>,
        page: &PageDriver,
        run: &RunPowers,
        rules: InterceptionRules,
    ) -> OnWorker {
        let WorkerBinding { session, worker } = binding;
        let InterceptionRules {
            policy,
            blocking,
            lookups,
        } = rules;
        // The browser keeps this choice, so it holds no driver of the
        // browser and nothing that must end with the Run before the
        // browser does, nor the Session's side, which goes with it.
        let shared = Arc::clone(&self.shared);
        // A worker's requests take its Session's latest live page value so a
        // pooled Session reused across crawl attempts carries the current
        // attempt's lease and navigation gate.
        let value = session.worker_value.clone();
        let (session, egress, run) = (Arc::downgrade(session), page.egress_handle(), run.clone());
        Arc::new(
            move |attached: AttachedTarget, gone: CancellationToken, browser: RunIdentity| {
                let (shared, session, egress, run, value) = (
                    Arc::clone(&shared),
                    Weak::clone(&session),
                    egress.clone(),
                    run.of_page(&browser),
                    value.clone(),
                );
                let (policy, blocking, lookups) =
                    (policy.clone(), blocking.clone(), lookups.clone());
                Box::pin(async move {
                    let Some(session) = session.upgrade().filter(|s| !s.routes.is_closed()) else {
                        return false;
                    };
                    let Some(driver) = session.pending.worker_driver(attached) else {
                        return false;
                    };
                    browser.spawn(driver.reading(None));
                    let log = Arc::new(RequestLog::new(&run.lists.trace));
                    let driver = driver
                        .with_egress(egress)
                        .carrying(value, run.identity().clock());
                    let cdp = CdpPage::of(&driver);
                    let events = cdp.paused_events(false);
                    if let Err(error) = cdp.pause_requests_opening().await {
                        tracing::warn!(%error, ?worker, "a worker's requests could not be paused, so it does not run");
                        return false;
                    }
                    let state = worker_page_state(&shared, &session, &run, &policy, &blocking);
                    let sender = match worker {
                        Worker::Service => Sender::ServiceWorker {
                            session: session.id.clone(),
                            log,
                            pending: Arc::clone(&session.pending),
                        },
                        Worker::Shared => Sender::SharedWorker,
                    };
                    let context = shared.worker_context(
                        WorkerTarget { driver, sender },
                        state,
                        InterceptionRules {
                            policy,
                            blocking,
                            lookups,
                        },
                        run.clone(),
                    );
                    let cleanup = Arc::clone(&context);
                    run.identity().spawn(async move {
                        let cancelled = tokio::select! {
                            () = gone.cancelled() => true,
                            () = context.dispatch(events) => false,
                        };
                        if cancelled {
                            cleanup.clear_on_close();
                        }
                    });
                    true
                })
            },
        )
    }

    /// The cosmetic rules a document a fetch tier served `run` is read with,
    /// as in every tier, HTTP included (ADR 0047): those of the Run's
    /// Filter lists, when any is on, of the version it holds to; none under
    /// `consent.handling: off` (#2434).
    ///
    /// They are made on the Run's first served document and held until the
    /// Run ends, so its Filter lists are compiled once for it.
    pub(crate) async fn served_cosmetic(&self, run: &RunPowers) -> Option<Cosmetic> {
        self.shared.served_cosmetic(run).await
    }

    /// Warns `run`, once for the Session whose side is `session`, that its
    /// `browser.block_resources`, `blocked`, blocks loads the site can see missing,
    /// since few people block images or fonts (ADRs 0047, 0117). It warns
    /// in `standard` and `stealth`, never in `identified`.
    async fn warn_of_blocked_resources(
        session: &SessionInterception,
        run: &RunPowers,
        blocked: &str,
    ) {
        if session.identified || session.warned.swap(true, Ordering::Relaxed) {
            return;
        }
        let session = &session.id;
        let warning = RunWarning {
            code: BLOCK_RESOURCES_VISIBLE.to_owned(),
            message: format!(
                "The Session's `{}` blocks {blocked}: a site can see the missing loads, which few people block.",
                BROWSER_BLOCK_RESOURCES.name
            ),
            sessions: vec![session.0.clone()],
            folder: None,
            path: None,
            details: None,
        };
        if let Err(error) = run.lists.warnings.warn(warning).await {
            tracing::warn!(%error, "the warning of `browser.block_resources` was not kept");
        }
    }

    /// Warns `run`, once for the Session whose side is `session`, that
    /// `filter_lists.page_scriptlets` injects Filter-list scriptlets into
    /// each page's main world (ADR 0047, using ADR 0035's `js_injection`
    /// warning code).
    async fn warn_of_page_scriptlets(session: &SessionInterception, run: &RunPowers) {
        if session.warned_scriptlets.swap(true, Ordering::Relaxed) {
            return;
        }
        let warning = RunWarning {
            code: FINGERPRINT_JS_INJECTION.to_owned(),
            message: format!(
                "The Session's `{}` runs Filter-list scriptlets in the page's main world, which a site can detect.",
                FILTER_LISTS_PAGE_SCRIPTLETS.name
            ),
            sessions: vec![session.id.0.clone()],
            folder: None,
            path: None,
            details: None,
        };
        if let Err(error) = run.lists.warnings.warn(warning).await {
            tracing::warn!(%error, "the warning of `filter_lists.page_scriptlets` was not kept");
        }
    }

    /// Arms a route of `scope` for the requests whose URL `matcher`
    /// matches, whose handler `client` answers under the call `call`'s id.
    /// It is armed when this returns, so a later call's requests reach it;
    /// the [`Armed`] value removes it when dropped.
    ///
    /// # Errors
    ///
    /// `pattern_unsupported` for a pattern the matcher cannot read, and
    /// `closed` for a page or Session the interception does not hold.
    pub(crate) fn arm(
        scope: Scope<'_>,
        matcher: &UrlMatcher,
        client: &Client,
        call: &RequestId,
    ) -> Result<Armed, CallError> {
        let pattern = match matcher {
            UrlMatcher::Glob { pattern } => UrlPattern::glob(pattern)?,
            UrlMatcher::Regex { pattern } => UrlPattern::regex(pattern)?,
        };
        let table = match scope {
            Scope::Page(page) => page.held().map(|state| {
                state.want_fetch();
                Arc::clone(&state.routes)
            }),
            Scope::Session(session) => (!session.routes.is_closed()).then(|| {
                for page in session.pending.pages() {
                    page.want_fetch();
                }
                Arc::clone(&session.routes)
            }),
        }
        .ok_or_else(|| closed(scope))?;
        Ok(table.arm(Route::new(pattern, client.clone(), call.clone())))
    }

    /// Delivers `answer` to the request `route_id` names, now, and answers
    /// once the pipeline acted on it.
    ///
    /// # Errors
    ///
    /// `route_already_handled` for a request answered already or whose
    /// handler ended, and `closed` for an ID the engine never gave.
    pub(crate) fn answer(
        &self,
        route_id: &RouteId,
        answer: Answer,
    ) -> Result<impl Future<Output = Result<Reply, CallError>> + use<>, CallError> {
        self.shared.deliver_answer(route_id, answer)
    }

    /// Steps 3 to 8 for the engine's own requests from the Session whose
    /// side is `session`, of `run`, whose own settings are `own`, as its
    /// pages' would be: its domain policy, the Filter lists and
    /// `browser.block_resources` it chose, and its signer when it is
    /// `identified`, for a request no page of the Session sends.
    ///
    /// # Errors
    ///
    /// `setting_invalid` for a domain list of the Run's that holds no host.
    pub(crate) async fn engine_requests_of(
        &self,
        session: &SessionInterception,
        run: &RunPowers,
        own: &Values,
    ) -> Result<EngineRequests, CallError> {
        let resolved = run.identity().settings().map(RunSettings::resolved);
        let policy =
            Policy::of_optional(resolved).map_err(|invalid| invalid.into_call_error(None))?;
        let choices = clean_up::choices(resolved, own);
        let (blocking, _, _) = self.shared.blocking(choices, &run.lists).await;
        Ok(EngineRequests {
            policy,
            blocking,
            signing: session.signing.clone(),
            send_gpc_header: session.send_gpc_header,
            caching: session.caching.clone(),
            trace: Some(run.lists.trace.clone()),
        })
    }
}

impl PageInterception {
    /// The side, `state`, of the page whose request's Page ID `page_id`
    /// holds, listed among its Session's pages, whose navigations its
    /// service workers' requests may carry.
    fn joined(
        page_id: &watch::Receiver<PageId>,
        pending: &Pending,
        state: &Arc<PageState>,
    ) -> Self {
        pending.join(state);
        Self {
            state: Arc::clone(state),
            page_id: page_id.clone(),
        }
    }

    /// Its page's side of the interception, until it closed.
    fn held(&self) -> Option<&Arc<PageState>> {
        (!self.state.routes.is_closed()).then_some(&self.state)
    }

    /// How many of this page's requests (its out-of-process frames' included)
    /// currently wait on a route handler (ADR 0085).
    pub(crate) fn routed(&self) -> watch::Receiver<usize> {
        self.state.routed.subscribe()
    }

    /// Enables CDP `Fetch` on this page if it was deferred for a clean relayed
    /// Session (#1895).
    pub(crate) async fn ensure_fetch(&self) -> Result<(), CallError> {
        let Some(state) = self.held() else {
            return Ok(());
        };
        state.ensure_fetch().await
    }

    /// Fast-path check before any page operation: enables CDP `Fetch` only if
    /// a route or rule was armed after a clean relayed page opened (#1895).
    pub(crate) async fn ensure_fetch_if_wanted(&self) -> Result<(), CallError> {
        let Some(state) = self.held() else {
            return Ok(());
        };
        if !state.fetch_wanted.load(Ordering::Acquire) || state.fetch_active.initialized() {
            return Ok(());
        }
        state.ensure_fetch().await
    }

    /// What step 4's Filter lists do for its page's document at `url`;
    /// [`Lists::Off`] once it closed or when Filter lists are disabled for
    /// this page.
    pub(crate) fn lists_for(&self, url: &str) -> Lists {
        let Some(state) = self.held() else {
            return Lists::Off;
        };
        if !state.lists_on || state.filter_lists_off.load(Ordering::Acquire) {
            Lists::Off
        } else if let Some(domain) = state.learned.domain_of(url) {
            Lists::LearnedOff(domain)
        } else {
            Lists::On
        }
    }

    /// Disables Filter-list blocking for this page's lifetime (ADR 0047;
    /// issue 1637). The never-block list and `browser.block_resources` stay.
    pub(crate) fn disable_lists(&self) {
        if let Some(state) = self.held() {
            state.filter_lists_off.store(true, Ordering::Release);
        }
    }

    /// Records the `page.formats` fields ADR 0047's extraction-side removal
    /// took elements out of during a read on this page (issue 1637).
    pub(crate) fn record_removed_fields(&self, fields: RemovedFields) {
        if !fields.is_empty()
            && let Some(state) = self.held()
        {
            state
                .removed_fields
                .fetch_or(fields.bits(), Ordering::AcqRel);
        }
    }

    /// Filter-list blocking counts and extraction removal fields recorded
    /// on this page so far (ADRs 0047 and 0052; issue 1637).
    pub(crate) fn sample_facts(&self) -> BrowserSampleFacts {
        self.held()
            .map_or(BrowserSampleFacts::default(), |state| BrowserSampleFacts {
                lists_blocked: state.lists_blocked.load(Ordering::Acquire),
                lists_blocked_wall: state.lists_blocked_wall.load(Ordering::Acquire),
                removed_fields: RemovedFields::from_bits(
                    state.removed_fields.load(Ordering::Acquire),
                ),
            })
    }

    /// How many of its page's requests the Filter lists blocked so far.
    pub(crate) fn lists_blocked(&self) -> u64 {
        self.held()
            .map_or(0, |state| state.lists_blocked.load(Ordering::Acquire))
    }

    /// The `lists_blocked` count captured when the previous main-frame
    /// document settled on this page (#5213).
    pub(crate) fn lists_blocked_watermark(&self) -> u64 {
        self.held().map_or(0, |state| {
            state.lists_blocked_watermark.load(Ordering::Acquire)
        })
    }

    /// Advances the settled `lists_blocked` watermark to the current
    /// `lists_blocked` total (#5213).
    pub(crate) fn advance_lists_blocked_watermark(&self) {
        if let Some(state) = self.held() {
            let current = state.lists_blocked.load(Ordering::Acquire);
            state
                .lists_blocked_watermark
                .store(current, Ordering::Release);
        }
    }

    /// The Filter-list-blocked requests recorded in memory for the current
    /// document, optionally restricted to blocks strictly after `since_seq`
    /// (ADR 0047, ADR 0140 C5; ticket #1065).
    pub(crate) fn document_list_blocks(&self, since_seq: Option<u64>) -> Vec<ListBlockedRequest> {
        self.held()
            .map_or_else(Vec::new, |state| state.document_list_blocks(since_seq))
    }

    /// The Clean-up rules version digest held by its page when Filter lists
    /// are on; `None` when no Filter list is on.
    pub(crate) fn blocking_version(&self) -> Option<String> {
        self.held()?.lists_version.clone()
    }

    /// Resets the main-frame cache-hit flag before starting a new navigation.
    pub(crate) fn clear_navigation_cache_hit(&self) {
        if let Some(state) = self.held() {
            state.navigation_cache_hit.store(false, Ordering::Release);
        }
    }

    /// Returns whether the last main-frame navigation was answered from the
    /// Response cache, clearing the flag.
    pub(crate) fn take_navigation_cache_hit(&self) -> bool {
        self.held()
            .is_some_and(|state| state.navigation_cache_hit.swap(false, Ordering::AcqRel))
    }

    /// Takes the original observation time recorded by interception for the
    /// main-frame navigation whose loader ID is `loader`, removing that entry
    /// and defaulting to `Live` when absent so sibling redirects (`L1`/`L2`)
    /// never steal each other's observation and non-Fetch commits never inherit
    /// an earlier cached or recorded observation (ADR 0123).
    pub(crate) fn take_navigation_observation(
        &self,
        loader: Option<&str>,
    ) -> NavigationObservation {
        let Some(loader) = loader else {
            return NavigationObservation::Live;
        };
        self.held().map_or(NavigationObservation::Live, |state| {
            let mut observations = lock(&state.navigation_observations);
            observations
                .iter()
                .position(|(id, _)| id == loader)
                .and_then(|pos| observations.remove(pos))
                .map_or(NavigationObservation::Live, |(_, obs)| obs)
        })
    }

    /// Commits any main-frame navigation response held in memory to the
    /// Session's Response cache once Block classification, Page check and
    /// consent handling all passed (ADR 0046, issue 795).
    pub(crate) async fn commit_cached_navigation(&self) {
        let Some(state) = self.held() else {
            return;
        };
        let pending = lock(&state.pending_cache).take();
        if let (Some(caching), Some(mut pending)) = (state.caching.as_ref(), pending) {
            for value in state.take_set_cookie(pending.network_id.as_deref()) {
                pending.head.headers.push(("set-cookie".to_owned(), value));
            }
            caching
                .store_scoped(
                    &pending.request,
                    &pending.head,
                    pending.body,
                    &pending.scope,
                )
                .await;
        }
    }

    /// Marks the pending main-frame navigation cache entry as fetched under
    /// `wall.domains` for `domain` (ADR 0052:123), preserving a stricter
    /// `wall_refetch` tag if already set.
    pub(crate) fn tag_pending_cache_wall(&self, domain: &str) {
        if let Some(state) = self.held()
            && let Some(pending) = lock(&state.pending_cache).as_mut()
            && !pending.scope.wall_refetch
        {
            pending.scope = goodfetch_engine::response_cache::EntryScope::wall(domain);
        }
    }

    /// Bypasses Response cache reads and tags stored responses as
    /// `EntryScope::wall_refetch(domain)` for the lifetime of the returned
    /// guard (ADR 0052:123). Starts in `SuppressingReloads` so pre-clear
    /// timers cannot steal the single refetch admission slot before
    /// [`WallRefetchGuard::begin_refetching`] arms the refetch navigation.
    pub(crate) fn wall_refetch(&self, domain: &str) -> WallRefetchGuard {
        let state = self.held().cloned();
        let had_prior_failure = state
            .as_ref()
            .is_some_and(|state| lock(&state.failure).is_some());
        if let Some(state) = &state {
            *lock(&state.wall_refetch) = Some(WallRefetchPhase::SuppressingReloads {
                domain: domain.to_owned(),
                body: None,
            });
        }
        WallRefetchGuard {
            state,
            domain: domain.to_owned(),
            had_prior_failure,
        }
    }

    /// Drops any main-frame navigation response held in memory when Block
    /// classification, Page check or consent handling failed so it never
    /// enters the Response cache (ADR 0046, issue 795).
    pub(crate) fn discard_cached_navigation(&self) {
        if let Some(state) = self.held() {
            lock(&state.pending_cache).take();
        }
    }

    /// Turns the Filter lists off for every request of its page, as it
    /// loads once more with blocking off, until the [`ListsOff`] answered
    /// goes.
    pub(crate) fn lists_off(&self) -> ListsOff {
        let state = self.held().cloned();
        if let Some(state) = &state {
            state.retrying.store(true, Ordering::Release);
        }
        ListsOff(state)
    }

    /// Learns blocking off for the domain of `url` for every page of its
    /// page's Run (ADR 0047), and answers that domain.
    pub(crate) fn learn_off(&self, url: &str) -> Option<String> {
        let domain = domain_key(url)?;
        let state = self.held()?;
        lock(&state.learned.local).insert(domain.clone());
        state.learned.has_local.store(true, Ordering::Release);
        if let Some((run_id, sync)) = &state.learned.sync {
            sync.record_learned(run_id, &domain);
        }
        Some(domain)
    }

    /// The cosmetic rules of its page's Session, when any of its Filter
    /// lists is on.
    pub(crate) fn cosmetic(&self) -> Option<Cosmetic> {
        self.held()?.cosmetic.clone()
    }

    /// When `filter_lists.page_scriptlets` is enabled on this page, installs
    /// the `+js(...)` scriptlets matching `url` (ADR 0047), replacing any
    /// prior host's scriptlet. Called before `Page.navigate` and on every
    /// intercepted main-frame navigation (redirects, reloads, back/forward,
    /// and link clicks) so cross-host navigations evaluate the target host's
    /// scriptlets.
    pub(crate) async fn prepare_page_scriptlets(
        &self,
        cdp: &CdpPage,
        url: &str,
    ) -> Option<AppliedScriptlets> {
        let state = self.held()?;
        state.prepare_page_scriptlets(cdp, url).await
    }

    /// Takes the scriptlets most recently applied by interception or
    /// navigation preparation, together with the URL they matched.
    pub(crate) fn take_pending_scriptlets(&self) -> Option<(String, AppliedScriptlets)> {
        self.held()?.take_pending_scriptlets()
    }

    /// Steps 3 to 8 of its page's pipeline, for a request the engine sends
    /// itself from its Session.
    ///
    /// # Errors
    ///
    /// `closed` once it closed.
    pub(crate) fn engine_requests(&self) -> Result<EngineRequests, CallError> {
        self.held()
            .map(|state| state.engine_requests.clone())
            .ok_or_else(|| closed(Scope::Page(self)))
    }

    /// Lets its page's main frame load a `file:` URL, as `navigator` asked,
    /// until the [`FilesAllowed`] answered goes: the navigation call's hops
    /// are then judged as the call's (the `file:` rule, spec #564).
    pub(crate) fn allow_files(&self, navigator: Navigator) -> FilesAllowed {
        let state = self.held().cloned();
        if let Some(state) = &state {
            *lock(&state.files) = Some(navigator);
        }
        FilesAllowed(state)
    }

    /// Has its page's main frame fetch `own`'s document with its method and
    /// body, until the [`OwnFetchSent`] answered goes: each request for its
    /// URL that no redirect sent, the load once more with blocking off
    /// included, and holding routes on the crawl request's own document fetch
    /// to Hook rules (ADR 0104).
    pub(crate) fn send_own(
        &self,
        own: OwnFetch<'_>,
        secret_headers: Option<HeaderPlaceholders>,
    ) -> OwnFetchSent {
        let state = self.held().cloned();
        if let Some(state) = &state
            && !state.set_own(own, secret_headers)
        {
            // Its navigation fails on the URL, sending nothing.
            return OwnFetchSent(None);
        }
        OwnFetchSent(state)
    }

    /// Registers a glob URL pattern blocked by a Hook on this page (ADR 0088,
    /// issue 954). Matching non-navigation requests fail as `BlockedByClient`.
    ///
    /// # Errors
    ///
    /// `pattern_unsupported` if `glob` is not a valid URL pattern, or `closed`
    /// if the page has closed.
    pub(crate) fn block_url(&self, glob: &str) -> Result<(), CallError> {
        let pattern = UrlPattern::glob(glob)?;
        let state = self.held().ok_or_else(|| closed(Scope::Page(self)))?;
        lock(&state.hook_blocked).push(pattern);
        state.has_hook_blocks.store(true, Ordering::Release);
        state.want_fetch();
        Ok(())
    }

    /// Judges whether the `javascript:` URL `url` may run in its page's
    /// main frame, whose document is at `document_url`: only where the
    /// page's domain policy allows that document's origin (ADR 0014).
    ///
    /// # Errors
    ///
    /// `egress_refused` when the policy refuses it, and `closed` once it
    /// closed.
    pub(crate) fn judge_javascript(&self, url: &str, document_url: &str) -> Result<(), CallError> {
        let requests = self.engine_requests()?;
        egress::judge_javascript(url, document_url, &requests.policy)
            .map_err(|refused| refused.error())
    }

    /// The failure a handler left on its page for its next call, or else
    /// on its Session (a Session route's, on a service worker's request),
    /// taken.
    pub(crate) fn take_failure(&self) -> Option<CallError> {
        let state = self.held()?;
        let own = lock(&state.failure).take();
        own.or_else(|| lock(&state.session_failure).take())
    }

    /// Arms discovery-click interception on this page until the returned
    /// [`DiscoveryArmed`] guard drops (issue 1087).
    pub(crate) fn arm_discovery(&self, capture: Arc<DiscoveryCapture>) -> DiscoveryArmed {
        let state = self.held().cloned();
        if let Some(state) = &state {
            state.want_fetch();
            *lock(&state.discovery) = Some(DiscoverySlot {
                capture,
                is_popup: false,
            });
        }
        DiscoveryArmed(state)
    }

    /// Returns the page's active discovery-click capture, if armed, so a popup
    /// opened by the click attaches to the same capture.
    pub(crate) fn discovery(&self) -> Option<Arc<DiscoveryCapture>> {
        let state = self.held()?;
        lock(&state.discovery)
            .as_ref()
            .map(|slot| Arc::clone(&slot.capture))
    }

    /// Attaches a popup opened during a discovery click to its opener's
    /// capture so the popup's first navigation or unsafe request is recorded
    /// and aborted unsent.
    pub(crate) fn set_popup_discovery(&self, capture: Arc<DiscoveryCapture>) {
        if let Some(state) = self.held() {
            state.want_fetch();
            *lock(&state.discovery) = Some(DiscoverySlot {
                capture,
                is_popup: true,
            });
        }
    }

    /// Closes it, as its page ends: its own routes' subscriptions end, and
    /// a navigation pending on its page, whose `load` never comes now,
    /// gives back the permit a service worker's request took for it. Its
    /// Session's routes stay with its other pages.
    pub(crate) fn close(&self) {
        if self.held().is_some() {
            self.state.closed.cancel();
            self.state.routes.close();
            self.state.navigation.ended();
            lock(&self.state.deferred_driver).take();
            lock(&self.state.deferred_frames).frames.clear();
        }
    }

    /// Its page's request part was replaced (ADR 0146): the earlier
    /// request's routes' subscriptions end, the failure a handler left for
    /// its next call goes, and a navigation pending on its page gives back
    /// the permit a service worker's request took for it. Its Filter lists'
    /// state and its Session's routes and failures stay with the page.
    pub(crate) fn replace_request(&self) {
        if let Some(state) = self.held() {
            state.routes.replace_request();
            lock(&state.failure).take();
            state.navigation.ended();
            state.filter_lists_off.store(false, Ordering::Release);
            state.lists_blocked.store(0, Ordering::Release);
            state.lists_blocked_watermark.store(0, Ordering::Release);
            state.reset_document_list_blocks();
            state.reset_generation.fetch_add(1, Ordering::AcqRel);
            state.lists_blocked_wall.store(0, Ordering::Release);
            state.removed_fields.store(0, Ordering::Release);
            lock(&state.hook_blocked).clear();
            state.has_hook_blocks.store(false, Ordering::Release);
            lock(&state.pending_cache).take();
            lock(&state.wall_refetch).take();
            state.navigation_cache_hit.store(false, Ordering::Release);
            lock(&state.navigation_observations).clear();
            lock(&state.set_cookie_headers).clear();
            lock(&state.discovery).take();
        }
    }
}

/// The single admitted main-frame navigation (and its 3xx redirect chain)
/// permitted during [`WallRefetchPhase::Refetching`] (ADR 0052; #1071).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AdmittedRefetch {
    pub(super) network_id: Option<String>,
    pub(super) last_paused_id: String,
}

/// Active Wall refetch phase on a page (ADR 0052; #1071).
#[derive(Clone)]
pub(super) enum WallRefetchPhase {
    /// Performing the single uncached reload/navigation for `domain`,
    /// admitting only the first non-redirect main-frame request and its
    /// HTTP redirect hops.
    Refetching {
        domain: String,
        admitted: Option<AdmittedRefetch>,
        body: Option<(String, bytes::Bytes)>,
    },
    /// Holding main-frame reloads off during `Storage.clearDataForOrigin`,
    /// post-refetch classification, consent waiting, or refusal teardown.
    SuppressingReloads {
        domain: String,
        body: Option<(String, bytes::Bytes)>,
    },
    /// Refetch was refused; fulfilling the first-served URL locally from
    /// memory and aborting any other main-frame navigation until restore settles.
    Restoring(WallRestoreDocument),
}

/// First-served document bytes fulfilled locally during a refused Wall refetch
/// restore (ADR 0052; #1071).
#[derive(Clone)]
pub(super) struct WallRestoreDocument {
    pub(super) url: url::Url,
    pub(super) status: u16,
    pub(super) content_type: String,
    pub(super) body: bytes::Bytes,
}

/// Interception action taken for a main-frame document request during a Wall
/// refetch suppression or restore phase.
pub(super) enum WallRefetchAction {
    Suppress,
    Restore(WallRestoreDocument),
}

/// Scopes a page's active Wall refetch phase (cache bypass, single-request
/// refetch admission, reload suppression, and first-served document
/// restoration) until dropped (ADR 0052; #1071).
pub(crate) struct WallRefetchGuard {
    state: Option<Arc<PageState>>,
    domain: String,
    had_prior_failure: bool,
}

impl WallRefetchGuard {
    /// Opens the single-navigation admission slot right before sending the
    /// Wall refetch's `Page.reload` / `Page.navigate` (after
    /// `Storage.clearDataForOrigin` completes under `SuppressingReloads`).
    pub(crate) fn begin_refetching(&self) {
        if let Some(state) = &self.state {
            *lock(&state.wall_refetch) = Some(WallRefetchPhase::Refetching {
                domain: self.domain.clone(),
                admitted: None,
                body: None,
            });
        }
    }

    /// Suppresses any client-initiated main-frame reload while classifying the
    /// reloaded document, awaiting Consent verdicts, or tearing down a refused
    /// refetch, preserving any Fetch-staged refetch response body for S6/S7
    /// classification.
    pub(crate) fn suppress_reloads(&self) {
        if let Some(state) = &self.state {
            let mut guard = lock(&state.wall_refetch);
            let body = match guard.as_mut() {
                Some(
                    WallRefetchPhase::Refetching { body, .. }
                    | WallRefetchPhase::SuppressingReloads { body, .. },
                ) => body.take(),
                _ => None,
            };
            *guard = Some(WallRefetchPhase::SuppressingReloads {
                domain: self.domain.clone(),
                body,
            });
        }
    }

    /// Returns the Fetch-staged UTF-8 (lossy) response body captured for
    /// `request_id` during this Wall refetch, if any, even after a non-HTTP
    /// replacement (`about:blank`/`blob:`/`data:`) evicted `PageEvents::staged`
    /// and Chromium's `Network.getResponseBody` buffer (ADR 0052; #1071).
    pub(crate) fn response_body_text(&self, request_id: &str) -> Option<String> {
        let base = request_id
            .split_once('#')
            .map_or(request_id, |(base, _)| base);
        let state = self.state.as_ref()?;
        let guard = lock(&state.wall_refetch);
        let (stored_id, bytes) = match guard.as_ref()? {
            WallRefetchPhase::Refetching { body, .. }
            | WallRefetchPhase::SuppressingReloads { body, .. } => body.as_ref()?,
            WallRefetchPhase::Restoring(_) => return None,
        };
        (stored_id == base).then(|| String::from_utf8_lossy(bytes).into_owned())
    }

    /// Clears any page-level interception failure (`PageState.failure`, e.g.
    /// `egress_refused` from a refused refetch redirect or scheduled
    /// disallowed scheme) accrued during this Wall refetch, preserving any
    /// failure that already waited before the refetch began as well as
    /// Session-level and dialog failures (ADR 0052; #1071).
    pub(crate) fn clear_refetch_failure(&self) {
        if !self.had_prior_failure
            && let Some(state) = &self.state
        {
            lock(&state.failure).take();
        }
    }

    /// Arms local fulfillment of `url` with the first-served document bytes
    /// while aborting any other main-frame navigation until this guard drops.
    pub(crate) fn begin_restore(
        &self,
        url: &str,
        status: u16,
        content_type: String,
        body: &[u8],
    ) -> bool {
        let Some(state) = &self.state else {
            return false;
        };
        let Ok(mut parsed) = url::Url::parse(url) else {
            return false;
        };
        parsed.set_fragment(None);
        *lock(&state.wall_refetch) = Some(WallRefetchPhase::Restoring(WallRestoreDocument {
            url: parsed,
            status,
            content_type,
            body: bytes::Bytes::copy_from_slice(body),
        }));
        true
    }
}

impl Drop for WallRefetchGuard {
    fn drop(&mut self) {
        if let Some(state) = &self.state
            && let Some(mut guard) = state.wall_refetch.lock_on_drop()
        {
            *guard = None;
        }
    }
}

/// Releases one active Response cache store suppression guard on a Session
/// when dropped (ADR 0046; #1047).
pub(crate) struct NoCacheStoreGuard {
    count: Arc<AtomicUsize>,
}

impl Drop for NoCacheStoreGuard {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The main frame of a page loading `file:` URLs for a navigation call,
/// until it goes.
pub(crate) struct FilesAllowed(Option<Arc<PageState>>);

impl Drop for FilesAllowed {
    fn drop(&mut self) {
        if let Some(state) = &self.0
            && let Some(mut files) = state.files.lock_on_drop()
        {
            *files = None;
        }
    }
}

/// The main frame of a page fetching a crawl request's own document with
/// its method and body, until it goes.
pub(crate) struct OwnFetchSent(Option<Arc<PageState>>);

impl Drop for OwnFetchSent {
    fn drop(&mut self) {
        if let Some(state) = &self.0
            && let Some(mut own) = state.own.lock_on_drop()
        {
            *own = None;
        }
    }
}

/// Discovery-click interception armed on a page until it drops (issue 1087).
pub(crate) struct DiscoveryArmed(Option<Arc<PageState>>);

impl Drop for DiscoveryArmed {
    fn drop(&mut self) {
        if let Some(state) = &self.0
            && let Some(mut discovery) = state.discovery.lock_on_drop()
        {
            *discovery = None;
        }
    }
}

/// `closed` for a page or Session the interception does not hold.
fn closed(scope: Scope<'_>) -> CallError {
    match scope {
        Scope::Page(page) => crate::errors::page_closed(&page.page_id.borrow()),
        Scope::Session(session) => crate::errors::session_closed(&session.id),
    }
}
