//! One page's pipeline: each request its target pauses goes through the
//! steps the interception lists, in order, answered by the page's reader,
//! or as a task of the page's Run when its verdict waits.
//! Steps 3 to 8 for what the last route sends on are [`steps`]'s, but for
//! two asked here once [`steps`] built the command that sends it on: step
//! 5, the Response cache ([`cached`]), which judges the request as it
//! leaves, and step 6, the page's navigation gate, which waits. A
//! document's response pauses too, for the gate to judge.
//!
//! Size: one paused request's way through the steps, each of which reads
//! and answers the same held request on the same page; the steps' pure
//! judgement, the routes, the answers and the pending navigations are in
//! their own modules.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::pin::Pin;
use std::sync::{Arc, Weak};

use crate::sync::Mutex;

use bytes::Bytes;
use data_encoding::BASE64;
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use goodfetch_clean_up_rules::matching::ResourceKind;
use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_engine::client::{ClientRequestError, Sent};
use goodfetch_engine::egress::{self, Gate, Policy, Refused, RequestKind};
use goodfetch_engine::mask::Masks;
use goodfetch_engine::net_error::NetError;
use goodfetch_engine::response_limits::Limits;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_trace::RequestLog;
use goodfetch_engine::runs::outcome::record_outcome;
use goodfetch_engine::tasks;
use goodfetch_protocol::hook::is_allowed_crawl_secret_header;
use goodfetch_protocol::jsonrpc::ErrorData;
use goodfetch_protocol::page::events::RequestFailure;
use goodfetch_protocol::page::functions::{
    PAGE_VALUE_INVALID, PageValueDirection, PageValueInvalidDetails, PageValueKind,
};
use goodfetch_protocol::page::route::{
    AbortReason, PAGE_HANDLER_FAILED, PageHandler, PageHandlerFailedDetails, RouteFetched,
    RouteHandled, RouteId, RouteRequest,
};
use goodfetch_protocol::page::{
    NAVIGATION_FAILED, NavigationFailedDetails, PageId, RequestFailed, ServiceWorkerRequest,
    SessionId,
};
use goodfetch_protocol::secrets::{
    SECRET_INPUT_REFUSED, SecretInputRefusedDetails, SecretInputRefusedReason,
};
use tokio::sync::{oneshot, watch};

use super::answers::{Answer, Answers, Fulfillment, Reply, already_handled};
use super::authentication;
use super::hops;
use super::lookups::Lookups;
use super::navigations::Pending;
use super::routes::Route;
use super::steps::{self, Blocking, Overrides, Stopped, entries};
use super::{CharsetVerification, PageState, RunPowers, is_safe_discovery_method, lock};
use crate::approvals::{ApprovalAction, ApprovalWait, Approvals, SourceDomains};
use crate::browser_run::BrowserRun;
use crate::cdp::driver::{NavigationGuard, PageDriver, cdp_response};
use crate::cdp::{
    AuthChallenge, CdpPage, ContinueRequest, Fulfill, Header, InterceptionEvent,
    InterceptionEvents, LoadingFailed, NetworkId, PausedId, PausedRequest, RedirectHop,
};
use crate::errors::{Closed, closed, gate_failure, gate_refused};
use crate::page_events::{Refusals, StagedBody};
use crate::page_value::{
    DocumentResponse, Navigation, NavigationGate, NavigationKind, Permit, ReadDocument, Reader,
    Reading, RedirectAction, RedirectResponse, Refusal, SiteResponse,
};
use crate::paused_body;
use crate::proxy::{self, PROXY_STATUS, ProxyPermit};

mod cached;
#[cfg(test)]
mod tests;

/// Whose requests a pipeline holds.
pub(crate) enum Sender {
    /// A page's, which the Page ID of the request it serves names, as its
    /// request part is replaced (ADR 0146).
    Page(watch::Receiver<PageId>),
    /// An out-of-process frame's of a page, whose target is not the page's:
    /// they pass the page's routes, and its page's events never see them,
    /// so each one refused is recorded in the Run trace at once.
    Frame(watch::Receiver<PageId>),
    /// A site's service worker's, which belongs to no page, of the Session
    /// `session`: each one is recorded in the Run trace's request `log`
    /// (ADR 0121) and checks the Session's `pending` navigations for carried
    /// navigation permits.
    ServiceWorker {
        session: SessionId,
        log: Arc<RequestLog>,
        pending: Arc<Pending>,
    },
    /// A shared worker's, which belongs to no page: each one refused is
    /// recorded in the Run trace at once.
    SharedWorker,
}

impl Sender {
    /// The Page ID of the request the page serves now, when a page or one
    /// of its frames sends the requests.
    fn page_id(&self) -> Option<PageId> {
        match self {
            Self::Page(page_id) | Self::Frame(page_id) => Some(page_id.borrow().clone()),
            Self::ServiceWorker { .. } | Self::SharedWorker => None,
        }
    }

    /// Whether a page or one of its frames sends the requests.
    fn is_pages(&self) -> bool {
        matches!(self, Self::Page(_) | Self::Frame(_))
    }

    /// Whether a refusal is recorded in the Run trace at once, since no
    /// page's events report the sender's requests: a frame's or a shared
    /// worker's.
    fn records_at_once(&self) -> bool {
        matches!(self, Self::Frame(_) | Self::SharedWorker)
    }
}

/// What the pipeline of one page, or of one service worker, holds.
pub(super) struct PageContext {
    driver: PageDriver,
    /// The primitives that answer the page's paused requests.
    cdp: CdpPage,
    sender: Sender,
    state: Arc<PageState>,
    answers: Answers,
    policy: Policy,
    blocking: Blocking,
    /// The refusals the page's requests then carry.
    refusals: Refusals,
    run: RunPowers,
    /// The requests a `fetch` sent on, waiting for their response to be
    /// paused, by the interception's ID, each with its network ID: a
    /// request that fails first, or a target that goes, drops its waiter.
    responses: Mutex<BTreeMap<PausedId, Fetching>>,
    /// The requests sent on with their response paused for the Response
    /// cache, by the interception's ID: a request that fails first, or a
    /// target that goes, drops it.
    storing: Mutex<BTreeMap<PausedId, cached::Storing>>,
    /// Recorded response sequence numbers keyed by network ID so a late
    /// `LoadingFailed` after a disconnect marks the recorded response cut.
    recorded_responses: Mutex<BTreeMap<String, u64>>,
    /// A service worker's requests that carry a page's navigation, sent on
    /// with their response paused for the gate to judge, by the
    /// interception's ID: the page each carries a navigation of.
    carried: Mutex<BTreeMap<PausedId, Weak<PageState>>>,
    /// Service-worker-carried navigations currently following a 3xx redirect,
    /// keyed by CDP `NetworkId` and prior `PausedId`, so every redirect hop
    /// re-runs gate and mandatory proxy Permit admission (bounded to
    /// [`CARRIED_REDIRECT_LIMIT`]).
    carried_redirects: Mutex<BTreeMap<String, Weak<PageState>>>,
    /// The URL of the main frame's document last sent on: the source the
    /// Filter lists judge a request without a `Referer` by.
    document: Mutex<Arc<str>>,
    /// The requests the Session's proxy credentials were given for.
    authenticated: Mutex<Authenticated>,
    /// Secret headers added by a route override, keyed by CDP `NetworkId`, so
    /// a redirect hop to another domain drops any header whose bound domains
    /// do not include that hop's host (ADR 0092, ticket #733).
    secret_headers: Mutex<BTreeMap<NetworkId, SecretHeaderDomains>>,
    /// The permit the page's navigation gate gave the main frame's
    /// navigation for its latest hop, and that navigation's network ID,
    /// held until the next hop, the navigation's failure or the page's
    /// `load` event.
    permit: Mutex<Option<(Option<NetworkId>, Permit)>>,
    /// The Permit the Session's proxy's limits gave the main frame's
    /// navigation for its latest hop, a program's own included, and that
    /// navigation's network ID, held as `permit` is (ADRs 0053 and 0088).
    proxy_permit: Mutex<Option<(Option<NetworkId>, ProxyPermit)>>,
    /// On a Borrowed browser, or a launched one with no relay, its lookups,
    /// through which the engine resolves each request's host itself, the
    /// Run's `network.resolve` mapping first, and judges its answers, since
    /// no relay is under that browser (ADR 0056; #2435).
    lookups: Option<Arc<Lookups>>,
    /// Source domain bounds checked on top-level navigations at step 3
    /// (ADR 0056; ticket #745).
    source_domains: Option<(SessionId, Arc<SourceDomains>)>,
    /// Shared Human pause approval registry for model/Recipe unlisted-domain
    /// navigation prompts (ADR 0056; ticket #745).
    approvals: Option<(Approvals, Arc<BrowserRun>, String)>,
    /// Async hook invoked after runtime `source_domains` approval mutates
    /// `bounds` so `page_sessions.source` is re-sealed (#4784).
    on_source_changed: Option<super::OnSourceChanged>,
    /// Monotonic send instants of gated navigation requests in flight, keyed
    /// by interception ID, so [`Self::responded`] measures send-to-response
    /// latency for `NavigationGate::answered` (#1621). Bounded to 64 entries.
    sent_at: Mutex<BTreeMap<PausedId, (Option<NetworkId>, tokio::time::Instant)>>,
    /// Request-stage [`NavigationGuard`] snapshots for in-flight main-frame
    /// document requests, keyed by [`NetworkId`] (falling back to [`PausedId`])
    /// and preserved across redirects of the same [`NetworkId`] (#4914).
    navigation_guards: Mutex<NavigationGuards>,
    /// The Run trace's request log, where a refusal no page's event
    /// reports is recorded.
    log: Arc<RequestLog>,
    /// The Run's response-size limits, read once on page open instead of per
    /// fetched or staged response (C5-7, #1895).
    response_limits: Limits,
    /// Bounded map of in-flight requests tracked only while CDP `Fetch` is off
    /// on a clean relayed page so `Network.responseReceivedExtraInfo` 3xx
    /// redirects to disallowed schemes can be checked against `hops::redirect`
    /// (ADRs 0017 and 0120, #1895).
    in_flight_requests: Mutex<BTreeMap<String, InFlightRequest>>,
}

/// Request metadata held while a non-`Fetch` clean relayed page's request is
/// in flight so 3xx `Location` redirects to non-HTTP schemes are refused.
struct InFlightRequest {
    url: String,
    method: String,
    main_document: bool,
}

/// Maximum number of non-`Fetch` in-flight requests tracked per page.
const IN_FLIGHT_LIMIT: usize = 512;

/// Maximum number of carried Service Worker redirect trackers retained on one
/// worker pipeline (STYLE.md: every buffer is bounded).
const CARRIED_REDIRECT_LIMIT: usize = 64;

/// Maximum number of in-flight main-frame navigation guards retained per page
/// (STYLE.md: every buffer is bounded).
const NAVIGATION_GUARD_LIMIT: usize = 64;

/// Key for per-navigation [`NavigationGuard`] entries captured at Request
/// stage: prefers [`NetworkId`] so redirect hops preserve the originating
/// navigation's guard, falling back to [`PausedId`] when absent (#4914).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum NavigationGuardKey {
    Network(NetworkId),
    Paused(PausedId),
}

/// Bounded map of Request-stage [`NavigationGuard`] snapshots for in-flight
/// main-frame document requests (#4914).
#[derive(Default)]
struct NavigationGuards {
    seq: u64,
    entries: BTreeMap<NavigationGuardKey, (u64, NavigationGuard)>,
}

impl NavigationGuards {
    fn key_of(paused: &PausedRequest) -> NavigationGuardKey {
        match paused.network_id() {
            Some(net_id) => NavigationGuardKey::Network(net_id.clone()),
            None => NavigationGuardKey::Paused(paused.id().clone()),
        }
    }

    fn record(&mut self, paused: &PausedRequest, make: impl FnOnce() -> NavigationGuard) {
        let key = Self::key_of(paused);
        if self.entries.contains_key(&key) {
            return;
        }
        if paused.network_id().is_none()
            && let Some(prev) = paused.redirected_from()
            && let Some(carried) = self
                .entries
                .remove(&NavigationGuardKey::Paused(PausedId::new(prev.to_owned())))
        {
            self.entries.insert(key, carried);
            return;
        }
        self.evict_if_full();
        self.seq = self.seq.wrapping_add(1);
        self.entries.insert(key, (self.seq, make()));
    }

    fn restore(&mut self, paused: &PausedRequest, nav: NavigationGuard) {
        let key = Self::key_of(paused);
        if !self.entries.contains_key(&key) {
            self.evict_if_full();
        }
        self.seq = self.seq.wrapping_add(1);
        self.entries.insert(key, (self.seq, nav));
    }

    fn take(&mut self, paused: &PausedRequest) -> Option<NavigationGuard> {
        let primary = Self::key_of(paused);
        self.entries
            .remove(&primary)
            .or_else(|| {
                paused.network_id().and_then(|_| {
                    self.entries
                        .remove(&NavigationGuardKey::Paused(paused.id().clone()))
                })
            })
            .map(|(_, nav)| nav)
    }

    fn remove_network(&mut self, network_id: &str) {
        self.entries.retain(|key, _| match key {
            NavigationGuardKey::Network(id) => id.as_str() != network_id,
            NavigationGuardKey::Paused(_) => true,
        });
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    fn evict_if_full(&mut self) {
        if self.entries.len() >= NAVIGATION_GUARD_LIMIT
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (seq, _))| *seq)
                .map(|(key, _)| key.clone())
        {
            self.entries.remove(&oldest);
        }
    }
}

/// `(header_name, bound_domains)` pairs tracked per `NetworkId` for redirect
/// stripping (ADR 0092, ticket #733).
type SecretHeaderDomains = Vec<(String, Vec<String>)>;

/// A request a `fetch` sent on: its network ID, and where its paused
/// response goes.
struct Fetching {
    network_id: Option<NetworkId>,
    response: oneshot::Sender<PausedRequest>,
}

/// Which side issued an HTTP authentication challenge for a paused request:
/// the Session's proxy/egress relay (`407`) and the origin site (`401`) share
/// the same CDP `requestId` on one navigation, so each is answered once
/// independently (ADRs 0053 and 0092).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum AuthScope {
    Proxy,
    Server,
}

/// The latest requests credentials were given for, keyed by `(request, scope)`,
/// so a second 407 or second 401 for the same request is a refusal while a
/// relay 407 never suppresses a site's 401 (STYLE.md: every buffer is bounded).
#[derive(Default)]
struct Authenticated {
    requests: BTreeSet<(PausedId, AuthScope)>,
    order: VecDeque<(PausedId, AuthScope)>,
}

/// The most `(request, scope)` entries [`Authenticated`] keeps.
const AUTHENTICATED_LIMIT: usize = 1024;

impl Authenticated {
    /// Records `(request, scope)`; whether it was recorded already.
    fn seen(&mut self, request: &PausedId, scope: AuthScope) -> bool {
        let key = (request.clone(), scope);
        if self.requests.contains(&key) {
            return true;
        }
        if self.order.len() == AUTHENTICATED_LIMIT
            && let Some(oldest) = self.order.pop_front()
        {
            self.requests.remove(&oldest);
        }
        self.requests.insert(key.clone());
        self.order.push_back(key);
        false
    }
}

impl PageContext {
    #[expect(
        clippy::too_many_arguments,
        reason = "one value per part of a page's pipeline, each its own owner's"
    )]
    pub(super) fn new(
        driver: PageDriver,
        sender: Sender,
        state: Arc<PageState>,
        answers: Answers,
        policy: Policy,
        blocking: Blocking,
        refusals: Refusals,
        run: RunPowers,
    ) -> Self {
        let owner = run.identity().owner().state_owner();
        let response_limits = Limits::of_run(run.identity().settings());
        Self {
            cdp: CdpPage::of(&driver),
            driver,
            sender,
            state,
            answers,
            policy,
            blocking,
            refusals,
            responses: Mutex::owned(BTreeMap::new(), owner.clone()),
            storing: Mutex::owned(BTreeMap::new(), owner.clone()),
            recorded_responses: Mutex::owned(BTreeMap::new(), owner.clone()),
            carried: Mutex::owned(BTreeMap::new(), owner.clone()),
            carried_redirects: Mutex::owned(BTreeMap::new(), owner.clone()),
            document: Mutex::owned(Arc::from(""), owner.clone()),
            authenticated: Mutex::owned(Authenticated::default(), owner.clone()),
            secret_headers: Mutex::owned(BTreeMap::new(), owner.clone()),
            permit: Mutex::owned(None, owner.clone()),
            proxy_permit: Mutex::owned(None, owner.clone()),
            lookups: None,
            source_domains: None,
            approvals: None,
            on_source_changed: None,
            sent_at: Mutex::owned(BTreeMap::new(), owner.clone()),
            navigation_guards: Mutex::owned(NavigationGuards::default(), owner.clone()),
            log: Arc::new(RequestLog::new(&run.lists.trace)),
            response_limits,
            in_flight_requests: Mutex::owned(BTreeMap::new(), owner),
            run,
        }
    }

    /// The same, on an out-of-process frame whose document the browser
    /// named `url` when it attached it: the source the Filter lists judge
    /// its requests without a `Referer` by.
    pub(super) fn with_document(self, url: &str) -> Self {
        let owner = self.run.identity().owner().state_owner();
        Self {
            document: Mutex::owned(Arc::from(url), owner),
            ..self
        }
    }

    /// The same, on a browser no relay is under, whose requests' hosts the
    /// engine resolves through `lookups`, when it is one.
    pub(super) fn with_lookups(self, lookups: Option<Arc<Lookups>>) -> Self {
        Self { lookups, ..self }
    }

    /// The same, checking top-level navigations against `source_domains` at
    /// step 3 (ADR 0056; ticket #745).
    pub(super) fn with_source_domains(
        self,
        session_id: SessionId,
        source_domains: Option<Arc<SourceDomains>>,
        approvals: Option<(Approvals, Arc<BrowserRun>, String)>,
        on_source_changed: Option<super::OnSourceChanged>,
    ) -> Self {
        Self {
            source_domains: source_domains.map(|bounds| (session_id, bounds)),
            approvals,
            on_source_changed,
            ..self
        }
    }

    /// Reads the page's paused requests until its target goes or the owner its
    /// tasks start on is cancelled, each through the pipeline: one whose verdict
    /// waits, for a route's handler, the page's navigation gate or its proxy's
    /// Permit, as a task of its own, any other answered by the reader itself
    /// (#2269). A cancelled owner's reader answers nothing more: what it
    /// answers itself goes with it (ADR 0146).
    pub(super) async fn dispatch(self: Arc<Self>, mut events: InterceptionEvents) {
        let mut answering = Answering::new(self.run.identity().clone());
        let owner = self.run.identity().owner().clone();
        loop {
            let event = tokio::select! {
                () = owner.cancelled() => return,
                event = events.next() => event,
                Some(()) = answering.next(), if !answering.is_empty() => continue,
            };
            let Some(event) = event else {
                break;
            };
            match event {
                InterceptionEvent::Loaded => self.on_loaded(),
                InterceptionEvent::NavigationStarted {
                    frame,
                    url,
                    same_document,
                } => {
                    if self.sender.is_pages()
                        && frame == self.driver.main_frame().as_str()
                        && !same_document
                    {
                        self.state.navigation.started(&url);
                    }
                }
                // A navigation the page schedules to a scheme no request may use
                // sends no request the interception pauses: it is refused here.
                InterceptionEvent::NavigationScheduled { frame, url } => {
                    self.scheduled(&frame, &url);
                }
                InterceptionEvent::RequestSent {
                    network_id,
                    url,
                    method,
                    frame,
                    document,
                    redirect,
                } => {
                    self.request_sent(
                        network_id,
                        url,
                        method,
                        frame.as_deref(),
                        document,
                        redirect,
                    );
                }
                InterceptionEvent::LoadingFailed(failed) => self.loading_failed(&failed),
                InterceptionEvent::ResponseExtra {
                    network_id,
                    set_cookie,
                    redirect,
                } => {
                    if !set_cookie.is_empty() {
                        self.state.note_set_cookie(network_id.clone(), set_cookie);
                    }
                    if let Some((status, location)) = redirect {
                        self.response_redirect(&network_id, status, &location);
                    }
                }
                InterceptionEvent::WebSocketCreated { url } => self.web_socket(&url),
                InterceptionEvent::AuthRequired(required) => {
                    let waits = self.authentication_waits(&required);
                    let answered = Arc::clone(&self);
                    answering.take(waits, async move { answered.authenticate(required).await });
                }
                InterceptionEvent::Paused(paused) => self.dispatch_paused(paused, &mut answering),
            }
        }
        // The target went: no `fetch` it sent on gets a response now, and what
        // the reader answers itself ends as the browser fails its answers.
        self.clear_on_close();
        answering.drain().await;
    }

    /// Hands `paused` to the `fetch` that waits for its response, or runs it
    /// through the pipeline.
    fn dispatch_paused(self: &Arc<Self>, paused: PausedRequest, answering: &mut Answering) {
        let at_response = paused.at_response();
        if !at_response && self.main_document(&paused) {
            self.record_navigation_guard(&paused);
        }
        self.received(&paused);
        if at_response && let Some(waiting) = lock(&self.responses).remove(paused.id()) {
            let _ = waiting.response.send(paused);
            return;
        }
        let waits = if at_response {
            self.response_waits(&paused)
        } else {
            self.request_waits(&paused)
        };
        let context = Arc::clone(self);
        answering.take(waits, async move {
            if at_response {
                // A response no `fetch` waits for goes on as it came, once
                // the navigation gate judged a document's.
                context.responded(&paused).await;
            } else {
                context.intercept(paused).await;
            }
        });
    }
}

/// The answers the Page's reader runs itself, for the paused requests whose
/// verdict needs no wait: each runs on the reader's task, none on one of its
/// own, and a task one starts counts on `C5.spawns` (ADR 0140).
struct Answering {
    answers: FuturesUnordered<Pin<Box<dyn Future<Output = ()> + Send>>>,
    run: RunIdentity,
}

impl Answering {
    fn new(run: RunIdentity) -> Self {
        Self {
            answers: FuturesUnordered::new(),
            run,
        }
    }

    fn is_empty(&self) -> bool {
        self.answers.is_empty()
    }

    async fn next(&mut self) -> Option<()> {
        self.answers.next().await
    }

    async fn drain(&mut self) {
        while self.answers.next().await.is_some() {}
    }

    /// Runs `answer` as a task of the Run when it `waits`, or else on the
    /// reader's task. A cancelled owner stops the spawned answer at once, as
    /// `dispatch` drops `answers` on cancel (ADR 0146).
    fn take(&mut self, waits: bool, answer: impl Future<Output = ()> + Send + 'static) {
        if waits {
            let stopping = self.run.owner().child_token();
            self.run.spawn(async move {
                tokio::select! {
                    biased;
                    () = stopping.cancelled() => {}
                    () = answer => {}
                }
            });
        } else {
            let counted = self.run.metrics().counted_work().clone();
            self.answers.push(Box::pin(tasks::counting_starts(
                counted,
                Row::InterceptedSpawns,
                answer,
            )));
        }
    }
}

/// Why a service worker's request carrying a page's navigation was not admitted.
enum WorkerAdmitError {
    Gate(Refusal, Option<Arc<PageState>>),
    Proxy(CallError, Arc<PageState>),
}

/// Outcome of Step 6 ([`PageContext::admit_gate`]) needed when sending the
/// request on.
enum GateAdmitted {
    /// Normal navigation or non-carried request.
    None,
    /// First main-frame request of a crawl request's own fetch, whose
    /// `NavigationGate::admit` already settled the lead send (#1621).
    OwnDocument,
    /// Service worker request carrying a page's navigation.
    Carried(Arc<PageState>),
}

/// A paused request as it goes: as the page sent it, with the overrides of
/// the routes it passed.
struct Held {
    paused: PausedRequest,
    overrides: Overrides,
    /// Whether it loads the document of the page's main frame, so the
    /// navigation waits on it.
    navigation: bool,
    /// Whether this main-frame document fetch belongs to a crawl request's own
    /// document load (ADR 0104), holding routes to Hook rules.
    own_fetch: bool,
}

impl Held {
    fn url(&self) -> &str {
        self.overrides.url.as_deref().unwrap_or(self.paused.url())
    }

    fn method(&self) -> &str {
        self.overrides
            .method
            .as_deref()
            .unwrap_or(self.paused.method())
    }

    fn body_base64(&self) -> Option<String> {
        self.overrides
            .post_data
            .clone()
            .or_else(|| self.paused.body().map(|body| BASE64.encode(&body)))
    }

    /// Takes `overrides` over its own, part by part.
    fn apply(&mut self, overrides: Overrides) {
        self.overrides = std::mem::take(&mut self.overrides).then(overrides);
    }

    /// The request as a route sees it, with Playwright's values (ADR
    /// 0085's #703 note): without the Session's cookies or any Secret
    /// placeholder header owned by the navigation, its body masked with
    /// `masks` as the page's events mask it.
    fn view(
        &self,
        masks: &Masks,
        hidden_secrets: Option<&crate::placeholders::HeaderPlaceholders>,
    ) -> RouteRequest {
        let mut headers = self.overrides.headers.as_ref().map_or_else(
            || {
                let mut headers = self.paused.headers().by_name();
                headers.remove(COOKIE);
                headers
            },
            |headers| headers.iter().cloned().collect(),
        );
        if let Some(secrets) = hidden_secrets {
            headers.retain(|name, _| !secrets.contains_header(name));
        }
        RouteRequest {
            url: self.url().to_owned(),
            method: self.method().to_owned(),
            headers,
            resource_type: self.paused.resource_type(),
            is_navigation_request: self.paused.loads_document(),
            post_data: self
                .overrides
                .post_data
                .clone()
                .or_else(|| self.paused.post_data(masks)),
        }
    }
}

/// The header of the Session's cookies.
const COOKIE: &str = "cookie";

/// What `secret_input_refused` names the Session's cookies by: the SDK's
/// entry that reads them.
const SESSION_COOKIES: &str = "session.cookies";

/// What a route did with a request.
enum Routed {
    /// It passed it to the route before, with these overrides.
    Fallback(Overrides),
    /// It ended there, answered or sent on.
    Ended,
}

/// Where a request a route answered stands.
enum Stage {
    /// Waiting for its first answer.
    Unanswered,
    /// Sent on by `fetch`, its response paused at this interception ID,
    /// what `fetch` took of it, and any page whose Service Worker navigation
    /// it carried.
    Fetched {
        taken: Taken,
        carried: Option<Arc<PageState>>,
    },
}

/// What a single response-stage `Fetch.getResponseBody` call returned.
pub(super) enum ReadBody {
    /// The whole content-decoded body bytes.
    Whole(Bytes),
    /// The browser gave no body or Base64 that did not decode.
    Missing,
    /// The browser's answer exceeded one CDP message.
    PastAMessage,
}

impl ReadBody {
    /// The bytes as a slice, empty when none were read.
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Whole(bytes) => bytes.as_ref(),
            Self::Missing | Self::PastAMessage => &[],
        }
    }
}

/// Result of judging a paused document response by the page's navigation gate.
enum DocumentJudgment {
    /// The gate refused the document and answered it with a blank page.
    Refused(CallError),
    /// The gate allowed the document (or no gate applied), carrying the body
    /// when the gate read it.
    Allowed(Option<ReadBody>),
}

/// What a route's `fetch` took of the response it got.
enum Taken {
    /// Nothing: the response still goes on as it came (carrying its staged
    /// outcome when the navigation gate already read its body).
    Nothing(Option<StagedBody>),
    /// Its body, read whole from the browser's stream or a Response
    /// recording: the response goes on as this, its body after any
    /// content coding, with its Base64 form encoded once (C5-7, #1895).
    Body {
        status: u16,
        headers: Vec<Header>,
        body: Bytes,
        body_base64: String,
    },
    /// Part of its body, until a limit refused it: the rest is gone, so the
    /// request fails rather than go on.
    Refused,
}

impl PageContext {
    /// Answers a 407 or 401 the browser reports as [`authentication`]
    /// says, once per request; a proxy's refusal on the page's own document
    /// leaves `proxy_auth_failed` for the navigation (ADR 0053).
    async fn authenticate(&self, required: AuthChallenge) {
        let navigation =
            required.loads_document() && required.frame() == self.driver.main_frame().as_str();
        let scope = if required.by_proxy() {
            AuthScope::Proxy
        } else {
            AuthScope::Server
        };
        let id = required.paused_id();
        let challenged = authentication::answer(&self.driver, &required, || {
            lock(&self.authenticated).seen(&id, scope)
        })
        .await;
        let cancel_navigation = navigation
            && matches!(challenged.response, crate::cdp::AuthAnswer::Cancel)
            && challenged.refused.is_some();
        if let Some(refused) = challenged.refused {
            record_outcome(self.run.identity(), refused.code());
            if navigation {
                self.state.leave(refused);
            }
        }
        let credentials_given = challenged.credentials_given;
        if credentials_given && navigation && self.driver.value().gate().is_some() {
            self.record_sent_at(&id, None);
        }
        let answered = self
            .cdp
            .continue_with_auth(&required, challenged.response)
            .await;
        if cancel_navigation {
            // Under `chrome-headless-shell`, `CancelAuth` alone leaves a
            // pending navigation hanging until its deadline (issue 3296);
            // `Page.stopLoading` aborts it at once so `page.goto` surfaces the
            // refused error immediately.
            let _ = self.cdp.stop_loading().await;
        }
        match answered {
            Err(failure) => {
                tracing::debug!(%failure, "the request that asked for credentials was gone");
            }
            // The navigation leaves only now, with the credentials: its
            // gate hears that send too (ADR 0086).
            Ok(()) if credentials_given && navigation => {
                self.driver.sent(required.url()).await;
            }
            Ok(()) => {}
        }
    }

    /// Hands the document whose response is paused at `paused` to the page
    /// whose main frame receives it, this pipeline's own or the one whose
    /// navigation a service worker's request carried, when a program opened
    /// it (ADR 0086): a response the site answered, whatever started the
    /// navigation and whatever a route then does with it, a redirect's
    /// excepted, whose last hop is the document.
    fn received(&self, paused: &PausedRequest) {
        if !paused.responded() || cdp_response::redirects(paused.status()) {
            return;
        }
        let state = if self.main_document(paused) {
            Some(Arc::clone(&self.state))
        } else {
            lock(&self.carried).get(paused.id()).and_then(Weak::upgrade)
        };
        if let Some(state) = state
            && let Some(on_document) = &state.on_document
        {
            on_document.received(paused.url(), &state.engine_requests);
        }
    }

    /// Whether the verdict on the request paused at `paused` waits: for a
    /// route's handler, when a route answers its URL, or for the page's
    /// navigation gate or its proxy's Permit, on a hop of the main frame's
    /// navigation or a service worker's request that may carry one.
    fn request_waits(&self, paused: &PausedRequest) -> bool {
        if self
            .state
            .discovery_handles(paused.method(), self.main_document(paused))
        {
            return false;
        }
        let url = paused.url();
        if self.state.routes.matches_any(url) || self.state.session.matches_any(url) {
            return true;
        }
        let gated = self.driver.value().gate().is_some();
        let proxied = self.driver.proxy().is_some();
        if self.main_document(paused) {
            if let Some((_, bounds)) = &self.source_domains
                && bounds.requires_human_approval()
                && bounds.check_url(url).is_err()
            {
                return true;
            }
            gated || proxied
        } else {
            (gated || proxied) && matches!(self.sender, Sender::ServiceWorker { .. })
        }
    }

    /// Whether the verdict on the response paused at `paused`, which no
    /// `fetch` waits for, waits: for the page's navigation gate's judgement
    /// of a document, or for the proxy's Permit a main-frame document's or
    /// service-worker-carried navigation's hop gives back.
    fn response_waits(&self, paused: &PausedRequest) -> bool {
        let document = self.main_document(paused);
        let carried = lock(&self.carried).contains_key(paused.id());
        if (document || carried) && self.driver.proxy().is_some() {
            return true;
        }
        let responded = paused.responded();
        if document
            && responded
            && !cdp_response::redirects(paused.status())
            && self.driver.reader().is_some()
        {
            return true;
        }
        let judged = responded && self.driver.value().gate().is_some();
        judged && (document || carried)
    }

    /// Whether the answer to `required` waits: the credentials for the main
    /// frame's navigation are told to its navigation gate.
    fn authentication_waits(&self, required: &AuthChallenge) -> bool {
        required.loads_document()
            && required.frame() == self.driver.main_frame().as_str()
            && self.driver.value().gate().is_some()
    }

    /// Whether `paused` is a request, or a response, of the document of
    /// the page's main frame: a service worker has none.
    fn main_document(&self, paused: &PausedRequest) -> bool {
        self.sender.is_pages()
            && paused.loads_document()
            && paused.frame() == self.driver.main_frame().as_str()
    }

    /// Runs one paused request through the pipeline.
    async fn intercept(&self, paused: PausedRequest) {
        let navigation = self.main_document(&paused);
        if navigation {
            self.record_navigation_guard(&paused);
        }
        if let Some(slot) = self.state.discovery_slot() {
            let method = paused.method();
            let url = paused.url();
            if !is_safe_discovery_method(method) {
                if navigation {
                    self.drop_navigation_guard(&paused);
                }
                slot.capture.record_aborted(method, url, slot.is_popup);
                let _ = self.cdp.fail(paused.id(), AbortReason::Aborted).await;
                return;
            }
            if navigation {
                self.drop_navigation_guard(&paused);
                slot.capture.record_url(url, slot.is_popup);
                let _ = self.cdp.fail(paused.id(), AbortReason::Aborted).await;
                return;
            }
        }
        let own_fetch = navigation && self.state.is_own_fetch();
        let mut held = Held {
            paused,
            overrides: Overrides::default(),
            navigation,
            own_fetch,
        };
        // Step 1: a crawl request's own document fetch has its Hooks
        // applied already (ADR 0104); nothing here runs a Hook. Its method
        // and body replace the browser's `GET` on the main frame's request
        // for its URL, unless a redirect sent it, so the routes see the
        // request it is (issue 2471).
        if held.navigation {
            if !held.paused.redirected() {
                if let Some(own) = self.state.own(held.paused.url(), held.paused.headers()) {
                    held.apply(own);
                }
            } else if let Some(own) = self.state.own_redirect(
                held.paused.url(),
                held.paused.method(),
                held.paused.headers(),
            ) {
                held.apply(own);
            }
        }
        // Step 2: page routes, the latest first, then Session routes.
        let routes = self
            .state
            .routes
            .latest_first()
            .into_iter()
            .chain(self.state.session.latest_first());
        // Settled handlers' reply futures are awaited at the end of this route
        // task rather than spawning a second watcher task per route (C5-2, #1895).
        let mut watchers = Vec::new();
        let mut settled = false;
        for route in routes {
            if !route.matches(held.url()) {
                continue;
            }
            match self.ask(&route, &mut held, &mut watchers).await {
                Routed::Fallback(overrides) => held.apply(overrides),
                Routed::Ended => {
                    settled = true;
                    break;
                }
            }
        }
        if !settled {
            let _ = self.send_on(&held, false).await;
        }
        for (route, url, mut sent) in watchers {
            if let Err(ClientRequestError::Failed { message, .. }) = sent.answer().await {
                let live = route.fail(handler_failed(&url, &message));
                self.remove(&route);
                if live {
                    self.state.leave(handler_failed(&url, &message));
                }
            }
        }
    }

    /// Asks `route`'s handler about `held`, and acts on its first answer.
    async fn ask(
        &self,
        route: &Arc<Route>,
        held: &mut Held,
        watchers: &mut Vec<(Arc<Route>, String, Sent<RouteHandled>)>,
    ) -> Routed {
        let (route_id, mut slot) = self.answers.open(
            self.state.closed.clone(),
            self.run.identity().owner().child_token(),
        );
        let hidden_secrets = held.navigation.then(|| self.state.own_secrets()).flatten();
        let request = held.view(self.run.secrets.mask().masks(), hidden_secrets.as_deref());
        let Ok(mut sent) = route
            .send_handle(route_id.clone(), self.sender.page_id(), request)
            .await
        else {
            // Its Connection ended: no handler answers it any more.
            self.remove(route);
            return Routed::Fallback(Overrides::default());
        };
        let mut stage = Stage::Unanswered;
        loop {
            tokio::select! {
                biased;
                Some((answer, reply)) = slot.next() => {
                    let (replied, routed) = self.act(held, &route_id, &mut stage, answer).await;
                    let _ = reply.send(replied);
                    if let Some(routed) = routed {
                        drop(slot);
                        watchers.push((Arc::clone(route), held.url().to_owned(), sent));
                        return routed;
                    }
                }
                ended = sent.answer() => {
                    drop(slot);
                    return self.ended(route, held, &stage, ended).await;
                }
            }
        }
    }

    /// Acts on `answer` to `held` at `stage`: the reply its call gets, and
    /// what the route did when the answer settles the request.
    async fn act(
        &self,
        held: &mut Held,
        route_id: &RouteId,
        stage: &mut Stage,
        answer: Answer,
    ) -> (Result<Reply, CallError>, Option<Routed>) {
        let id = held.paused.id().clone();
        if let Some(rejected) = self.reject_own_fetch_override(held, stage, &answer).await {
            return (Err(rejected), Some(Routed::Ended));
        }
        match (answer, &*stage) {
            (Answer::Fallback(overrides), Stage::Unanswered) => {
                (Ok(Reply::Answered), Some(Routed::Fallback(overrides)))
            }
            (Answer::Continue(overrides), Stage::Unanswered) => {
                held.apply(overrides);
                let _ = self.send_on(held, false).await;
                (Ok(Reply::Answered), Some(Routed::Ended))
            }
            (Answer::Fetch(overrides), Stage::Unanswered) => {
                self.act_fetch(held, stage, overrides).await
            }
            (Answer::Fulfill(fulfillment), _) => {
                if held.navigation {
                    self.drop_navigation_guard(&held.paused);
                    *lock(&self.document) = Arc::from(held.url());
                }
                self.arm_fulfilled_carried_redirect(held, stage, &fulfillment);
                self.note_routed_document_date(
                    held,
                    &fulfillment,
                    matches!(stage, Stage::Fetched { .. }),
                )
                .await;
                self.fulfill(&id, fulfillment).await;
                (Ok(Reply::Answered), Some(Routed::Ended))
            }
            (Answer::Abort(reason), _) => {
                if held.navigation {
                    self.drop_navigation_guard(&held.paused);
                    self.state.note_navigation_observation(
                        held.paused.network_id().map(NetworkId::as_str),
                        super::NavigationObservation::Live,
                    );
                }
                if let Stage::Fetched {
                    carried: Some(page),
                    ..
                } = &*stage
                {
                    page.navigation.release_hop();
                }
                self.fail(&id, reason).await;
                (Ok(Reply::Answered), Some(Routed::Ended))
            }
            // After `fetch`, sending on passes the response it got.
            (Answer::Continue(_) | Answer::Fallback(_), Stage::Fetched { taken, carried }) => {
                self.send_on_fetched(held, taken, carried.as_deref()).await;
                (Ok(Reply::Answered), Some(Routed::Ended))
            }
            (Answer::Fetch(_), Stage::Fetched { .. }) => (Err(already_handled(route_id)), None),
        }
    }

    async fn act_fetch(
        &self,
        held: &mut Held,
        stage: &mut Stage,
        overrides: Overrides,
    ) -> (Result<Reply, CallError>, Option<Routed>) {
        let id = held.paused.id().clone();
        if held.navigation {
            self.drop_navigation_guard(&held.paused);
        }
        held.apply(overrides);
        if self.state.closed.is_cancelled() {
            return (Err(gone(held.url())), Some(Routed::Ended));
        }
        if self.replays_url(held.url()) {
            return self.fetch_from_recording(held, stage).await;
        }
        let (response, responded) = oneshot::channel();
        let network_id = held.paused.network_id().cloned();
        lock(&self.responses).insert(
            id.clone(),
            Fetching {
                network_id,
                response,
            },
        );
        if self.state.closed.is_cancelled() {
            lock(&self.responses).remove(&id);
            return (Err(gone(held.url())), Some(Routed::Ended));
        }
        if let Err(refused) = self.send_on(held, true).await {
            lock(&self.responses).remove(&id);
            return (Err(refused), Some(Routed::Ended));
        }
        // Its response pauses, or its waiter goes with the request,
        // page close or the target; the Run's end stops the wait too.
        let paused = tokio::select! {
            biased;
            () = self.state.closed.cancelled() => None,
            () = self.run.identity().owner().cancelled() => None,
            paused = responded => paused.ok(),
        };
        lock(&self.responses).remove(&id);
        if let Some(paused) = paused {
            if !paused.responded() {
                // The browser aborted or failed the request before any
                // HTTP response arrived (e.g. page closed mid-fetch).
                self.continue_response(paused.id()).await;
                lock(&self.sent_at).remove(&id);
                if let Some(carried) = lock(&self.carried)
                    .remove(&id)
                    .and_then(|page| page.upgrade())
                {
                    carried.navigation.release_hop();
                }
                return (Err(gone(held.url())), Some(Routed::Ended));
            }
            let carried = lock(&self.carried)
                .remove(paused.id())
                .and_then(|page| page.upgrade());
            self.record_answered(&paused, held.navigation, carried.as_deref())
                .await;
            // The gate judges a main-frame document before the
            // route gets it.
            let status = paused.status();
            if held.navigation {
                self.proxy_answered(&paused, status).await;
            } else if let Some(carried_page) = carried.as_ref() {
                self.proxy_answered_carried(&paused, status, carried_page)
                    .await;
                if cdp_response::redirects(status) {
                    self.arm_carried_redirect(&paused, carried_page);
                }
            }
            // A document the gate judges is read whole, as the
            // gate reads it, and goes on as it came; one whose
            // gate reads no body is read as the route reads it.
            let judged = held.navigation
                && self
                    .driver
                    .value()
                    .gate()
                    .is_some_and(|gate| gate.reads_document_body())
                && !cdp_response::redirects(status);
            let read = if judged {
                Some(self.read_paused_body(paused.id()).await)
            } else {
                None
            };
            let judged_slice = read.as_ref().map(ReadBody::as_slice);
            if held.navigation
                && let DocumentJudgment::Refused(refused) = self
                    .refused_document(&paused, status, None, judged_slice)
                    .await
            {
                return (Err(refused), Some(Routed::Ended));
            }
            let (reply, taken) = self.fetched(&paused, read).await;
            *stage = Stage::Fetched { taken, carried };
            (reply, None)
        } else {
            lock(&self.sent_at).remove(&id);
            if let Some(carried) = lock(&self.carried)
                .remove(&id)
                .and_then(|page| page.upgrade())
            {
                carried.navigation.release_hop();
            }
            (Err(gone(held.url())), Some(Routed::Ended))
        }
    }

    /// Holds a route's overrides on a crawl request's own document fetch to a
    /// Hook's rules (ADR 0104, issue 777): fails the route with
    /// `page_value_invalid` and aborts the request when the route changes the
    /// method or body, sets `Cookie`, sets literal `Authorization`, or sets
    /// any forbidden header outside allowed Secret-placeholder `Authorization`.
    async fn reject_own_fetch_override(
        &self,
        held: &Held,
        stage: &Stage,
        answer: &Answer,
    ) -> Option<CallError> {
        if !held.own_fetch || !matches!(stage, Stage::Unanswered) {
            return None;
        }
        let overrides = match answer {
            Answer::Continue(overrides)
            | Answer::Fallback(overrides)
            | Answer::Fetch(overrides) => overrides,
            Answer::Fulfill(_) | Answer::Abort(_) => return None,
        };
        let error =
            validate_own_fetch_overrides(held.method(), held.body_base64().as_deref(), overrides)
                .err()?;
        self.state.leave(error.clone());
        record_outcome(self.run.identity(), error.code());
        self.fail(held.paused.id(), AbortReason::Failed).await;
        Some(error)
    }

    /// The response a `fetch` got, its body read under the Run's limits
    /// (ticket #644), and what was taken of it: a `Content-Length` past
    /// `network.max_body_size`, with no content coding, is refused before
    /// the body is read; any other body is read from the browser's stream,
    /// judged as it arrives and stopped at the first limit it passes, so
    /// neither the browser nor the engine holds more. `read` is the body
    /// when the navigation gate read it whole already.
    ///
    /// # Errors
    ///
    /// `response_limit_exceeded` naming the limit the body passed.
    async fn fetched(
        &self,
        paused: &PausedRequest,
        read: Option<ReadBody>,
    ) -> (Result<Reply, CallError>, Taken) {
        let headers = paused.response_headers();
        let limits = &self.response_limits;
        let url = paused.url();
        if let Err(refused) = paused_body::declared_within_limits(url, &headers, limits) {
            return (Err(refused), Taken::Nothing(None));
        }
        let declared = cdp_response::declared_length(&headers);
        let status = paused.status();
        let (body_base64, taken) = match read {
            Some(ReadBody::Whole(read)) => {
                let decoded = u64::try_from(read.len()).unwrap_or(u64::MAX);
                if let Err(exceeded) = limits.judge_decoded(url, decoded, declared) {
                    let error = exceeded.error();
                    return (
                        Err(error.clone()),
                        Taken::Nothing(Some(StagedBody::PastLimit(error))),
                    );
                }
                let staged = if cdp_response::short_of_declared(
                    Some(paused.method()),
                    status,
                    &headers,
                    read.len(),
                ) {
                    StagedBody::Cut(decoded)
                } else {
                    StagedBody::Whole(read.clone())
                };
                (BASE64.encode(&read), Taken::Nothing(Some(staged)))
            }
            Some(ReadBody::PastAMessage) => {
                let error = limits.past_the_size(url).error();
                return (
                    Err(error.clone()),
                    Taken::Nothing(Some(StagedBody::PastLimit(error))),
                );
            }
            Some(ReadBody::Missing) => (String::new(), Taken::Nothing(None)),
            None => {
                match paused_body::streamed(&self.cdp, paused.id(), url, declared, limits).await {
                    Ok(read) => {
                        let body = Bytes::from(read);
                        let body_base64 = BASE64.encode(&body);
                        // The body read is after its content coding, so the
                        // headers that describe the coded one go.
                        let taken = Taken::Body {
                            status,
                            headers: paused
                                .response_headers_without(&["content-encoding", "content-length"]),
                            body,
                            body_base64: body_base64.clone(),
                        };
                        (body_base64, taken)
                    }
                    Err(refused) => return (Err(refused), Taken::Refused),
                }
            }
        };
        let reply = Reply::Fetched(RouteFetched {
            status,
            status_text: paused.status_text().to_owned(),
            headers,
            body: body_base64,
        });
        (Ok(reply), taken)
    }

    /// Sends on the response paused for `held` after a route's `fetch` took
    /// `taken` of it: as it came, as the body read, or failed when a limit
    /// left only part of its body.
    async fn send_on_fetched(&self, held: &Held, taken: &Taken, carried: Option<&PageState>) {
        let id = held.paused.id();
        match taken {
            Taken::Nothing(staged) => {
                if let Some(staged) = staged
                    && let Some(network_id) = held.paused.network_id()
                    && self.sender.is_pages()
                    && self.state.bodies.is_attached()
                    && (!matches!(staged, StagedBody::Whole(_))
                        || self.should_stage_whole(held.navigation, held.url()))
                {
                    self.state
                        .bodies
                        .stage(network_id.as_str().to_owned(), staged.clone());
                }
                self.continue_response(id).await;
            }
            Taken::Body {
                status,
                headers,
                body,
                body_base64,
            } => {
                self.stage_fulfilled(
                    held.paused.network_id(),
                    held.navigation,
                    held.method(),
                    held.url(),
                    *status,
                    body,
                );
                self.fulfill_encoded(id, *status, headers.clone(), body_base64.clone())
                    .await;
            }
            Taken::Refused => {
                if held.navigation {
                    self.state.note_navigation_observation(
                        held.paused.network_id().map(NetworkId::as_str),
                        super::NavigationObservation::Live,
                    );
                }
                if let Some(page) = carried {
                    page.navigation.release_hop();
                }
                self.fail(id, AbortReason::Failed).await;
            }
        }
    }

    /// The handler of `route` replied `ended` before it answered `held`.
    async fn ended(
        &self,
        route: &Arc<Route>,
        held: &Held,
        stage: &Stage,
        ended: Result<RouteHandled, ClientRequestError>,
    ) -> Routed {
        let id = held.paused.id();
        match (ended, stage) {
            (Err(ClientRequestError::Failed { message, .. }), _) => {
                if held.navigation {
                    self.state.note_navigation_observation(
                        held.paused.network_id().map(NetworkId::as_str),
                        super::NavigationObservation::Live,
                    );
                }
                if let Stage::Fetched {
                    carried: Some(page),
                    ..
                } = stage
                {
                    page.navigation.release_hop();
                }
                // Its failure waits before the request fails, so the call
                // waiting on it raises it; never sent half-changed.
                self.handler_failed(route, held, &message);
                self.fail(id, AbortReason::Failed).await;
                Routed::Ended
            }
            (Err(ClientRequestError::Gone), Stage::Unanswered) => {
                self.remove(route);
                Routed::Fallback(Overrides::default())
            }
            // Ended without an answer: it falls back.
            (_, Stage::Unanswered) => Routed::Fallback(Overrides::default()),
            // Ended after `fetch`: the page gets the response it got.
            (_, Stage::Fetched { taken, carried }) => {
                self.send_on_fetched(held, taken, carried.as_deref()).await;
                Routed::Ended
            }
        }
    }

    /// `route`'s handler failed on `held`: its route goes, its subscription
    /// ends, and its failure waits for the page's next call, unless the
    /// route was no longer live, as one its page's earlier request armed.
    fn handler_failed(&self, route: &Arc<Route>, held: &Held, message: &str) {
        let url = held.url().to_owned();
        let live = route.fail(handler_failed(&url, message));
        self.remove(route);
        if live {
            self.state.leave(handler_failed(&url, message));
        }
    }

    /// Takes `route` out of the page's and its Session's tables.
    fn remove(&self, route: &Arc<Route>) {
        self.state.routes.remove(route);
        self.state.session.remove(route);
    }

    /// Steps 3 to 8 for what the last route sends on; `fetch` pauses its
    /// response.
    ///
    /// # Errors
    ///
    /// `egress_refused` when the domain policy refuses it: the request is
    /// failed carrying the refusal, and the navigation waiting on it raises
    /// it, or else the Run trace records it; for a `fetch`, `closed` when
    /// the request went before it was sent on.
    fn source_url<'a>(&self, held: &'a Held, document: &'a mut Option<Arc<str>>) -> &'a str {
        if held.navigation {
            held.url()
        } else if let Some(referer) = held.paused.headers().get("referer") {
            referer
        } else {
            document.insert(Arc::clone(&*lock(&self.document)))
        }
    }

    /// Suppresses Chromium's implicit same-origin main-frame `GET /favicon.ico`
    /// probe on headless non-stealth pool pages after running Step 3 egress
    /// checks, returning `Some(...)` when the request was handled (#2100).
    async fn suppress_default_favicon(
        &self,
        held: &Held,
        fetch: bool,
    ) -> Option<Result<(), CallError>> {
        if held.navigation
            || fetch
            || !self.state.suppress_favicon
            || !self.sender.is_pages()
            || held.paused.frame() != self.driver.main_frame().as_str()
            || !held.method().eq_ignore_ascii_case("GET")
            || held.paused.redirected()
            || !is_default_favicon(
                held.url(),
                held.paused.kind(false),
                &Arc::clone(&*lock(&self.document)),
            )
        {
            return None;
        }
        // Step 3 (egress + domain policy + literal private-IP check) still
        // runs before suppressing Chromium's implicit `/favicon.ico` probe,
        // so disallowed or private-address probes still record
        // `egress_refused` while allowed probes skip Step 4 filter lists
        // and leave no refusal or Run trace entry (#2100).
        if !self.replays_url(held.url()) {
            let refusal = match (Gate::Session {
                policy: &self.policy,
                kind: self.egress_kind(held),
            })
            .judge(held.url())
            {
                Err(refused) => Some(refused),
                Ok(judged) => {
                    let literal = match judged.url().and_then(url::Url::host) {
                        Some(url::Host::Ipv4(ip)) => Some(std::net::IpAddr::V4(ip)),
                        Some(url::Host::Ipv6(ip)) => Some(std::net::IpAddr::V6(ip)),
                        _ => None,
                    };
                    literal.and_then(|ip| {
                        let port = judged.port().unwrap_or(80);
                        judged
                            .addresses(&[std::net::SocketAddr::new(ip, port)])
                            .err()
                    })
                }
            };
            if let Some(refused) = refusal {
                self.leave_refusal(held, refused.failure());
                self.fail(held.paused.id(), AbortReason::BlockedByClient)
                    .await;
                return Some(Err(refused.error()));
            }
        }
        self.fail(held.paused.id(), AbortReason::BlockedByClient)
            .await;
        Some(Ok(()))
    }

    async fn send_on(&self, held: &Held, fetch: bool) -> Result<(), CallError> {
        // Clear any observation left by a prior cached/recorded 3xx redirect
        // hop on this same `network_id` before any early refusal, block, or
        // stand-in can return (ADR 0123).
        if held.navigation {
            self.state.note_navigation_observation(
                held.paused.network_id().map(NetworkId::as_str),
                super::NavigationObservation::Live,
            );
        }
        let outcome = self.send_on_inner(held, fetch).await;
        if outcome.is_err() && held.navigation {
            self.drop_navigation_guard(&held.paused);
        }
        outcome
    }

    async fn send_on_inner(&self, held: &Held, fetch: bool) -> Result<(), CallError> {
        if !held.navigation && self.state.blocked_by_hook(held.url()) {
            return Err(self.blocked(held).await);
        }
        if let Some(handled) = self.suppress_default_favicon(held, fetch).await {
            return handled;
        }
        let id = held.paused.id();
        let mut document = None;
        let source = self.source_url(held, &mut document);
        let paused = steps::Paused {
            id,
            url: held.url(),
            method: held.method(),
            overrides: &held.overrides,
            headers: held.paused.headers(),
            kind: held.paused.kind(held.navigation),
            source_url: source,
            egress: self.egress_kind(held),
        };
        // Step 4 without the Filter lists while the page loads once more
        // with blocking off, or for a document on a domain its Run learned
        // blocking off for (ADR 0047).
        let without_lists;
        let blocking = if self.state.lists_off(source) {
            without_lists = self.blocking.without_lists();
            &without_lists
        } else {
            &self.blocking
        };
        let own_secrets = self.admit_own_secrets(held).await?;
        let replaying = self.replays_url(held.url());
        let stepped = self
            .step_request(held, &paused, blocking, fetch, replaying)
            .await;
        if matches!(stepped, Ok(steps::Sent::Continue(_))) {
            self.guard_continue(held, replaying).await?;
        }
        let (mut command, gated) = match stepped {
            Ok(steps::Sent::Continue(mut command)) => {
                // Step 5: the Response cache and a replaying Run's Response
                // recording, before the gate and the proxy, since a response
                // served here sends no request. Secret-bearing requests bypass
                // the Response cache.
                if !fetch
                    && own_secrets.is_none()
                    && self.served_from_cache(held, &mut command).await?
                {
                    if held.navigation {
                        self.drop_navigation_guard(&held.paused);
                    }
                    return Ok(());
                }
                // Step 6: the page's navigation gate; its lease check is
                // asked before the command that sends the request on.
                let gated = self.admit_gate(held, &mut command).await?;
                // Step 7: Secret placeholder headers from before-request Hooks
                // or the crawl request, added after routes and navigation gate
                // on every admitted hop (ADRs 0092 and 0104).
                if let Some((secrets, drop_authorization)) = &own_secrets
                    && let Err(error) = self
                        .fill_own_secrets(held, secrets, *drop_authorization, &mut command)
                        .await
                {
                    self.release_hop_permits(held, &gated);
                    return Err(error);
                }
                self.trace_service_worker(held, None);
                (command, gated)
            }
            Ok(steps::Sent::StandIn(stand_in)) => {
                self.fulfill_stand_in(held, stand_in).await;
                return Ok(());
            }
            Err(Stopped::Blocked { by_list }) => {
                if by_list {
                    self.state.blocked_by_lists();
                    if goodfetch_clean_up_rules::matching::is_wall_script(held.url(), paused.kind) {
                        self.state.blocked_wall_script();
                    }
                }
                return Err(self.blocked(held).await);
            }
            Err(Stopped::Refused(refused)) => {
                // The refusal waits before the request fails, so its
                // failure carries it, and the navigation waiting on it
                // raises it; no call waits on any other request, which the
                // Run trace then records.
                self.leave_refusal(held, refused.failure());
                if held.navigation {
                    self.state.leave(refused.error());
                }
                self.fail(id, AbortReason::BlockedByClient).await;
                return Err(refused.error());
            }
        };
        // Step 7: route-override Secret placeholders and cross-domain
        // redirect stripping (ADR 0092, ticket #733).
        if let Err(error) = self.step_seven_secrets(held, &mut command).await {
            self.release_hop_permits(held, &gated);
            return Err(error);
        }
        if self.sender.is_pages()
            && !held.paused.loads_document()
            && self.state.bodies.wants_response_body(held.url())
        {
            command.intercept_response = true;
        }
        self.sent_on(held, command, fetch, &gated).await
    }

    async fn fulfill_stand_in(&self, held: &Held, stand_in: Fulfill) {
        if held.navigation {
            self.drop_navigation_guard(&held.paused);
        }
        self.state.blocked_by_lists();
        self.trace_service_worker(held, None);
        if let Err(failure) = self.cdp.fulfill(stand_in).await {
            tracing::debug!(
                ?failure,
                "a paused request went before its stand-in answered it"
            );
        }
    }

    /// Runs post-egress guards on a request cleared to continue: step 3's
    /// source-domain bounds on top-level navigations (ADR 0056; ticket #745)
    /// and, unless the request is answered from a Response recording, step
    /// 7's cookie guard for certificate-exception hosts (ADR 0042).
    async fn guard_continue(&self, held: &Held, replaying: bool) -> Result<(), CallError> {
        if held.navigation {
            self.step_three_source_domains(held).await?;
        }
        // Step 7's guard of the Session's cookies: none goes to a host the
        // egress relay terminates for a certificate exception (ADR 0042).
        // The browser adds them itself as the request leaves, so a request
        // that would carry one is failed instead.
        if !replaying && let Some(withheld) = self.withhold_cookies(held).await {
            return Err(withheld);
        }
        Ok(())
    }

    /// Runs [`Self::check_source_domains`] and fails `held` if it refuses.
    async fn step_three_source_domains(&self, held: &Held) -> Result<(), CallError> {
        let Err(refused) = self.check_source_domains(held).await else {
            return Ok(());
        };
        self.state.leave(refused.clone());
        record_outcome(self.run.identity(), refused.code());
        self.fail(held.paused.id(), AbortReason::BlockedByClient)
            .await;
        Err(refused)
    }

    /// Checks top-level navigation `held` against the Session source's bound
    /// registrable domains (ADR 0056; ticket #745): fails immediately with
    /// `domain_not_allowed` for the person's own code, or waits in a Human
    /// pause for a Client acting for a model or a Recipe run.
    async fn check_source_domains(&self, held: &Held) -> Result<(), CallError> {
        let Some((session_id, bounds)) = &self.source_domains else {
            return Ok(());
        };
        let Err(unlisted_domain) = bounds.check_url(held.url()) else {
            return Ok(());
        };
        if !bounds.requires_human_approval() {
            return Err(bounds.refused_error(&unlisted_domain, Some(held.url())));
        }
        let Some((approvals, browser_run, actor)) = &self.approvals else {
            return Err(bounds.refused_error(&unlisted_domain, Some(held.url())));
        };
        let page_id = match &self.sender {
            Sender::Page(id) | Sender::Frame(id) => id.borrow().clone(),
            Sender::ServiceWorker { .. } | Sender::SharedWorker => PageId(String::new()),
        };
        let before = bounds.allowed_list();
        let person = approvals
            .wait_for_approval(ApprovalWait {
                action: ApprovalAction::NavigateUnlistedDomain {
                    session_id: session_id.clone(),
                    page_id,
                    source_kind: bounds.source_kind(),
                    domain: unlisted_domain.clone(),
                    url: held.url().to_owned(),
                    allowed: before.clone(),
                },
                actor: actor.clone(),
                run: Some(browser_run),
                engine: &browser_run.engine,
                cancellation: self.run.identity().owner().child_token(),
            })
            .await?;
        bounds.allow_domain(&unlisted_domain);
        if let Some(on_source_changed) = &self.on_source_changed {
            on_source_changed().await;
        }
        let after = bounds.allowed_list();
        crate::approvals::record_source_domains_widened(
            &browser_run.engine,
            crate::approvals::SourceDomainsWidenedAudit {
                run_id: Some(browser_run.identity.id().clone()),
                person: &person,
                session_id,
                source_kind: bounds.source_kind(),
                before: &before,
                after: &after,
                added: &[unlisted_domain],
            },
        )
        .await;
        Ok(())
    }

    /// Runs [`Self::apply_secret_headers`] and fails `held` if it refuses.
    async fn step_seven_secrets(
        &self,
        held: &Held,
        command: &mut ContinueRequest,
    ) -> Result<(), CallError> {
        let Err(refused) = self.apply_secret_headers(held, command).await else {
            return Ok(());
        };
        if held.navigation {
            self.state.leave(refused.clone());
        }
        record_outcome(self.run.identity(), refused.code());
        self.fail(held.paused.id(), AbortReason::BlockedByClient)
            .await;
        Err(refused)
    }

    /// Step 7 for route-override `secret_headers` (ADR 0092, ticket #733):
    /// resolves placeholders onto `command` only when the browser is trusted
    /// and the hop's host is on the placeholder's bound domains, and strips
    /// any previously added secret header on a redirect hop to another domain.
    async fn apply_secret_headers(
        &self,
        held: &Held,
        command: &mut ContinueRequest,
    ) -> Result<(), CallError> {
        // First, if an earlier hop of this network request received secret
        // headers, drop any whose bound domains do not include this hop's host.
        if let Some(net_id) = held.paused.network_id() {
            let carried = lock(&self.secret_headers).get(net_id).cloned();
            if let Some(carried) = carried {
                let host = crate::placeholders::host_of(held.url());
                let drop_names: Vec<&str> = carried
                    .iter()
                    .filter(|(_, domains)| !goodfetch_engine::secrets::allowed(&host, domains))
                    .map(|(name, _)| name.as_str())
                    .collect();
                if !drop_names.is_empty() {
                    let mut entries = command.headers.take().unwrap_or_else(|| {
                        held.paused
                            .headers()
                            .iter()
                            .map(|(name, value)| Header {
                                name: name.to_owned(),
                                value: value.to_owned(),
                            })
                            .collect()
                    });
                    entries.retain(|entry| {
                        !drop_names
                            .iter()
                            .any(|name| name.eq_ignore_ascii_case(&entry.name))
                    });
                    command.headers = Some(entries);
                }
            }
        }
        let Some(secret_headers) = held
            .overrides
            .secret_headers
            .as_ref()
            .filter(|map| !map.is_empty())
        else {
            return Ok(());
        };
        let settings = self.run.identity().settings().map(|settings| {
            settings
                .resolved()
                .beneath(&self.state.own_settings)
                .expect("invariant: the Session's own settings opened beneath its Run's")
        });
        let Some(placeholders) = crate::placeholders::Placeholders::bind_headers(
            (self.run.identity(), &self.run.secrets),
            settings.as_ref(),
            held.overrides.headers.as_deref(),
            secret_headers,
        )?
        else {
            return Ok(());
        };
        placeholders.admit_driver(&self.driver, held.url(), false)?;
        placeholders
            .fill(held.url(), false, held.paused.headers(), command)
            .await?;
        if let Some(net_id) = held.paused.network_id() {
            let mut map = lock(&self.secret_headers);
            if map.len() >= 64 {
                map.pop_first();
            }
            map.insert(net_id.clone(), placeholders.header_domains());
        }
        Ok(())
    }

    /// Checks a main-frame navigation's Secret placeholder headers against
    /// `held`'s URL before any hop is sent, dropping `Authorization` across
    /// origins (ADR 0118) and failing with `BlockedByClient` if any remaining
    /// placeholder leaves its bound domains.
    async fn admit_own_secrets(
        &self,
        held: &Held,
    ) -> Result<Option<(Arc<crate::placeholders::HeaderPlaceholders>, bool)>, CallError> {
        let Some((secrets, drop_authorization)) = held
            .navigation
            .then(|| self.state.own_secrets_for_hop(held.url()))
            .flatten()
        else {
            return Ok(None);
        };
        if let Err(error) = secrets.admit_for_hop(held.url(), drop_authorization) {
            return Err(self.fail_own_secrets(held, error).await);
        }
        Ok(Some((secrets, drop_authorization)))
    }

    /// Resolves and injects `secrets` into `command` for an admitted hop,
    /// failing the navigation with `BlockedByClient` on resolution or header
    /// refusal.
    async fn fill_own_secrets(
        &self,
        held: &Held,
        secrets: &crate::placeholders::HeaderPlaceholders,
        drop_authorization: bool,
        command: &mut ContinueRequest,
    ) -> Result<(), CallError> {
        if let Err(error) = secrets
            .fill_command_for_hop(
                held.url(),
                drop_authorization,
                held.paused.headers(),
                command,
            )
            .await
        {
            return Err(self.fail_own_secrets(held, error).await);
        }
        Ok(())
    }

    /// Records `error` on the navigation state and fails `held` in CDP so the
    /// request never leaves the browser.
    async fn fail_own_secrets(&self, held: &Held, error: CallError) -> CallError {
        self.state.leave(error.clone());
        record_outcome(self.run.identity(), error.code());
        self.fail(held.paused.id(), AbortReason::BlockedByClient)
            .await;
        error
    }

    /// Runs Step 6 (the page's or carried service worker's navigation gate)
    /// for `held`, returning whether `OwnDocument` already settled the send
    /// or a carried service worker page's response must also be intercepted.
    async fn admit_gate(
        &self,
        held: &Held,
        command: &mut ContinueRequest,
    ) -> Result<GateAdmitted, CallError> {
        enum AdmitError {
            Gate(Refusal, Option<Arc<PageState>>),
            Proxy(CallError, Option<Arc<PageState>>),
        }

        let admitted = if held.navigation {
            match self.admit_by_gate(held).await {
                Ok(own_document) => match self.admit_through_proxy(held).await {
                    Ok(()) => Ok(if own_document {
                        GateAdmitted::OwnDocument
                    } else {
                        GateAdmitted::None
                    }),
                    Err(error) => {
                        // Release any site gate Permit just acquired: this hop is withheld unsent.
                        drop(lock(&self.permit).take());
                        Err(AdmitError::Proxy(error, None))
                    }
                },
                Err(refusal) => Err(AdmitError::Gate(refusal, None)),
            }
        } else {
            match self.admit_for_worker(held).await {
                Ok(carried) => Ok(carried.map_or(GateAdmitted::None, GateAdmitted::Carried)),
                Err(WorkerAdmitError::Gate(refusal, carried)) => {
                    Err(AdmitError::Gate(refusal, carried))
                }
                Err(WorkerAdmitError::Proxy(error, carried)) => {
                    Err(AdmitError::Proxy(error, Some(carried)))
                }
            }
        };
        match admitted {
            Err(AdmitError::Gate(refusal, carried)) => {
                Err(self.gate_refused(held, &refusal, carried.as_deref()).await)
            }
            Err(AdmitError::Proxy(error, carried)) => {
                Err(self.proxy_refused(held, error, carried.as_deref()).await)
            }
            // The document it brings back is judged when it arrives.
            Ok(GateAdmitted::Carried(carried)) => {
                lock(&self.carried).insert(held.paused.id().clone(), Arc::downgrade(&carried));
                command.intercept_response = true;
                Ok(GateAdmitted::Carried(carried))
            }
            Ok(other) => Ok(other),
        }
    }

    /// Aborts `held`, whose mandatory proxy Permit could not be obtained, and
    /// records the refusal without double-counting Run outcomes.
    async fn proxy_refused(
        &self,
        held: &Held,
        error: CallError,
        carried: Option<&PageState>,
    ) -> CallError {
        let page = carried.and_then(|state| state.navigating.as_ref().map(|page| (state, page)));
        let waiting = match page {
            Some((_, page)) => page.driver.navigation_waits(),
            None => self.driver.navigation_waits(),
        };
        let refusal_data = ErrorData {
            code: error.code().to_owned(),
            retryable: error.retryable(),
            details: error.details().cloned().unwrap_or_default(),
        };
        if !matches!(self.sender, Sender::Page(_)) {
            self.leave_refusal(held, refusal_data);
        } else if let Some(network_id) = held.paused.network_id() {
            self.refusals
                .leave(network_id.as_str(), refusal_data, !waiting);
        } else if !waiting {
            self.record_refusal(held.url(), held.method(), refusal_data);
        }
        match page {
            Some((state, _)) if waiting => state.leave(error.clone()),
            Some((_, page)) => page.refusals.refuse_navigation(held.url(), error.clone()),
            None if waiting => self.state.leave(error.clone()),
            None if held.navigation => self.refusals.refuse_navigation(held.url(), error.clone()),
            None => {}
        }
        self.fail(held.paused.id(), AbortReason::Failed).await;
        error
    }

    /// Releases any site gate and mandatory proxy Permits acquired for `held`
    /// when sending the hop is aborted before CDP accepts `Fetch.continueRequest`.
    fn release_hop_permits(&self, held: &Held, gated: &GateAdmitted) {
        if held.navigation {
            let network_id = held.paused.network_id();
            let mut permit = lock(&self.permit);
            if permit
                .as_ref()
                .is_some_and(|(id, _)| network_id.is_none_or(|net| id.as_ref() == Some(net)))
            {
                drop(permit.take());
            }
            drop(permit);
            drop(self.proxy_hop(network_id.map(NetworkId::as_str)));
        } else if let GateAdmitted::Carried(carried) = gated {
            lock(&self.carried).remove(held.paused.id());
            carried.navigation.ended();
        }
    }

    /// Runs steps 3 and 4 (and address lookup when not replaying) for `paused`.
    async fn step_request(
        &self,
        held: &Held,
        paused: &steps::Paused<'_>,
        blocking: &steps::Blocking,
        fetch: bool,
        replaying: bool,
    ) -> Result<steps::Sent, Stopped> {
        let additions = self.state.engine_requests.additions();
        if replaying {
            return steps::send_on_replaying(paused, &self.policy, blocking, additions, fetch);
        }
        match steps::send_on_judged(paused, &self.policy, blocking, additions, fetch) {
            Ok((steps::Sent::Continue(command), judged)) => {
                match self
                    .judged_addresses(held.url(), paused.egress, judged)
                    .await
                {
                    Ok(()) => Ok(steps::Sent::Continue(command)),
                    Err(refused) => Err(Stopped::Refused(refused)),
                }
            }
            Ok((other, _)) => Ok(other),
            Err(stopped) => Err(stopped),
        }
    }

    /// Records the monotonic send instant of a gated navigation request,
    /// bounded to 64 in-flight entries (STYLE.md: every buffer is bounded).
    fn record_sent_at(&self, id: &PausedId, network_id: Option<NetworkId>) {
        let mut sent = lock(&self.sent_at);
        let existing_net = sent.get(id).and_then(|(net, _)| net.clone());
        if !sent.contains_key(id)
            && sent.len() >= 64
            && let Some(oldest) = sent
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(key, _)| key.clone())
        {
            sent.remove(&oldest);
        }
        sent.insert(
            id.clone(),
            (
                network_id.or(existing_net),
                self.run.identity().clock().now(),
            ),
        );
    }

    /// Removes `paused`'s send instant and, when the site answered, reports
    /// send-to-response latency through the navigation gate (#1621).
    async fn record_answered(
        &self,
        paused: &PausedRequest,
        document: bool,
        carried: Option<&PageState>,
    ) {
        let sent_at = lock(&self.sent_at).remove(paused.id()).map(|(_, at)| at);
        if paused.responded()
            && let Some(sent) = sent_at
        {
            let latency = self.run.identity().clock().now().duration_since(sent);
            if document {
                self.driver.answered(paused.url(), latency).await;
            } else if let Some(carried) = carried {
                carried
                    .navigating
                    .as_ref()
                    .map_or(&self.driver, |navigating| &navigating.driver)
                    .answered(paused.url(), latency)
                    .await;
            }
        }
    }

    /// Sends `held` on with `command`, a main-frame navigation's URL
    /// becoming the page's document, then tells the gate that admitted it
    /// that the browser took the command, so a delay counts from its send
    /// (ADR 0086): the page's own for a hop of its main frame's
    /// navigation (unless `OwnDocument` admission already settled the lead
    /// send), or the page's whose navigation it carries for a service
    /// worker's.
    ///
    /// # Errors
    ///
    /// For a `fetch`, `closed` when the request went before it was sent on.
    async fn sent_on(
        &self,
        held: &Held,
        command: ContinueRequest,
        fetch: bool,
        gated: &GateAdmitted,
    ) -> Result<(), CallError> {
        if held.navigation {
            *lock(&self.document) = Arc::from(held.url());
            self.state
                .prepare_page_scriptlets(&self.cdp, held.url())
                .await;
        }
        let carried = match gated {
            GateAdmitted::Carried(page) => Some(page.as_ref()),
            GateAdmitted::None | GateAdmitted::OwnDocument => None,
        };
        let track_latency = if held.navigation {
            self.driver.value().gate().is_some()
        } else {
            carried.is_some_and(|page| {
                page.navigating
                    .as_ref()
                    .map_or(&self.driver, |navigating| &navigating.driver)
                    .value()
                    .gate()
                    .is_some()
            })
        };
        if track_latency {
            self.record_sent_at(held.paused.id(), held.paused.network_id().cloned());
        }
        if let Err(failure) = self.cdp.continue_request(command).await {
            if held.navigation {
                self.drop_navigation_guard(&held.paused);
            }
            if track_latency {
                lock(&self.sent_at).remove(held.paused.id());
            }
            self.release_hop_permits(held, gated);
            tracing::debug!(?failure, "a paused request went before it was sent on");
            // A `fetch` whose request was never sent on gets no response.
            if fetch {
                return Err(gone(held.url()));
            }
            return Ok(());
        }
        if held.navigation {
            if !matches!(gated, GateAdmitted::OwnDocument) {
                self.driver.sent(held.url()).await;
            }
        } else if let Some(carried) = carried {
            carried
                .navigating
                .as_ref()
                .map_or(&self.driver, |navigating| &navigating.driver)
                .sent(held.url())
                .await;
        }
        Ok(())
    }

    /// Fails `held` with [`Self::cookies_withheld`]'s refusal, which the
    /// navigation waiting on it raises.
    async fn withhold_cookies(&self, held: &Held) -> Option<CallError> {
        let withheld = self.cookies_withheld(held.url()).await?;
        if held.navigation {
            self.state.leave(withheld.clone());
        }
        record_outcome(self.run.identity(), withheld.code());
        self.fail(held.paused.id(), AbortReason::BlockedByClient)
            .await;
        Some(withheld)
    }

    /// `secret_input_refused` when the browser would send `url`'s request,
    /// over TLS, any cookie of the Session's to a host its egress relay
    /// terminates for an invalid-certificate exception, the host's own
    /// host-only cookies included: the engine cannot tell one the host set
    /// through the exception from one the Session already held, so none
    /// goes, as the engine's own client sends none (ADR 0042). `closed`
    /// when the browser does not say which cookies it would send, so no
    /// request leaves unchecked.
    async fn cookies_withheld(&self, url: &str) -> Option<CallError> {
        let relay = self.driver.relay()?;
        if !relay.has_exceptions() {
            return None;
        }
        let parsed = url::Url::parse(url).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        if !matches!(parsed.scheme(), "https" | "wss") || !relay.excepts(&host) {
            return None;
        }
        // A shared or service worker's target answers no
        // `Network.getCookies`: its browser context's cookies are matched.
        let answered = if self.sender.is_pages() {
            self.cdp.cookie_names(url).await
        } else {
            self.cdp.context_cookie_names(&parsed).await
        };
        let cookies = match answered {
            Ok(names) => names,
            Err(failure) => {
                tracing::debug!(
                    ?failure,
                    "the browser named no cookies, so the request to an exception host is failed"
                );
                return Some(gone(url));
            }
        };
        let session = cookies.into_iter().next()?;
        Some(CallError::new(
            &SECRET_INPUT_REFUSED,
            format!(
                "The Session's cookie `{session}` was not sent to {host}: the host is reached through an invalid-certificate exception, so whoever holds its key may not be the site (ADR 0042).",
            ),
            &SecretInputRefusedDetails {
                placeholder: session,
                reference: SESSION_COOKIES.to_owned(),
                domain: host,
                reason: SecretInputRefusedReason::InvalidCertificateException,
            },
        ))
    }

    /// On a browser no relay is under, Borrowed or launched with none,
    /// judges the addresses the engine resolves the host of `url` to, as
    /// the browser would connect to them (ADR 0056; #2435): the browser
    /// resolves names itself, so an answer that changes after this lookup
    /// reaches it, the rebinding gap Provenance records. A name the engine
    /// cannot resolve is left to a browser on the engine's machine, which
    /// resolves it as the engine would, and refused on one elsewhere, or
    /// behind a proxy, whose network may resolve it to an intranet host or
    /// a cloud's metadata service (O9 of the deep review).
    ///
    /// # Errors
    ///
    /// [`Refused`] naming the first address a page may not reach, or
    /// `network.resolve` for a name the engine cannot resolve.
    async fn judged_addresses(
        &self,
        url: &str,
        kind: RequestKind,
        judged: Option<goodfetch_engine::egress::Judged<'_, '_>>,
    ) -> Result<(), Refused> {
        let Some(lookups) = &self.lookups else {
            return Ok(());
        };
        let judged = match judged {
            Some(judged) => judged,
            None => Gate::Session {
                policy: &self.policy,
                kind,
            }
            .judge(url)?,
        };
        let Some(port) = judged.port().filter(|_| !judged.host().is_empty()) else {
            return Ok(());
        };
        match lookups.lookup(judged.lookup_name(), port).await {
            Ok(addresses) => judged.addresses(&addresses),
            Err(failure) => {
                let location = lookups.location().await;
                tracing::debug!(
                    ?failure,
                    ?location,
                    "the engine resolved no address for a request no relay is under"
                );
                egress::judge_unresolved(url, &self.policy, location)
            }
        }
    }

    /// Takes a mandatory Permit of the Session's proxy's limits for `held`, a
    /// hop of the main frame's navigation, a program's own included, keeping it
    /// until the hop ends, once the limits admit it (ADRs 0053 and 0088):
    /// the hop before gives its Permit back first. The wait counts against
    /// no deadline of the page. A page without a proxy, and a hop
    /// `proxy.bypass` sends around it, go at once; a proxied hop whose Permit
    /// cannot be obtained fails closed unsent instead of going unlimited.
    async fn admit_through_proxy(&self, held: &Held) -> Result<(), CallError> {
        if self.driver.proxy().is_none() {
            return Ok(());
        }
        let network_id = held.paused.network_id().cloned();
        drop(lock(&self.proxy_permit).take());
        if let Some(permit) = self.driver.proxy_permit(held.url()).await? {
            *lock(&self.proxy_permit) = Some((network_id, permit));
        }
        Ok(())
    }

    /// The Permit of the Session's proxy's limits the main frame's
    /// navigation holds for the hop the network ID `network_id` names, or
    /// for its latest hop when `network_id` is `None`, taken off the page.
    fn proxy_hop(&self, network_id: Option<&str>) -> Option<ProxyPermit> {
        let mut held = lock(&self.proxy_permit);
        let matches = held.as_ref().is_some_and(|(id, _)| {
            network_id
                .is_none_or(|network_id| id.as_ref().map(NetworkId::as_str) == Some(network_id))
        });
        if matches {
            held.take().map(|(_, permit)| permit)
        } else {
            None
        }
    }

    /// Ends the current navigation hop on the page's `load` event: releases
    /// navigation permits and clears per-load tracking.
    fn on_loaded(&self) {
        if matches!(self.sender, Sender::Page(_)) {
            // The navigation's last hop ends with the page's `load`.
            drop(lock(&self.permit).take());
            drop(lock(&self.proxy_permit).take());
            self.clear_recorded_responses();
            lock(&self.in_flight_requests).clear();
            self.state.navigation.ended();
        }
    }

    /// Clears pending response, timing, permit, and in-flight tracking once
    /// the target has closed and no more interception events will arrive.
    pub(super) fn clear_on_close(&self) {
        self.state.closed.cancel();
        drop(lock(&self.permit).take());
        drop(lock(&self.proxy_permit).take());
        let carried: Vec<_> = std::mem::take(&mut *lock(&self.carried))
            .into_values()
            .filter_map(|page| page.upgrade())
            .collect();
        for page in carried {
            page.navigation.release_hop();
        }
        lock(&self.carried_redirects).clear();
        lock(&self.responses).clear();
        lock(&self.storing).clear();
        lock(&self.sent_at).clear();
        lock(&self.navigation_guards).clear();
        lock(&self.in_flight_requests).clear();
        self.clear_recorded_responses();
    }

    /// Ends what waited on the request that `failed` failed: a `fetch` that
    /// sent it on gets no response, and the hop of the main frame's
    /// navigation gives its Permits back.
    fn loading_failed(&self, failed: &LoadingFailed) {
        let network_id = Some(failed.network_id());
        lock(&self.responses).retain(|_, fetching| {
            fetching.network_id.as_ref().map(NetworkId::as_str) != network_id
        });
        lock(&self.storing).retain(|_, storing| !storing.sent_as(failed.network_id()));
        lock(&self.sent_at).retain(|_, (id, _)| id.as_ref().map(NetworkId::as_str) != network_id);
        lock(&self.navigation_guards).remove_network(failed.network_id());
        if let Some(sequence) = lock(&self.recorded_responses).remove(failed.network_id())
            && crate::cdp::driver::cdp_response::cut_after_sent_on(&failed.error())
            && let Some(caching) = self.state.caching.as_ref()
        {
            caching.mark_recorded_truncated(sequence);
        }
        let mut permit = lock(&self.permit);
        if permit
            .as_ref()
            .is_some_and(|(id, _)| id.as_ref().map(NetworkId::as_str) == network_id)
        {
            drop(permit.take());
        }
        drop(permit);
        self.proxy_hop_failed(failed);
        self.refused_by_relay(failed);
        lock(&self.carried_redirects).remove(failed.network_id());
        lock(&self.in_flight_requests).remove(failed.network_id());
        self.state.note_navigation_observation(
            Some(failed.network_id()),
            super::NavigationObservation::Live,
        );
    }

    /// Leaves for the waiting navigation, or the page's next call, the
    /// egress relay's refusal of the document load that `failed` failed: a
    /// hop the relay refused at the address it connects to, which the
    /// browser reports only as a network error.
    fn refused_by_relay(&self, failed: &LoadingFailed) {
        let (Some(relay), true) = (self.driver.relay(), self.sender.is_pages()) else {
            return;
        };
        if !failed.loads_document() {
            return;
        }
        let document = Arc::clone(&*lock(&self.document));
        if let Some(refused) = relay.take_refusal(&document, None) {
            self.state.leave(refused.error());
        }
    }

    /// Ends the hop of the main frame's navigation that `failed` failed:
    /// its proxy's Permit goes back as the proxy's refusal when the proxy
    /// refused the tunnel, lowering the proxy's ceiling, and as a request
    /// that ended otherwise.
    fn proxy_hop_failed(&self, failed: &LoadingFailed) {
        let Some(permit) = self.proxy_hop(Some(failed.network_id())) else {
            return;
        };
        let document = Arc::clone(&*lock(&self.document));
        let refused = self.driver.proxy().is_some_and(|proxy| {
            proxy.refusal(
                &document,
                proxy::Answer::Failure {
                    error: &failed.error(),
                },
                None,
            )
        });
        if refused {
            self.run.identity().spawn(permit.refused());
        }
    }

    /// Gives back, as the proxy's refusal, the proxy's Permit of the hop
    /// whose document's response, paused at `paused` with `status`, the
    /// Session's proxy gave itself with a 429 or a 502 (the proxy-or-site
    /// rule), before the response goes on, so the proxy's ceiling is
    /// lowered by the time the navigation's call answers. A site's
    /// response, of any status, leaves the Permit to its hop's end.
    async fn proxy_answered(&self, paused: &PausedRequest, status: u16) {
        let Some(proxy) = self.driver.proxy() else {
            return;
        };
        let proxy_status = paused.response_header(PROXY_STATUS);
        let answer = proxy.response(paused.url(), proxy_status);
        if !proxy.refusal(paused.url(), answer, Some(status)) {
            return;
        }
        if let Some(permit) = self.proxy_hop(paused.network_id().map(NetworkId::as_str)) {
            permit.refused().await;
        }
    }

    /// Gives back, as the proxy's refusal, the proxy's Permit held on `carried`
    /// when a service-worker-carried navigation meets the proxy's own 429 or
    /// 502 (the proxy-or-site rule).
    async fn proxy_answered_carried(
        &self,
        paused: &PausedRequest,
        status: u16,
        carried: &PageState,
    ) {
        let driver = carried
            .navigating
            .as_ref()
            .map_or(&self.driver, |navigating| &navigating.driver);
        let Some(proxy) = driver.proxy() else {
            return;
        };
        let proxy_status = paused.response_header(PROXY_STATUS);
        let answer = proxy.response(paused.url(), proxy_status);
        if !proxy.refusal(paused.url(), answer, Some(status)) {
            return;
        }
        if let Some(permit) = carried.navigation.take_proxy() {
            permit.refused().await;
        }
    }

    /// Asks the page's navigation gate to admit `held`, a hop of the main
    /// frame's navigation, keeping its permit until the hop ends: the
    /// permit of the hop before is released first, since its 3xx or its
    /// refresh stub ended it. The wait counts against no deadline of the
    /// page, and its lease check holds the lease through it. A page with no
    /// gate admits it at once.
    async fn admit_by_gate(&self, held: &Held) -> Result<bool, Refusal> {
        if self.driver.value().gate().is_none() {
            return Ok(false);
        }
        let network_id = held.paused.network_id().cloned();
        let before = lock(&self.permit).take();
        let redirect = held.paused.redirected()
            || before
                .as_ref()
                .is_some_and(|(id, _)| id.is_some() && *id == network_id);
        drop(before);
        let navigation = Navigation {
            url: held.url().to_owned(),
            method: held.method().to_owned(),
            kind: if held.own_fetch && held.overrides.url.is_some() {
                NavigationKind::RouteRewrite
            } else if held.own_fetch && redirect {
                NavigationKind::OwnRedirect
            } else if held.own_fetch && self.state.take_own_lead(held.url()) {
                NavigationKind::OwnDocument
            } else if redirect {
                NavigationKind::Redirect
            } else {
                NavigationKind::Document
            },
        };
        let own_document = navigation.kind == NavigationKind::OwnDocument;
        if let Some(permit) = self.driver.admit(&navigation).await? {
            *lock(&self.permit) = Some((network_id, permit));
        }
        Ok(own_document)
    }

    /// Releases the current hop's permits on `carried` and arms redirect
    /// tracking for the next hop of a 3xx carried Service Worker response.
    fn arm_carried_redirect(&self, paused: &PausedRequest, carried: &Arc<PageState>) {
        self.arm_carried_redirect_to(
            paused,
            paused.url(),
            paused.response_header("location"),
            carried,
        );
    }

    /// Releases the current hop's permits on `carried` and arms redirect
    /// tracking for a 3xx carried Service Worker response using `location`
    /// resolved against `base_url`.
    fn arm_carried_redirect_to(
        &self,
        paused: &PausedRequest,
        base_url: &str,
        location: Option<&str>,
        carried: &Arc<PageState>,
    ) {
        let next_url = location.and_then(|location| {
            url::Url::parse(base_url)
                .ok()
                .and_then(|base| base.join(location).ok())
                .map(String::from)
        });
        carried.navigation.redirect_to(next_url.as_deref());
        let weak = Arc::downgrade(carried);
        let mut redirects = lock(&self.carried_redirects);
        redirects.retain(|_, page| page.strong_count() > 0);
        while redirects.len() + 2 > CARRIED_REDIRECT_LIMIT {
            let Some(oldest) = redirects.keys().next().cloned() else {
                break;
            };
            redirects.remove(&oldest);
        }
        if let Some(network_id) = paused.network_id() {
            redirects.insert(network_id.as_str().to_owned(), Weak::clone(&weak));
        }
        redirects.insert(paused.id().as_str().to_owned(), weak);
    }

    /// Arms carried-redirect tracking when a route fulfills a Service Worker
    /// navigation request (directly or after `route.fetch()`) with a 3xx status.
    fn arm_fulfilled_carried_redirect(
        &self,
        held: &Held,
        stage: &Stage,
        fulfillment: &Fulfillment,
    ) {
        if !cdp_response::redirects(fulfillment.status) {
            return;
        }
        let carried = match stage {
            Stage::Fetched {
                carried: Some(page),
                ..
            } => Some(Arc::clone(page)),
            Stage::Unanswered | Stage::Fetched { carried: None, .. } => {
                self.take_carried_worker_page(held)
            }
        };
        let Some(carried) = carried else {
            return;
        };
        let location = fulfillment
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("location"))
            .map(|(_, value)| value.as_str());
        self.arm_carried_redirect_to(&held.paused, held.url(), location, &carried);
    }

    /// Resolves a carried Service Worker navigation redirect hop from its
    /// `NetworkId` or `redirected_request_id`, consuming any armed keys.
    fn take_carried_redirect(&self, paused: &PausedRequest) -> Option<Arc<PageState>> {
        let mut redirects = lock(&self.carried_redirects);
        let by_network = paused
            .network_id()
            .and_then(|id| redirects.remove(id.as_str()));
        let by_redirect = paused.redirected_from().and_then(|id| redirects.remove(id));
        drop(redirects);
        let carried = by_network.or(by_redirect).and_then(|page| page.upgrade())?;
        carried.navigation.mark_taken();
        Some(carried)
    }

    /// Claims the page whose pending navigation `held` carries as a Service
    /// Worker request, matching armed redirect hops first and then pending
    /// navigation URLs (falling back to the pre-override URL when a route
    /// rewrote `held.url()`).
    fn take_carried_worker_page(&self, held: &Held) -> Option<Arc<PageState>> {
        let Sender::ServiceWorker { pending, .. } = &self.sender else {
            return None;
        };
        self.take_carried_redirect(&held.paused)
            .or_else(|| pending.take(held.url()))
            .or_else(|| {
                (held.url() != held.paused.url())
                    .then(|| pending.take(held.paused.url()))
                    .flatten()
            })
    }

    /// Asks the navigation gate to admit `held`, a service worker's request,
    /// when it carries a navigation pending on a page of its Session: one to
    /// that navigation's URL, fragment removed, in `navigate` mode or any
    /// other. Its permit is the navigation's, held until the page's `load`,
    /// and the navigation stays its page's: the page's gate admits it, the
    /// wait counting against none of the page's deadlines. Any other
    /// request is admitted at once. Answers the page whose navigation it
    /// carries, whose gate judges the document it brings back.
    ///
    /// # Errors
    ///
    /// The gate's refusal, with the page whose navigation it carries.
    async fn admit_for_worker(
        &self,
        held: &Held,
    ) -> Result<Option<Arc<PageState>>, WorkerAdmitError> {
        if !matches!(self.sender, Sender::ServiceWorker { .. }) {
            return Ok(None);
        }
        if self.driver.value().gate().is_none() && self.driver.proxy().is_none() {
            return Ok(None);
        }
        let Some(carried) = self.take_carried_worker_page(held) else {
            return Ok(None);
        };
        let driver = carried
            .navigating
            .as_ref()
            .map_or(&self.driver, |navigating| &navigating.driver);
        let navigation = Navigation {
            url: held.url().to_owned(),
            method: held.method().to_owned(),
            kind: NavigationKind::ServiceWorker,
        };
        let site_permit = match driver.admit(&navigation).await {
            Ok(permit) => permit,
            Err(refusal) => return Err(WorkerAdmitError::Gate(refusal, Some(carried))),
        };
        let proxy_permit = match driver.proxy_permit(held.url()).await {
            Ok(permit) => permit,
            Err(error) => {
                drop(site_permit);
                return Err(WorkerAdmitError::Proxy(error, carried));
            }
        };
        if let Some(permit) = site_permit {
            carried.navigation.hold(permit);
        }
        if let Some(permit) = proxy_permit {
            carried.navigation.hold_proxy(permit);
        }
        Ok(Some(carried))
    }

    /// Aborts `held`, which the page's navigation gate refused, and answers
    /// its refusal (`egress_refused`, `site_preferences_refused` or
    /// `response_limit_exceeded`): a navigation call waiting on the page
    /// raises it; with none waiting, its `page.request_failed` carries it,
    /// the Run trace records it and the waiters armed for it raise it.
    /// Aborted, the page keeps its document. A service worker's request
    /// that carried the navigation of the page `carried` raises it from
    /// that page's navigation call or waiters.
    async fn gate_refused(
        &self,
        held: &Held,
        refusal: &Refusal,
        carried: Option<&PageState>,
    ) -> CallError {
        let url = held.url();
        let page = carried.and_then(|state| state.navigating.as_ref().map(|page| (state, page)));
        let waiting = match page {
            Some((_, page)) => page.driver.navigation_waits(),
            None => self.driver.navigation_waits(),
        };
        if !matches!(self.sender, Sender::Page(_)) {
            // A worker's or a frame's request, which no page's event
            // reports, is recorded refused at once.
            self.leave_refusal(held, gate_failure(url, refusal));
        } else if let Some(network_id) = held.paused.network_id() {
            self.refusals
                .leave(network_id.as_str(), gate_failure(url, refusal), !waiting);
        }
        match page {
            Some((state, _)) if waiting => state.leave(gate_refused(url, refusal)),
            // No call waits on it: the waiters armed for it raise it.
            Some((_, page)) => page
                .refusals
                .refuse_navigation(url, gate_refused(url, refusal)),
            None if waiting => self.state.leave(gate_refused(url, refusal)),
            None if held.navigation => self
                .refusals
                .refuse_navigation(url, gate_refused(url, refusal)),
            None => {}
        }
        self.fail(held.paused.id(), AbortReason::Aborted).await;
        gate_refused(url, refusal)
    }

    /// How step 3 judges `held`: a hop of the main frame's navigation while
    /// a navigation call that may load a `file:` URL goes on as that call's,
    /// any other request as the page's own.
    fn egress_kind(&self, held: &Held) -> RequestKind {
        match *lock(&self.state.files) {
            Some(navigator) if held.navigation => RequestKind::Navigation(navigator),
            _ => RequestKind::Page,
        }
    }

    /// Refuses the navigation the page scheduled for its frame `frame` to
    /// `url`, when its scheme is one no request may use: the browser sends
    /// no request for it, and the call waiting on the page's navigation, or
    /// else its next call, raises the refusal.
    fn scheduled(&self, frame: &str, url: &str) {
        if !self.sender.is_pages() || frame != self.driver.main_frame().as_str() {
            return;
        }
        if let Some(refused) = hops::scheduled(url, &self.policy) {
            tracing::debug!(%refused, "the page scheduled a navigation the egress policy refuses");
            self.state.leave(refused.error());
        }
    }

    /// Tracks in-flight requests and checks `redirectResponse` hops when CDP
    /// `Fetch` is off on a clean relayed page so 3xx redirects to disallowed
    /// schemes still raise `egress_refused` (`rule: "scheme"`; ADRs 0017, 0120).
    fn request_sent(
        &self,
        network_id: String,
        url: String,
        method: String,
        frame: Option<&str>,
        document: bool,
        redirect: Option<RedirectHop>,
    ) {
        if self.state.is_fetch_active() {
            return;
        }
        let main_document =
            self.sender.is_pages() && document && frame == Some(self.driver.main_frame().as_str());
        if let Some(hop) = redirect
            && let Some(refused) =
                hops::redirect(&hop.url, hop.status, hop.location.as_deref(), &self.policy)
        {
            self.record_non_fetch_redirect_refusal(
                &network_id,
                &hop.url,
                &method,
                main_document,
                &refused,
            );
        }
        let mut in_flight = lock(&self.in_flight_requests);
        if in_flight.len() >= IN_FLIGHT_LIMIT
            && !in_flight.contains_key(&network_id)
            && let Some(oldest) = in_flight.keys().next().cloned()
        {
            in_flight.remove(&oldest);
        }
        in_flight.insert(
            network_id,
            InFlightRequest {
                url,
                method,
                main_document,
            },
        );
    }

    /// Checks a 3xx `Location` reported on `Network.responseReceivedExtraInfo`
    /// while CDP `Fetch` is off on a clean relayed page, catching redirects
    /// such as `http(s): -> file:` that Chromium rejects before sending a
    /// follow-up `Network.requestWillBeSent` (ADRs 0017 and 0120).
    fn response_redirect(&self, network_id: &str, status: u16, location: &str) {
        if self.state.is_fetch_active() {
            return;
        }
        let Some((url, method, main_document)) = lock(&self.in_flight_requests)
            .get(network_id)
            .map(|req| (req.url.clone(), req.method.clone(), req.main_document))
        else {
            return;
        };
        if let Some(refused) = hops::redirect(&url, status, Some(location), &self.policy) {
            self.record_non_fetch_redirect_refusal(
                network_id,
                &url,
                &method,
                main_document,
                &refused,
            );
        }
    }

    /// Records a 3xx non-HTTP redirect refusal discovered via `Network` events
    /// on a clean relayed page running without `Fetch`.
    fn record_non_fetch_redirect_refusal(
        &self,
        network_id: &str,
        url: &str,
        method: &str,
        main_document: bool,
        refused: &Refused,
    ) {
        if self.sender.records_at_once() {
            self.record_refusal(url, method, refused.failure());
        } else {
            self.refusals
                .leave(network_id, refused.failure(), !main_document);
        }
        if main_document {
            self.state.leave(refused.error());
        }
    }

    /// Refuses the redirect paused at `paused`, whose `Location` names a
    /// scheme no request may use, as step 3 refuses a request: it fails
    /// carrying the refusal, which the navigation waiting on it raises, or
    /// else the Run trace records.
    async fn refuse_redirect(&self, paused: &PausedRequest, refused: &Refused) {
        let navigation = self.main_document(paused);
        if self.sender.records_at_once() {
            self.record_refusal(paused.url(), paused.method(), refused.failure());
        } else if let Sender::ServiceWorker { session, log, .. } = &self.sender {
            let failure = refused.failure();
            record_outcome(self.run.identity(), &failure.code);
            log.service_worker_request(&ServiceWorkerRequest {
                session_id: session.clone(),
                url: paused.url().to_owned(),
                method: paused.method().to_owned(),
                resource_type: paused.resource_type(),
                failure: Some(RequestFailure {
                    error_text: NetError::BlockedByClient.name().to_owned(),
                    error: Some(failure),
                }),
            });
        } else if let Some(network_id) = paused.network_id() {
            self.refusals
                .leave(network_id.as_str(), refused.failure(), !navigation);
        } else {
            self.record_refusal(paused.url(), paused.method(), refused.failure());
        }
        if navigation {
            self.state.leave(refused.error());
        }
        self.fail(paused.id(), AbortReason::BlockedByClient).await;
    }

    /// Acts on the response paused at `paused`, which no `fetch` waits for:
    /// a redirect to a scheme no request may use is refused; a main-frame
    /// document's, or the one a service worker's request carrying a page's
    /// navigation brought back, goes on once the page's navigation gate
    /// judged it, and on its refusal the page is left on a blank document,
    /// the navigation call waiting on it raising the refusal; any other
    /// response goes on as it came, once the Response cache stored it.
    async fn responded(&self, paused: &PausedRequest) {
        let document = self.main_document(paused);
        let carried = lock(&self.carried)
            .remove(paused.id())
            .and_then(|page| page.upgrade());
        let storing = lock(&self.storing).remove(paused.id());
        let status = paused.status();
        self.record_answered(paused, document, carried.as_deref())
            .await;
        if document {
            self.proxy_answered(paused, status).await;
        } else if let Some(carried) = carried.as_deref() {
            if paused.responded() {
                self.proxy_answered_carried(paused, status, carried).await;
                if cdp_response::redirects(status) {
                    carried.navigation.release_hop();
                }
            } else {
                carried.navigation.release_hop();
            }
        }
        if document && !paused.responded() {
            self.drop_navigation_guard(paused);
        }
        if document
            && paused.responded()
            && self.state.is_own_fetch()
            && (300..400).contains(&status)
            && let Some(gate) = self.driver.value().gate()
        {
            self.judge_own_redirect(gate.as_ref(), paused, status, storing)
                .await;
            return;
        }
        if let Some(refused) = hops::redirect(
            paused.url(),
            status,
            paused.response_header("location"),
            &self.policy,
        ) {
            if document {
                self.drop_navigation_guard(paused);
            }
            self.refuse_redirect(paused, &refused).await;
            return;
        }
        if let Some(carried_page) = carried.as_ref()
            && paused.responded()
            && cdp_response::redirects(status)
        {
            self.arm_carried_redirect(paused, carried_page);
        }
        // A handler's page reads its main frame's documents through its
        // document reader (ADR 0119), a redirect's excepted.
        if document && paused.responded() && !cdp_response::redirects(status) {
            let nav = self.take_navigation_guard(paused);
            if let Some(reader) = self.driver.reader() {
                self.read_document(&reader, paused, status, false, storing, nav)
                    .await;
                return;
            }
        }
        // A response that never came (an error-stage pause) has no document
        // to judge.
        let already_read = if (document || carried.is_some()) && paused.responded() {
            match self
                .refused_document(paused, status, carried.as_deref(), None)
                .await
            {
                DocumentJudgment::Refused(_) => return,
                DocumentJudgment::Allowed(read) => read,
            }
        } else {
            None
        };
        self.stored_or_sent_on(paused, storing, already_read).await;
    }

    /// Asks the page's navigation `gate` how to handle a 3xx redirect
    /// response on an own-fetch document and applies its verdict.
    async fn judge_own_redirect(
        &self,
        gate: &dyn NavigationGate,
        paused: &PausedRequest,
        status: u16,
        storing: Option<cached::Storing>,
    ) {
        let headers = paused.response_header_list();
        let redirect = RedirectResponse {
            url: paused.url(),
            method: paused.method(),
            status,
            headers: &headers,
        };
        match gate.judge_redirect(&redirect).await {
            RedirectAction::Follow => {
                self.stored_or_sent_on(paused, storing, None).await;
            }
            RedirectAction::Handle => {
                let nav = self.take_navigation_guard(paused);
                if let Some(reader) = self.driver.reader() {
                    self.read_document(&reader, paused, status, true, storing, nav)
                        .await;
                } else {
                    let read = self.read_paused_body(paused.id()).await;
                    if let Some(storing) = storing {
                        self.record_live_read_body(paused, storing, &read).await;
                    }
                    self.stage_read_paused(paused, &read);
                    let entries = paused.response_headers_without(&[
                        "location",
                        "content-encoding",
                        "content-length",
                    ]);
                    self.fulfill_whole(paused.id(), status, entries, read.as_slice())
                        .await;
                }
            }
            RedirectAction::Abort(message) => {
                self.drop_navigation_guard(paused);
                self.fail_navigation(
                    paused,
                    gate_refused(paused.url(), &Refusal::Aborted { message }),
                )
                .await;
            }
        }
    }

    fn record_navigation_guard(&self, paused: &PausedRequest) {
        lock(&self.navigation_guards).record(paused, || self.driver.watch_navigation());
    }

    fn restore_navigation_guard(&self, paused: &PausedRequest, nav: NavigationGuard) {
        lock(&self.navigation_guards).restore(paused, nav);
    }

    fn take_navigation_guard(&self, paused: &PausedRequest) -> Option<NavigationGuard> {
        lock(&self.navigation_guards).take(paused)
    }

    fn drop_navigation_guard(&self, paused: &PausedRequest) {
        drop(lock(&self.navigation_guards).take(paused));
    }

    /// Reads the main frame's document whose response is paused at
    /// `paused` with `status` through the page's document `reader`, before
    /// anything renders it (ADR 0119): its body is read only when the
    /// reader asks for it, then the navigation gate judges it, and it goes
    /// on as it came, in the charset the reader names, or not at all, the
    /// page then left on a blank document and no download started. The
    /// navigation it answers keeps the site's own headers.
    async fn read_document(
        &self,
        reader: &Reader,
        paused: &PausedRequest,
        status: u16,
        strip_location: bool,
        storing: Option<cached::Storing>,
        nav: Option<NavigationGuard>,
    ) {
        let Some(page_id) = self.sender.page_id() else {
            return;
        };
        let headers = paused.response_header_list();
        let request_id = paused
            .network_id()
            .map(NetworkId::as_str)
            .unwrap_or_default();
        let document = ReadDocument {
            page_id: &page_id,
            request_id,
            own: reader.take_own(),
            url: paused.url(),
            status,
            headers: &headers,
        };
        let mut body = None;
        let mut reading = reader.read(&document, None);
        if reading == Reading::Body {
            let read = self.read_paused_body(paused.id()).await;
            reading = reader.read(&document, Some(read.as_slice()));
            body = Some(read);
        }
        match reading {
            Reading::Redirect(target) => {
                if let Some(nav) = nav {
                    self.restore_navigation_guard(paused, nav);
                }
                if let Some(storing) = storing
                    && let Some(read) = body.as_ref()
                {
                    self.record_live_read_body(paused, storing, read).await;
                }
                reader.expect_own();
                self.fulfill(
                    paused.id(),
                    Fulfillment {
                        status: 303,
                        headers: BTreeMap::from([("location".to_owned(), target)]),
                        body: String::new(),
                    },
                )
                .await;
                return;
            }
            Reading::Abort(message) => {
                self.fail_navigation(
                    paused,
                    gate_refused(paused.url(), &Refusal::Aborted { message }),
                )
                .await;
                return;
            }
            _ => {}
        }
        // A response read no further is judged by its headers alone.
        let judged = body.as_ref().map_or(&[][..], ReadBody::as_slice);
        if matches!(
            self.refused_document(paused, status, None, Some(judged))
                .await,
            DocumentJudgment::Refused(_)
        ) {
            return;
        }
        self.apply_reading(
            reader,
            paused,
            status,
            &headers,
            request_id,
            body,
            reading,
            strip_location,
            storing,
            nav,
        )
        .await;
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "finishes one paused main-frame document read with the parts already extracted by `read_document`"
    )]
    async fn apply_reading(
        &self,
        reader: &Reader,
        paused: &PausedRequest,
        status: u16,
        headers: &[(String, String)],
        request_id: &str,
        body: Option<ReadBody>,
        reading: Reading,
        strip_location: bool,
        storing: Option<cached::Storing>,
        nav: Option<NavigationGuard>,
    ) {
        let site = |stopped| SiteResponse {
            headers: headers.iter().cloned().collect(),
            stopped,
        };
        match reading {
            Reading::Stop => {
                if let Some(storing) = storing
                    && let Some(read) = body.as_ref()
                {
                    self.record_live_read_body(paused, storing, read).await;
                }
                reader.keep(request_id, site(true));
                tracing::debug!(
                    url.origin = goodfetch_engine::log::origin(paused.url()),
                    "a handler's page's response is no document it reads: its navigation stopped at the interception"
                );
                self.fulfill(
                    paused.id(),
                    Fulfillment {
                        status,
                        headers: BTreeMap::from([(
                            "content-type".to_owned(),
                            "text/html".to_owned(),
                        )]),
                        body: String::new(),
                    },
                )
                .await;
            }
            Reading::Charset(charset) => {
                self.fulfill_charset_reading(
                    reader,
                    paused,
                    status,
                    headers,
                    request_id,
                    body.as_ref(),
                    &charset,
                    strip_location,
                    storing,
                    nav,
                )
                .await;
            }
            Reading::AsItCame | Reading::Body => {
                if strip_location {
                    let read = match body {
                        Some(read) => read,
                        None => self.read_paused_body(paused.id()).await,
                    };
                    if let Some(storing) = storing {
                        self.record_live_read_body(paused, storing, &read).await;
                    }
                    self.stage_read_paused(paused, &read);
                    reader.keep(request_id, site(false));
                    let entries = paused.response_headers_without(&[
                        "location",
                        "content-encoding",
                        "content-length",
                    ]);
                    self.fulfill_whole(paused.id(), status, entries, read.as_slice())
                        .await;
                } else if let Some(storing) = storing {
                    self.stored_or_sent_on(paused, Some(storing), body).await;
                } else {
                    if let Some(read) = body.as_ref() {
                        self.stage_read_paused(paused, read);
                    } else {
                        self.stage_response_body(paused).await;
                    }
                    self.continue_response(paused.id()).await;
                }
            }
            Reading::Redirect(_) | Reading::Abort(_) => {}
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "finishes the `Reading::Charset` branch with the parts extracted by `apply_reading`"
    )]
    async fn fulfill_charset_reading(
        &self,
        reader: &Reader,
        paused: &PausedRequest,
        status: u16,
        headers: &[(String, String)],
        request_id: &str,
        body: Option<&ReadBody>,
        charset: &str,
        strip_location: bool,
        storing: Option<cached::Storing>,
        nav: Option<NavigationGuard>,
    ) {
        let owned;
        let read_body = if let Some(read) = body {
            read
        } else {
            owned = self.read_paused_body(paused.id()).await;
            &owned
        };
        let judged = read_body.as_slice();
        match self
            .verify_charset_body(paused, status, headers, judged, nav)
            .await
        {
            CharsetBodyCheck::Whole => {
                if let Some(storing) = storing {
                    self.record_live_document(paused, storing, judged, false)
                        .await;
                }
            }
            CharsetBodyCheck::Cut => {
                if let Some(storing) = storing {
                    self.record_live_document(paused, storing, judged, true)
                        .await;
                }
                return;
            }
            CharsetBodyCheck::Failed => return,
        }
        reader.keep(
            request_id,
            SiteResponse {
                headers: headers.iter().cloned().collect(),
                stopped: false,
            },
        );
        self.stage_read_paused(paused, read_body);
        let essence = headers
            .iter()
            .find(|(name, _)| name == "content-type")
            .and_then(|(_, value)| value.split(';').next())
            .map(str::trim)
            .filter(|essence| !essence.is_empty())
            .unwrap_or("text/html");
        let drop_headers: &[&str] = if strip_location {
            &[
                "content-type",
                "content-encoding",
                "content-length",
                "location",
            ]
        } else {
            &["content-type", "content-encoding", "content-length"]
        };
        let mut entries = paused.response_headers_without(drop_headers);
        entries.push(Header {
            name: "Content-Type".to_owned(),
            value: format!("{essence}; charset={charset}"),
        });
        self.fulfill_whole(paused.id(), status, entries, judged)
            .await;
    }

    /// Ensures a document about to be answered via `Fetch.fulfillRequest` on
    /// the charset path was not cut by the network (ADR 0118, D13, #1783).
    /// Returns [`CharsetBodyCheck::Whole`] when safe to fulfill, or
    /// [`CharsetBodyCheck::Cut`] / [`CharsetBodyCheck::Failed`] after failing
    /// the navigation with `response_truncated` (or the verification error).
    /// During Response recording replay, never issues a live verification GET
    /// (`C5.charset_refetches == 0`, #4915).
    async fn verify_charset_body(
        &self,
        paused: &PausedRequest,
        status: u16,
        headers: &[(String, String)],
        body: &[u8],
        nav: Option<NavigationGuard>,
    ) -> CharsetBodyCheck {
        match charset_completeness(paused.method(), status, headers, body.len()) {
            CharsetCompleteness::Whole => CharsetBodyCheck::Whole,
            CharsetCompleteness::Cut { received, expected } => {
                if nav.as_ref().is_some_and(NavigationGuard::has_ended) {
                    self.fail(paused.id(), AbortReason::Aborted).await;
                    return CharsetBodyCheck::Failed;
                }
                self.fail_navigation(
                    paused,
                    crate::errors::truncated(paused.url(), received, Some(expected)),
                )
                .await;
                CharsetBodyCheck::Cut
            }
            CharsetCompleteness::VerifyWithRefetch => {
                if self.replays_url(paused.url()) {
                    return CharsetBodyCheck::Whole;
                }
                let Some(refetch) = &self.state.charset_refetch else {
                    return CharsetBodyCheck::Whole;
                };
                let nav = nav.unwrap_or_else(|| self.driver.watch_navigation());
                if nav.has_ended() {
                    self.fail(paused.id(), AbortReason::Aborted).await;
                    return CharsetBodyCheck::Failed;
                }
                let expected = super::CharsetExpected {
                    url: paused.url(),
                    status,
                    body,
                };
                let nav_check = nav.clone();
                match refetch
                    .verify(expected, &self.state.engine_requests, nav)
                    .await
                {
                    CharsetVerification::Whole => {
                        if nav_check.has_ended() {
                            self.fail(paused.id(), AbortReason::Aborted).await;
                            return CharsetBodyCheck::Failed;
                        }
                        CharsetBodyCheck::Whole
                    }
                    CharsetVerification::Abandoned => {
                        self.fail(paused.id(), AbortReason::Aborted).await;
                        CharsetBodyCheck::Failed
                    }
                    CharsetVerification::Cut { received, expected } => {
                        if nav_check.has_ended() {
                            self.fail(paused.id(), AbortReason::Aborted).await;
                        } else {
                            self.fail_navigation(
                                paused,
                                crate::errors::truncated(paused.url(), received, expected),
                            )
                            .await;
                        }
                        CharsetBodyCheck::Cut
                    }
                    CharsetVerification::Failed(error) => {
                        if nav_check.has_ended() {
                            self.fail(paused.id(), AbortReason::Aborted).await;
                        } else {
                            self.fail_navigation(paused, error).await;
                        }
                        CharsetBodyCheck::Failed
                    }
                }
            }
        }
    }

    /// Fails the main-frame navigation paused at `paused` with `error`,
    /// leaving `error` for a waiting navigation call or recording it on the
    /// page's refusals when no call waits.
    async fn fail_navigation(&self, paused: &PausedRequest, error: CallError) {
        if self.driver.navigation_waits() {
            self.state.leave(error);
        } else {
            self.refusals.refuse_navigation(paused.url(), error.clone());
            record_outcome(self.run.identity(), error.code());
        }
        self.fail(paused.id(), AbortReason::Failed).await;
    }

    /// Judges the main-frame document whose response is paused at `paused`
    /// with `status` by the page's navigation gate, before anything renders
    /// it or a route gets it: `carried` is the page whose navigation a
    /// service worker's request carried, none for this pipeline's own page.
    /// On a refusal the request is answered with a blank document, and the
    /// refusal raises from the page's navigation call, or else from the
    /// waiters armed for it; the refusal is answered. A redirect, and a page
    /// with no gate, are never judged; `body` is the response's when it was
    /// read already, and is read only for a gate that reads it.
    async fn refused_document(
        &self,
        paused: &PausedRequest,
        status: u16,
        carried: Option<&PageState>,
        body: Option<&[u8]>,
    ) -> DocumentJudgment {
        let value = self.driver.value();
        let Some(gate) = value.gate().filter(|_| !cdp_response::redirects(status)) else {
            return DocumentJudgment::Allowed(None);
        };
        let read = match body {
            Some(_) => None,
            // A gate that reads no body costs the browser no read of it.
            None if !gate.reads_document_body() => None,
            None => Some(self.read_paused_body(paused.id()).await),
        };
        let body = body.unwrap_or_else(|| read.as_ref().map_or(&[][..], ReadBody::as_slice));
        let headers = paused.response_header_list();
        let response = DocumentResponse {
            url: paused.url(),
            status,
            headers: &headers,
            body,
        };
        let Err(refusal) = gate.judge_document(&response).await else {
            return DocumentJudgment::Allowed(read);
        };
        let error = gate_refused(paused.url(), &refusal);
        let page = carried.and_then(|state| state.navigating.as_ref().map(|page| (state, page)));
        let (state, driver, refusals) = match page {
            Some((state, page)) => (state, &page.driver, &page.refusals),
            None => (&*self.state, &self.driver, &self.refusals),
        };
        if driver.navigation_waits() {
            state.leave(error.clone());
        } else {
            tracing::info!(
                code = error.code(),
                url.origin = goodfetch_engine::log::origin(paused.url()),
                "the navigation gate refused a document no call waited on: the page is left blank"
            );
            refusals.refuse_navigation(paused.url(), error.clone());
            // The Run trace holds the Error code no reply carries (ADR 0072).
            record_outcome(self.run.identity(), error.code());
        }
        self.fulfill(
            paused.id(),
            Fulfillment {
                status: 200,
                headers: BTreeMap::from([("content-type".to_owned(), "text/html".to_owned())]),
                body: String::new(),
            },
        )
        .await;
        DocumentJudgment::Refused(error)
    }

    /// Reads the body of the response paused at `id`, after any content
    /// coding, distinguishing whole bytes, missing/undecodable answers, and
    /// bodies exceeding one CDP message.
    pub(super) async fn read_paused_body(&self, id: &PausedId) -> ReadBody {
        match cdp_response::whole_body_if_read(&self.driver, id.as_str()).await {
            Ok(Some(bytes)) => ReadBody::Whole(Bytes::from(bytes)),
            Ok(None) => ReadBody::Missing,
            Err(cdp_response::PastAMessage) => ReadBody::PastAMessage,
        }
    }

    /// Whether this pipeline should stage whole wire bytes for `url`: a
    /// main-frame document is always staged on a page, and any other response
    /// (iframe document or subresource) is staged only when a waiter,
    /// observer or listener wants its body.
    fn should_stage_whole(&self, main_document: bool, url: &str) -> bool {
        self.sender.is_pages()
            && self.state.bodies.is_attached()
            && (main_document || self.state.bodies.wants_response_body(url))
    }

    /// Evaluates `read` against ADR 0118 cut rules and the Run's response
    /// limits and stages the resulting [`StagedBody`] for `paused`.
    pub(super) fn stage_read_paused(&self, paused: &PausedRequest, read: &ReadBody) {
        if !self.sender.is_pages() || !self.state.bodies.is_attached() || !paused.responded() {
            return;
        }
        let headers = paused.response_headers();
        self.stage_read_paused_with_headers(paused, &headers, read);
    }

    /// Same as [`Self::stage_read_paused`], reusing already-collected response
    /// `headers`.
    pub(super) fn stage_read_paused_with_headers(
        &self,
        paused: &PausedRequest,
        headers: &BTreeMap<String, String>,
        read: &ReadBody,
    ) {
        if !self.sender.is_pages() || !self.state.bodies.is_attached() || !paused.responded() {
            return;
        }
        let status = paused.status();
        if cdp_response::redirects(status) || cdp_response::bodiless(Some(paused.method()), status)
        {
            return;
        }
        let Some(network_id) = paused.network_id() else {
            return;
        };
        let limits = self.response_limits;
        let staged = match read {
            ReadBody::Whole(bytes) => {
                if cdp_response::short_of_declared(
                    Some(paused.method()),
                    status,
                    headers,
                    bytes.len(),
                ) {
                    StagedBody::Cut(u64::try_from(bytes.len()).unwrap_or(u64::MAX))
                } else {
                    if !self.should_stage_whole(self.main_document(paused), paused.url()) {
                        return;
                    }
                    let decoded = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                    let declared = cdp_response::declared_length(headers);
                    match limits.judge_decoded(paused.url(), decoded, declared) {
                        Ok(()) => StagedBody::Whole(bytes.clone()),
                        Err(exceeded) => StagedBody::PastLimit(exceeded.error()),
                    }
                }
            }
            ReadBody::PastAMessage => {
                StagedBody::PastLimit(limits.past_the_size(paused.url()).error())
            }
            ReadBody::Missing => return,
        };
        self.state
            .bodies
            .stage(network_id.as_str().to_owned(), staged);
    }

    /// Stages wire bytes for a response the interception fulfills directly
    /// (cache hit, 304 revalidation, Response recording replay, or
    /// `route.fetch` + continue/fallback), before `Fetch.fulfillRequest` runs.
    pub(super) fn stage_fulfilled(
        &self,
        network_id: Option<&NetworkId>,
        main_document: bool,
        method: &str,
        url: &str,
        status: u16,
        body: &Bytes,
    ) {
        if cdp_response::redirects(status)
            || cdp_response::bodiless(Some(method), status)
            || !self.should_stage_whole(main_document, url)
        {
            return;
        }
        let Some(network_id) = network_id else {
            return;
        };
        let limits = self.response_limits;
        let decoded = u64::try_from(body.len()).unwrap_or(u64::MAX);
        let staged = match limits.judge_decoded(url, decoded, None) {
            Ok(()) => StagedBody::Whole(body.clone()),
            Err(exceeded) => StagedBody::PastLimit(exceeded.error()),
        };
        self.state
            .bodies
            .stage(network_id.as_str().to_owned(), staged);
    }

    /// Reads the response-stage wire bytes of `paused` (after content coding,
    /// before the renderer's charset decoding) and stages them for
    /// [`PageEvents`](crate::page_events::PageEvents) when the response is the
    /// main-frame document or matched a page waiter, observer or listener
    /// (ADRs 0118 and 0119, issue #2919). Skips bodiless, redirect, and
    /// declared-oversize responses so the browser's navigation and C5 counts
    /// stay untouched.
    pub(super) async fn stage_response_body(&self, paused: &PausedRequest) {
        if !paused.responded() {
            return;
        }
        let status = paused.status();
        if cdp_response::redirects(status) || cdp_response::bodiless(Some(paused.method()), status)
        {
            return;
        }
        if !self.should_stage_whole(self.main_document(paused), paused.url()) {
            return;
        }
        if paused.network_id().is_none() {
            return;
        }
        let headers = paused.response_headers();
        // Streaming responses such as Server-Sent Events never finish on their
        // own; calling `Fetch.getResponseBody` at Response stage would block
        // `Fetch.continueResponse` forever, starving `page.wait_for_response`
        // and letting `response.body` enforce its own `timeout.wait` instead.
        if is_event_stream(&headers) {
            return;
        }
        if paused_body::declared_within_limits(paused.url(), &headers, &self.response_limits)
            .is_err()
        {
            return;
        }
        let read = self.read_paused_body(paused.id()).await;
        self.stage_read_paused_with_headers(paused, &headers, &read);
    }

    /// Fails `held`, which step 4 blocked, as `BlockedByClient`, as a
    /// blocker does: a navigation's call raises the browser's
    /// `navigation_failed`, and any other request's failure is recorded in
    /// the Run trace. Answers the error a `fetch` of it raises.
    async fn blocked(&self, held: &Held) -> CallError {
        let url = held.url().to_owned();
        let details = NavigationFailedDetails {
            url: Some(url.clone()),
            error: Some(NetError::BlockedByClient.name().to_owned()),
        };
        let error = CallError::new(
            &NAVIGATION_FAILED,
            format!("{url} was blocked by the Session's Filter lists or `browser.block_resources`"),
            &details,
        );
        self.leave_refusal(
            held,
            ErrorData {
                code: NAVIGATION_FAILED.name.to_owned(),
                retryable: NAVIGATION_FAILED.retryable,
                details: error.details().cloned().unwrap_or_default(),
            },
        );
        self.fail(held.paused.id(), AbortReason::BlockedByClient)
            .await;
        error
    }

    /// Leaves `refusal` for `held`'s failure to carry, before the browser
    /// fails it: the Run trace records it unless the request is the
    /// navigation a call waits on, which raises it. A request no page's
    /// event reports, a frame's or a worker's, is recorded refused at once.
    fn leave_refusal(&self, held: &Held, refusal: ErrorData) {
        if self.sender.records_at_once() {
            self.record_refusal(held.url(), held.method(), refusal);
        } else if matches!(self.sender, Sender::ServiceWorker { .. }) {
            self.trace_service_worker(
                held,
                Some(RequestFailure {
                    error_text: NetError::BlockedByClient.name().to_owned(),
                    error: Some(refusal),
                }),
            );
        } else if let Some(network_id) = held.paused.network_id() {
            // A navigation the page sent itself, which no call waits on, is
            // recorded too.
            let recorded = !held.navigation || !self.driver.navigation_waits();
            self.refusals.leave(network_id.as_str(), refusal, recorded);
        } else {
            self.record_refusal(held.url(), held.method(), refusal);
        }
    }

    /// Judges the WebSocket the page opened to `url`, whose handshake no
    /// interception sees: the browser itself holds it to the domain policy
    /// where it connects (`launch`'s proxy script), and the engine records
    /// the refusal in the Run trace, as a request no call waited for that
    /// failed. On a Borrowed browser or behind the Session's own proxy
    /// nothing holds it, which is logged.
    fn web_socket(&self, url: &str) {
        let request = egress::Request {
            url,
            kind: RequestKind::Page,
        };
        let egress::Judgment::Refused(refused) = egress::judge(&request, &self.policy) else {
            return;
        };
        // Behind the egress relay, the relay refuses it as it connects and
        // records the refusal.
        if self.driver.relay().is_some() {
            return;
        }
        let borrowed = self
            .lookups
            .as_ref()
            .is_some_and(|lookups| lookups.borrowed());
        if borrowed || self.driver.proxy().is_some() {
            tracing::warn!(%refused, "a WebSocket the domain policy refuses is not held where it connects: the Session's browser or proxy is not the engine's");
            return;
        }
        self.record_refusal(url, "GET", refused.failure());
    }

    /// Records the request to `url` that `method` sent, refused with
    /// `refusal`, in the sender's request log, as a request that no call
    /// waited for failed, and its Error code in the Run's outcome record.
    fn record_refusal(&self, url: &str, method: &str, refusal: ErrorData) {
        record_outcome(self.run.identity(), &refusal.code);
        self.log.request_failed(&RequestFailed {
            url: url.to_owned(),
            method: method.to_owned(),
            failure: refusal,
        });
    }

    /// Records `held`, a service worker's own request, in the Run trace,
    /// sent on or refused with `failure` (ADR 0121); a page's request is
    /// its page's events'.
    fn trace_service_worker(&self, held: &Held, failure: Option<RequestFailure>) {
        let Sender::ServiceWorker { session, log, .. } = &self.sender else {
            return;
        };
        if let Some(error) = failure.as_ref().and_then(|failure| failure.error.as_ref()) {
            record_outcome(self.run.identity(), &error.code);
        }
        log.service_worker_request(&ServiceWorkerRequest {
            session_id: session.clone(),
            url: held.url().to_owned(),
            method: held.method().to_owned(),
            resource_type: held.paused.resource_type(),
            failure,
        });
    }

    /// Answers the request `id` with `fulfillment`.
    async fn fulfill(&self, id: &PausedId, fulfillment: Fulfillment) {
        let fulfilled = self
            .cdp
            .fulfill(Fulfill {
                id: id.clone(),
                status: fulfillment.status,
                headers: entries(&fulfillment.headers),
                body: fulfillment.body,
            })
            .await;
        if let Err(failure) = fulfilled {
            tracing::debug!(?failure, "a paused request went before it was fulfilled");
        }
    }

    /// Fails the request `id` with `reason`.
    async fn fail(&self, id: &PausedId, reason: AbortReason) {
        if let Err(failure) = self.cdp.fail(id, reason).await {
            tracing::debug!(?failure, "a paused request went before it was failed");
        }
    }

    /// Answers the request `id` with `status`, `headers`, each as given,
    /// and pre-encoded Base64 `body` (C5-7, #1895): whether the browser
    /// accepted the fulfillment.
    async fn fulfill_encoded(
        &self,
        id: &PausedId,
        status: u16,
        headers: Vec<Header>,
        body: String,
    ) -> bool {
        let fulfilled = self
            .cdp
            .fulfill(Fulfill {
                id: id.clone(),
                status,
                headers,
                body,
            })
            .await;
        if let Err(failure) = fulfilled {
            tracing::debug!(?failure, "a paused request went before it was fulfilled");
            return false;
        }
        true
    }

    /// Answers the request `id` with `status`, `headers`, each as given,
    /// and `body`: whether the browser accepted the fulfillment.
    async fn fulfill_whole(
        &self,
        id: &PausedId,
        status: u16,
        headers: Vec<Header>,
        body: &[u8],
    ) -> bool {
        self.fulfill_encoded(id, status, headers, BASE64.encode(body))
            .await
    }

    /// Lets the response paused at `id` go on as it came.
    async fn continue_response(&self, id: &PausedId) {
        if let Err(failure) = self.cdp.continue_response(id).await {
            tracing::debug!(?failure, "a paused response went before it was sent on");
        }
    }
}

/// `closed` for a fetched request whose response never came: its page,
/// its request or its Run went first.
fn gone(url: &str) -> CallError {
    closed(
        Closed::Response(url),
        format!("the response to {url} never came: its page, its request or its Run went first"),
    )
}

/// Validates a route's overrides on a crawl request's own document fetch
/// against Hook rules (ADR 0104, issue 777): no method change, no body change,
/// no `Cookie` or literal `Authorization` (nor `Proxy-*` / method-override
/// headers), and `secret_headers` must satisfy [`is_allowed_crawl_secret_header`].
fn validate_own_fetch_overrides(
    current_method: &str,
    current_body_base64: Option<&str>,
    overrides: &Overrides,
) -> Result<(), CallError> {
    if overrides
        .method
        .as_deref()
        .is_some_and(|method| method != current_method)
    {
        return Err(own_fetch_override_invalid(
            "$.method",
            "a route cannot change the method of a crawl request's own document fetch",
            "Enqueue the request with the method you need instead of changing it in a route.",
        ));
    }
    if overrides
        .post_data
        .as_deref()
        .is_some_and(|body| Some(body) != current_body_base64)
    {
        return Err(own_fetch_override_invalid(
            "$.post_data",
            "a route cannot change the body of a crawl request's own document fetch",
            "Enqueue the request with the body you need instead of changing it in a route.",
        ));
    }
    if let Some(headers) = &overrides.headers {
        for (name, _) in headers {
            let trimmed = name.trim();
            if trimmed.eq_ignore_ascii_case("cookie") {
                return Err(own_fetch_override_invalid(
                    "$.headers.cookie",
                    "a route cannot set `Cookie` on a crawl request's own document fetch",
                    "Manage cookies through the Session API instead of overriding `Cookie` in a route.",
                ));
            }
            if trimmed.eq_ignore_ascii_case("authorization") {
                return Err(own_fetch_override_invalid(
                    "$.headers.authorization",
                    "a route cannot set a literal `Authorization` header on a crawl request's own document fetch",
                    "Pass a Secret placeholder through `secret_headers` instead of a literal `Authorization` header.",
                ));
            }
            let lower = trimmed.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "x-http-method-override" | "x-http-method" | "x-method-override"
            ) || lower.starts_with("proxy-")
            {
                return Err(own_fetch_override_invalid(
                    &format!("$.headers.{lower}"),
                    &format!(
                        "a route cannot set `{trimmed}` on a crawl request's own document fetch"
                    ),
                    "Remove the forbidden header and use the engine's session, proxy or method APIs instead.",
                ));
            }
        }
    }
    if let Some(secret_headers) = &overrides.secret_headers {
        for (name, header) in secret_headers {
            if !is_allowed_crawl_secret_header(name, header) {
                let lower = name.trim().to_ascii_lowercase();
                return Err(own_fetch_override_invalid(
                    &format!("$.secret_headers.{lower}"),
                    &format!(
                        "a route cannot set `{name}` in `secret_headers` on a crawl request's own document fetch"
                    ),
                    "Use `Authorization` with a Secret placeholder value (optionally prefixed with an HTTP auth scheme such as `Bearer `) or a non-forbidden header.",
                ));
            }
        }
    }
    Ok(())
}

fn own_fetch_override_invalid(path: &str, message: &str, fix: &str) -> CallError {
    CallError::new(
        &PAGE_VALUE_INVALID,
        message,
        &PageValueInvalidDetails {
            direction: PageValueDirection::Argument,
            path: path.to_owned(),
            kind: PageValueKind::Object,
            constructor: None,
            fix: fix.to_owned(),
        },
    )
}

/// `page_handler_failed` for a route's handler that failed on a request to
/// `url`, saying `message`.
fn handler_failed(url: &str, message: &str) -> CallError {
    CallError::new(
        &PAGE_HANDLER_FAILED,
        format!("a route's handler failed on the request to {url}: {message}"),
        &PageHandlerFailedDetails {
            handler: PageHandler::Route,
            url: url.to_owned(),
            failure: message.to_owned(),
        },
    )
}

/// Outcome of [`PageContext::verify_charset_body`] on the charset fulfillment path.
#[derive(Debug, PartialEq, Eq)]
enum CharsetBodyCheck {
    /// Body is complete (or answered from a Response recording replay) and safe to fulfill.
    Whole,
    /// Body was cut (either short of `Content-Length` or cut on verification GET).
    Cut,
    /// Verification failed for another reason (navigation already failed).
    Failed,
}

/// How the charset path tells whether a document paused before
/// `Fetch.fulfillRequest` was cut (ADR 0118, D13, #1783).
#[derive(Debug, PartialEq, Eq)]
enum CharsetCompleteness {
    /// Safe to fulfill without a second GET.
    Whole,
    /// Plain `Content-Length` body shorter than declared: cut with no refetch.
    Cut { received: u64, expected: u64 },
    /// Chunked, content-coded, or lengthless `GET`: must verify with one
    /// second GET.
    VerifyWithRefetch,
}

/// Decides how to verify completeness of a document read through
/// [`Reading::Charset`].
fn charset_completeness(
    method: &str,
    status: u16,
    headers: &[(String, String)],
    received: usize,
) -> CharsetCompleteness {
    if cdp_response::bodiless(Some(method), status) {
        return CharsetCompleteness::Whole;
    }
    let coded = headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("content-encoding")
            && !value.trim().is_empty()
            && !value.trim().eq_ignore_ascii_case("identity")
    });
    let chunked = headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
    });
    let declared = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<u64>().ok());
    if !coded
        && !chunked
        && let Some(expected) = declared
    {
        let received = u64::try_from(received).unwrap_or(u64::MAX);
        return if received < expected {
            CharsetCompleteness::Cut { received, expected }
        } else {
            CharsetCompleteness::Whole
        };
    }
    if method.eq_ignore_ascii_case("GET") {
        CharsetCompleteness::VerifyWithRefetch
    } else {
        CharsetCompleteness::Whole
    }
}

/// Whether a non-navigation subresource request is Chromium's implicit default
/// `/favicon.ico` probe (`http`/`https`, path `/favicon.ico`, no query,
/// `Other` or `Image` resource kind, same origin as the current main document;
/// #2100).
fn is_default_favicon(url: &str, kind: ResourceKind, document: &str) -> bool {
    if !matches!(kind, ResourceKind::Other | ResourceKind::Image) || !url.ends_with("/favicon.ico")
    {
        return false;
    }
    url::Url::parse(url).is_ok_and(|parsed| {
        matches!(parsed.scheme(), "http" | "https")
            && parsed.path() == "/favicon.ico"
            && parsed.query().is_none()
            && url::Url::parse(document).is_ok_and(|doc| doc.origin() == parsed.origin())
    })
}

/// Whether `headers` carries a `text/event-stream` media type (Server-Sent Events).
fn is_event_stream(headers: &BTreeMap<String, String>) -> bool {
    headers.get("content-type").is_some_and(|value| {
        value
            .split(';')
            .next()
            .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/event-stream"))
    })
}

#[cfg(test)]
mod charset_completeness_tests {
    use super::{CharsetCompleteness, charset_completeness};

    fn headers(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn plain_content_length_compares_bytes_without_refetch() {
        let h = headers(&[("content-type", "text/html"), ("content-length", "200")]);
        assert_eq!(
            charset_completeness("GET", 200, &h, 100),
            CharsetCompleteness::Cut {
                received: 100,
                expected: 200,
            }
        );
        assert_eq!(
            charset_completeness("GET", 200, &h, 200),
            CharsetCompleteness::Whole
        );
    }

    #[test]
    fn chunked_and_coded_get_requests_refetch_while_non_get_and_bodiless_do_not() {
        let chunked = headers(&[
            ("content-type", "text/html"),
            ("transfer-encoding", "chunked"),
        ]);
        assert_eq!(
            charset_completeness("GET", 200, &chunked, 100),
            CharsetCompleteness::VerifyWithRefetch
        );
        assert_eq!(
            charset_completeness("POST", 200, &chunked, 100),
            CharsetCompleteness::Whole
        );

        let gzip = headers(&[
            ("content-type", "text/html"),
            ("content-encoding", "gzip"),
            ("content-length", "200"),
        ]);
        assert_eq!(
            charset_completeness("GET", 200, &gzip, 300),
            CharsetCompleteness::VerifyWithRefetch
        );

        assert_eq!(
            charset_completeness("GET", 204, &chunked, 0),
            CharsetCompleteness::Whole
        );
        assert_eq!(
            charset_completeness("HEAD", 200, &gzip, 0),
            CharsetCompleteness::Whole
        );
    }

    #[test]
    fn own_fetch_overrides_reject_forbidden_changes_and_allow_bearer_placeholder() {
        use std::collections::BTreeMap;

        use goodfetch_protocol::page::functions::PAGE_VALUE_INVALID;
        use goodfetch_protocol::page::request::SecretHeader;

        use super::{Overrides, validate_own_fetch_overrides};

        let empty = Overrides::default();
        assert!(validate_own_fetch_overrides("GET", None, &empty).is_ok());

        let same_method = Overrides {
            method: Some("GET".to_owned()),
            ..Overrides::default()
        };
        assert!(validate_own_fetch_overrides("GET", None, &same_method).is_ok());

        let changed_method = Overrides {
            method: Some("POST".to_owned()),
            ..Overrides::default()
        };
        assert_eq!(
            validate_own_fetch_overrides("GET", None, &changed_method)
                .unwrap_err()
                .code(),
            PAGE_VALUE_INVALID.name
        );

        let changed_body = Overrides {
            post_data: Some("aGVsbG8=".to_owned()),
            ..Overrides::default()
        };
        assert_eq!(
            validate_own_fetch_overrides("GET", None, &changed_body)
                .unwrap_err()
                .code(),
            PAGE_VALUE_INVALID.name
        );
        assert!(validate_own_fetch_overrides("POST", Some("aGVsbG8="), &changed_body).is_ok());

        let cookie = Overrides {
            headers: Some(vec![("Cookie".to_owned(), "a=b".to_owned())]),
            ..Overrides::default()
        };
        assert_eq!(
            validate_own_fetch_overrides("GET", None, &cookie)
                .unwrap_err()
                .code(),
            PAGE_VALUE_INVALID.name
        );

        let literal_auth = Overrides {
            headers: Some(vec![("Authorization".to_owned(), "Bearer raw".to_owned())]),
            ..Overrides::default()
        };
        assert_eq!(
            validate_own_fetch_overrides("GET", None, &literal_auth)
                .unwrap_err()
                .code(),
            PAGE_VALUE_INVALID.name
        );

        let secret_cookie = Overrides {
            secret_headers: Some(BTreeMap::from([(
                "Cookie".to_owned(),
                SecretHeader::Value {
                    placeholder: "tok".to_owned(),
                    prefix: None,
                },
            )])),
            ..Overrides::default()
        };
        assert_eq!(
            validate_own_fetch_overrides("GET", None, &secret_cookie)
                .unwrap_err()
                .code(),
            PAGE_VALUE_INVALID.name
        );

        let bearer_placeholder = Overrides {
            secret_headers: Some(BTreeMap::from([(
                "Authorization".to_owned(),
                SecretHeader::Value {
                    placeholder: "api_token".to_owned(),
                    prefix: Some("Bearer ".to_owned()),
                },
            )])),
            ..Overrides::default()
        };
        assert!(validate_own_fetch_overrides("GET", None, &bearer_placeholder).is_ok());
    }
}
