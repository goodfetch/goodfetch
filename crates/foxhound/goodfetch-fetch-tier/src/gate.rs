//! What Foxhound sets on a handler's pages (spec #579's `gate`; ADRs 0086,
//! 0087, 0093, 0118 and 0121): Collie's `NavigationGate`, filled with the
//! per-domain Politeness and the robots.txt of the host each navigation
//! goes to, and Collie's `LeaseCheck`, the attempt's own.
//!
//! While an attempt runs, [`FetchTiers::attempt_pages`](crate::FetchTiers::attempt_pages)
//! binds its pages under `(crawl_request_id, lease_epoch)`: its own crawl
//! page, every page its handler opens carrying that pair, and every popup
//! opened from them take that attempt's value; a page opened without the pair
//! is a program's page and takes neither gate nor lease. The gate then admits
//! each navigation, redirect hop, `page.request` and service worker's
//! navigation request of such a page:
//!
//! - **Its permit.** A request to the attempt's own domain key goes under
//!   the Permit the attempt's admission holds, its document having arrived
//!   before the handler ran, so the domain keeps one request in flight; any
//!   other domain key takes a Permit of its own beside the Run's requests,
//!   as a hedge's second copy does (ADR 0040), waiting while the domain is
//!   full or its delay has not passed, and given back once the permit is
//!   released.
//! - **robots.txt.** The host's robots.txt is read through the copy the
//!   user's runs share (ADR 0086), fetched under that permit when the copy
//!   has none to use, and judged, as the use signals below, by the one
//!   judge of a site's preferences (`site_preferences`); the groups for
//!   `goodfetch-foxhound` and for
//!   `site_preferences.robots_txt_user_agent` apply, merged, else `*`'s
//!   (ADR 0090). A URL they disallow is refused with `robots_txt`, and a
//!   host whose Crawl-delay is above `site_preferences.max_crawl_delay`
//!   with `crawl_delay`. With `site_preferences.respect_robots_txt` off,
//!   its rules are not applied, and it is read only for its use signals.
//! - **Its host's declared use signals.** While
//!   `site_preferences.respect_use_signals` is on, a request whose host
//!   declared, before it is sent, that the Run's `site_preferences.purpose`
//!   is refused is refused with `use_signals` and never leaves: the
//!   `Content-Signal` lines of its robots.txt's groups that apply, and
//!   `TDMRep`'s well-known file, fetched once per origin for the Run, as a
//!   crawl request is judged before it is sent (ADR 0093).
//! - **Its document's use signals.** While
//!   `site_preferences.respect_use_signals` is on, a main-frame document
//!   whose response's AI-use signals refuse the Run's
//!   `site_preferences.purpose` is refused with `use_signals`, and the page
//!   is left on a blank document: `TDMRep`'s `tdm-reservation` header or
//!   `<meta>`, aipref's `Content-Usage` header, and the RSL license its
//!   `Link` header or `<link>` element names, fetched once for the Run
//!   through its shared signal files, as the crawl request's own document
//!   is judged. A page a document tier serves is judged the same way, its
//!   navigations' documents and its `page.request`s' responses alike.
//! - **The delay between starts.** The request waits until the domain's
//!   last start, by any sharing run, is its Crawl-delay ago, and on its
//!   own domain key, or after a robots.txt it fetched, also
//!   `politeness.domain.delay`. There, its start is taken in the
//!   Politeness file at once, so two handlers' requests never read the
//!   same last start and go together; on another key, its Permit's rule
//!   already spaced it, and its start is recorded for every run sharing the
//!   domain.
//!
//! The page holds the lease through every wait (`LeaseCheck::permit_wait`),
//! which the crawl renews and names in the Run's live status. A request of
//! no HTTP(S) URL goes ungated.
//!
//! The same gate admits each hop after the first of a crawl request's
//! redirect chain on a document tier ([`ChainGate`]; ADR 0118), after the
//! Frontier's checks of the hop, in this order: a hop leaving the crawl's
//! scope ends the request `skipped` with `out_of_scope`, one to a host the
//! Run's domain policy refuses with `domain_policy`, and one to a key the
//! Frontier admitted for another request with `duplicate` (ADRs 0093, 0118
//! and 0120). The gate asks them of the actor that owns its crawl's Run
//! state, through the [`HopChecks`] the crawl hands down (ADR 0142): this
//! crate does not depend on the crawl. A hop whose URL names an address a page may not reach in
//! place of a host, or whose name resolves to one, ends it `skipped` with
//! `domain_policy` too, before the gate reads its robots.txt (ADR 0017); a
//! refusal of the gate's ends it `skipped` with its reason, but for a
//! robots.txt that could not be read, with no earlier copy: the crawl
//! request is then retried as one whose own robots.txt could not be read
//! ([`Stop::RobotsTxtUnreachable`]).
//!
//! Size: one concern, the gate of an attempt's pages and of its document's
//! redirect hops, with what it judges them by: the value the attempt hands
//! over, the robots.txt groups that apply and the AI-use signals declared.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

use tokio::time::Instant;

use bytes::Bytes;
use goodfetch_engine::CallError;
use goodfetch_engine::admission::{Room, SecondCopies, SecondCopy};
use goodfetch_engine::deadline::Enclosing;
use goodfetch_engine::egress::{Policy, Refused};
use goodfetch_engine::governor::Permit as HttpAdmission;
use goodfetch_engine::lease::{LeaseCheck, LeaseEnded, PermitWait};
use goodfetch_engine::politeness::{Politeness, PolitenessError};
use goodfetch_engine::robots_txt::{self, Fetch};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::RunStateError;
use goodfetch_engine::run_trace::RequestLog;
use goodfetch_frontier::DomainKeys;
use goodfetch_page::BrowserRun;
use goodfetch_page::page_value::{
    Admission, Answered, DocumentJudgment, DocumentResponse, LendCommit, Navigation,
    NavigationGate, NavigationKind, Permit, RedirectAction, RedirectJudgment, RedirectResponse,
    Refusal, Sending,
};
use goodfetch_protocol::effect::EffectAttempt;
use goodfetch_protocol::foxhound::crawl::{
    ATTEMPT_ENDED, RESPONSE_UNAVAILABLE, RETRY_AFTER_UNPARSABLE, UnparsableRetryAfter,
};
use goodfetch_protocol::foxhound::frontier::HttpMethod;
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::foxhound::progress::{
    BACKOFF, CRAWL_DELAY, DOMAIN_CONCURRENCY, DOMAIN_DELAY, ROBOTS_TXT,
};
use goodfetch_protocol::foxhound::settings::{
    POLITENESS_DOMAIN_CONCURRENCY, POLITENESS_DOMAIN_DELAY, POLITENESS_RETRY_AFTER_MAX,
    SITE_PREFERENCES_RESPECT_ROBOTS_TXT,
};
use goodfetch_protocol::governor::WorkKind;
use goodfetch_protocol::page::{PageAttempt, SessionId};
use goodfetch_protocol::settings::page_check::PageCheck;
use serde_json::json;
use url::Url;

use crate::chain::{self, Following, Gating, HopGate, Next, Redirected, Skip, Stop};
use crate::content_types::ContentTypes;
use crate::discovered_api::Capture;
use crate::driver::Hop;
use crate::headers::Headers;
use crate::pending_bytes::{AttemptBytes, PendingBytes, PendingBytesGuard};
use crate::site_preferences::{
    self, AfterRobotsTxt, Reading, RefusedBy, Request, RobotsTxtCopies, SitePreferences,
};
use crate::transports::AddressCheck;
use crate::transports::judged;
use crate::use_signals::UseSignals;

/// Fetches a site file at a location for a Run, a robots.txt or an AI-use
/// signal file, as a pool Session's own HTTP transport does
/// (`HttpTier::robots_txt_fetch`).
pub type RobotsTxtFetch = Arc<dyn Fn(RunIdentity, Url) -> Fetch<'static> + Send + Sync>;

/// How long a request beside the Run's own whose domain is full waits
/// before it asks for room again: the Politeness file wakes only the
/// admission's own waiters.
const FULL_RETRY: Duration = Duration::from_millis(250);

/// The second copy `room` gave a request beside the Run's own, or when it
/// asks for room again: at the moment its key named, or [`FULL_RETRY`]
/// after `now` while its domain is full. A handler's navigation to another
/// domain key and a tier race's navigation wait for room alike.
///
/// # Errors
///
/// When to ask again, for a `room` that holds no copy.
pub fn room_taken(room: Room, now: Instant) -> Result<SecondCopy, Instant> {
    match room {
        Room::Taken(copy) => Ok(copy),
        Room::Until(moment) => Err(moment),
        Room::Full => Err(now + FULL_RETRY),
    }
}

/// Validators from the Continuous crawl's previous visit. The revisit
/// handles the site's 304 itself, even with Response cache revalidation
/// enabled (ADR 0139).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConditionalRevisit {
    /// Stored `ETag` validator from the previous visit.
    pub etag: Option<String>,
    /// Stored `Last-Modified` validator from the previous visit.
    pub last_modified: Option<String>,
}

/// Handle to mark a tier-race navigation branch cancelled so late browser
/// document reads do not charge bytes after the losing branch's reservation
/// was released (spec #2194).
#[derive(Clone, Debug)]
pub struct NavigationCancel(Arc<crate::sync::AtomicBool>);

impl NavigationCancel {
    /// Marks the associated navigation branch cancelled.
    pub fn cancel(&self) {
        self.0.store(true, crate::sync::Ordering::SeqCst);
    }
}

/// Immutable caller-supplied attempt inputs used to construct a [`HandOver`].
/// Fetch-tier-private mutable coordination state (`browser_stop`,
/// `browser_chain`, `kept_responses`, `navigation_cancelled`, `secret_headers`,
/// and `capture`) is initialized inside `goodfetch-fetch-tier` by
/// [`HandOver::new`].
#[derive(Clone)]
pub struct HandOverInputs {
    /// What every attempt of its Run hands over alike.
    pub of_run: Arc<RunHandOver>,
    /// The ID of its crawl request.
    pub crawl_request: String,
    /// The lease epoch of this attempt of its crawl request.
    pub lease_epoch: u64,
    /// The domain key of its crawl request, whose Permit its admission
    /// holds.
    pub domain_key: String,
    /// Room for requests beside those the Run admitted.
    pub second_copies: SecondCopies,
    /// The attempt's lease.
    pub lease: Arc<dyn LeaseCheck>,
    /// The HTTP admission the Resource governor gave the attempt, given
    /// back once its crawl request's own document is fetched.
    pub fetch_admission: FetchAdmission,
    /// The moment its crawl request's own send was reserved at its
    /// Permit's grant, on a Politeness held in memory (#2171), until its
    /// first send takes it.
    pub reserved_send: ReservedSend,
    /// The Page check its crawl request's Label declares of its own, which
    /// judges the browser pages the attempt opens in place of their
    /// Session's (ADR 0093).
    pub page_check: Option<PageCheck>,
    /// The main-content step its crawl request's Label chooses with
    /// `content.extractor`, which every page the attempt serves or opens
    /// reads its formats with over the Run's; none when the Label leaves
    /// it to the Run.
    pub extractor: Option<goodfetch_extractor::BuiltIn>,
    /// The encoding `fetch.encoding` forces on the crawl request's own
    /// document, its Label's else the Run's (ADR 0119); none of the
    /// handler's own navigations takes it.
    pub encoding: Option<&'static encoding_rs::Encoding>,
    /// The types `crawl.content_types` lets the crawl request's own
    /// document be, its Label's else the Run's (ADR 0119); none of the
    /// handler's own navigations is judged by them.
    pub content_types: ContentTypes,
    /// The statuses `crawl.handle_statuses` hands to the handler as they are,
    /// its Label's else the Run's (ADRs 0093 and 0118).
    pub handle_statuses: std::collections::BTreeSet<u16>,
    /// The readers of the untouched page its crawl request's Label reads
    /// each document it is served with, built once per Run (ADR 0138).
    pub untouched: Arc<crate::untouched::UntouchedReaders>,
    /// Kept-responses configuration compiled once for this request's scope
    /// (ADRs 0110 and 0140); `None` when `fetch.kept_responses.urls` is empty.
    pub kept_config: Option<crate::kept_responses::KeptResponsesConfig>,
    /// Per-attempt WARC 1.1 capture tap when `warc.enabled` is true (ADRs 0105,
    /// 0122 and 0140 C5); observed through the browser page's existing
    /// response observer.
    pub warc: Option<crate::warc::WarcCapture>,
    /// How the attempt fetches a site file, a robots.txt or an AI-use
    /// signal file, when the copy its Run reads has none: from the own
    /// HTTP transport of a Session of the Run's pool, never from a browser
    /// page, whatever tier the attempt runs on (#2422); none when the
    /// attempt reads no site file, or the Run has no transport.
    pub site_files: Option<RobotsTxtFetch>,
    /// Conditional request validators for a Continuous crawl revisit (ADR 0139);
    /// `None` on batch crawls, first visits, and non-conditional revisits.
    pub conditional_revisit: Option<ConditionalRevisit>,
    /// The Label-scoped Session settings (such as `secrets.placeholders`,
    /// ADRs 0092 and 0093) its crawl request's Label declares over the Run's.
    pub label_settings: goodfetch_engine::settings::Values,
    /// Per-attempt ledger of pending analysis bytes owned by [`AttemptPages`](crate::AttemptPages)
    /// (spec #2194).
    pub attempt_bytes: AttemptBytes,
}

/// What a crawl's attempt hands over with its pages, built once per
/// attempt: what every attempt of its Run hands over alike, and what its
/// own request adds. Every tier the attempt runs on takes it whole.
#[derive(Clone)]
pub struct HandOver {
    /// What every attempt of its Run hands over alike.
    pub of_run: Arc<RunHandOver>,
    /// The ID of its crawl request.
    pub crawl_request: String,
    /// The lease epoch of this attempt of its crawl request.
    pub lease_epoch: u64,
    /// The domain key of its crawl request, whose Permit its admission
    /// holds.
    pub domain_key: String,
    /// Room for requests beside those the Run admitted.
    pub second_copies: SecondCopies,
    /// The attempt's lease.
    pub lease: Arc<dyn LeaseCheck>,
    /// The HTTP admission the Resource governor gave the attempt, given
    /// back once its crawl request's own document is fetched.
    pub fetch_admission: FetchAdmission,
    /// The moment its crawl request's own send was reserved at its
    /// Permit's grant, on a Politeness held in memory (#2171), until its
    /// first send takes it.
    pub reserved_send: ReservedSend,
    /// The Page check its crawl request's Label declares of its own, which
    /// judges the browser pages the attempt opens in place of their
    /// Session's (ADR 0093).
    pub page_check: Option<PageCheck>,
    /// The main-content step its crawl request's Label chooses with
    /// `content.extractor`, which every page the attempt serves or opens
    /// reads its formats with over the Run's; none when the Label leaves
    /// it to the Run.
    pub extractor: Option<goodfetch_extractor::BuiltIn>,
    /// The encoding `fetch.encoding` forces on the crawl request's own
    /// document, its Label's else the Run's (ADR 0119); none of the
    /// handler's own navigations takes it.
    pub encoding: Option<&'static encoding_rs::Encoding>,
    /// The types `crawl.content_types` lets the crawl request's own
    /// document be, its Label's else the Run's (ADR 0119); none of the
    /// handler's own navigations is judged by them.
    pub content_types: ContentTypes,
    /// The statuses `crawl.handle_statuses` hands to the handler as they are,
    /// its Label's else the Run's (ADRs 0093 and 0118).
    pub handle_statuses: std::collections::BTreeSet<u16>,
    /// The readers of the untouched page its crawl request's Label reads
    /// each document it is served with, built once per Run (ADR 0138).
    pub untouched: Arc<crate::untouched::UntouchedReaders>,
    /// Kept-responses configuration compiled once for this request's scope
    /// (ADRs 0110 and 0140); `None` when `fetch.kept_responses.urls` is empty.
    pub kept_config: Option<crate::kept_responses::KeptResponsesConfig>,
    /// Per-attempt WARC 1.1 capture tap when `warc.enabled` is true (ADRs 0105,
    /// 0122 and 0140 C5); observed through the browser page's existing
    /// response observer.
    pub warc: Option<crate::warc::WarcCapture>,
    /// How the attempt fetches a site file, a robots.txt or an AI-use
    /// signal file, when the copy its Run reads has none: from the own
    /// HTTP transport of a Session of the Run's pool, never from a browser
    /// page, whatever tier the attempt runs on (#2422); none when the
    /// attempt reads no site file, or the Run has no transport.
    pub site_files: Option<RobotsTxtFetch>,
    /// Conditional request validators for a Continuous crawl revisit (ADR 0139);
    /// `None` on batch crawls, first visits, and non-conditional revisits.
    pub conditional_revisit: Option<ConditionalRevisit>,
    /// The Label-scoped Session settings (such as `secrets.placeholders`,
    /// ADRs 0092 and 0093) its crawl request's Label declares over the Run's.
    pub label_settings: goodfetch_engine::settings::Values,
    /// Per-attempt ledger of pending analysis bytes owned by [`AttemptPages`](crate::AttemptPages)
    /// (spec #2194).
    pub attempt_bytes: AttemptBytes,
    /// What a sample's browser run captures of the JSON calls its page
    /// makes, for the `discovered_api` tier's plan (ADR 0020); none on
    /// any other run ([`HandOver::capturing`]).
    capture: Option<Capture>,
    /// Kept responses collected on this attempt's own page for the handler's
    /// `keptResponse` / `keptResponses` (ADRs 0110 and 0121); created fresh
    /// per `browser` or `light_browser` navigation from `kept_config`.
    kept_responses: Option<crate::kept_responses::KeptResponses>,
    /// Secret placeholder headers returned by the attempt's `before_request`
    /// Hooks (ADRs 0092 and 0104), bound and checked at every hop.
    secret_headers:
        std::collections::BTreeMap<String, goodfetch_protocol::page::request::SecretHeader>,
    /// Crawl-level stop reason recorded when the browser tier's navigation
    /// gate refuses a crawl request's own document fetch (such as a route
    /// rewrite leaving scope or hitting robots.txt, ADR 0104).
    browser_stop: BrowserStop,
    /// Redirect hops followed by a crawl request's own browser navigation
    /// (ADR 0118), enforcing `fetch.redirect.max` and reporting hops to the
    /// Frontier.
    browser_chain: BrowserChain,
    /// Per-navigation cancellation flag set when a tier-race navigation loses,
    /// preventing late document reads from charging or recording bytes after
    /// the losing branch's reservation was released (spec #2194).
    navigation_cancelled: Option<Arc<crate::sync::AtomicBool>>,
}

/// A redirect hop of a crawl request, as the actor that owns its crawl's
/// Run state is asked of it: the request it is a hop of, and what it is
/// sent with.
#[derive(Clone, Debug)]
pub struct ChainHop {
    /// The crawl request's ID.
    pub crawl_request: String,
    /// Where the hop is sent.
    pub url: Url,
    /// The method it is sent with.
    pub method: HttpMethod,
    /// The body it is sent with, if any.
    pub body: Option<Bytes>,
}

/// The boxed future a [`HopChecks`] answers: where the hop leads its
/// request, or why the Run state could not say.
pub type HopAnswer<'a> = Gating<'a, Result<goodfetch_frontier::Hop, RunStateError>>;

/// How a crawl request's redirect chain reaches the actor that owns its
/// crawl's Run state (ADR 0142): each call is one message to the actor and
/// its answer, which the chain waits for. The crawl hands one down, once a
/// Run, in its [`RunHandOver`].
pub trait HopChecks: Send + Sync {
    /// Ask the crawl's owner for an exclusive attach under this lease.
    /// A redirect-only checker has no pool and refuses the request.
    fn reserve_for_lend(
        &self,
        _session: SessionId,
        _lease: Arc<dyn LeaseCheck>,
    ) -> Gating<'_, Option<LendCommit>> {
        Box::pin(std::future::ready(None))
    }

    /// Where `hop` leads its request, as the Frontier judges a redirect
    /// hop (`goodfetch_frontier::VisitedStore::redirect_hop`): out of the scope, to a
    /// host the domain policy refuses, to a key another request holds, or
    /// on.
    fn check(&self, hop: ChainHop) -> HopAnswer<'_>;

    /// Where `hop` leads its request when rewritten by a route or Hook,
    /// judged against the Run's scope and domain policy without checking
    /// duplicate visits (`goodfetch_frontier::VisitedStore::rewrite`, ADR 0104).
    fn rewrite(&self, hop: ChainHop) -> HopAnswer<'_>;

    /// Records `hop`'s URL, its chain's final one, under its key as
    /// visited, as the Frontier does (`goodfetch_frontier::VisitedStore::admit_reached`):
    /// `Duplicate` when another request holds the key by now, else
    /// `Follow`.
    fn reached(&self, hop: ChainHop) -> HopAnswer<'_>;

    /// Releases the crawl request's lead Permit (`Ending::Done`) on hop 0
    /// redirect before admitting hop 1, keeping the request's lease intact
    /// (ADR 0118; #4851).
    fn release_lead_permit<'a>(
        &'a self,
        _crawl_request: &'a str,
        _domain_key: &'a str,
    ) -> Gating<'a, ()> {
        Box::pin(std::future::ready(()))
    }
}

/// What every attempt of a Run hands over alike with its pages: the Run,
/// its settings as its navigation gate reads them, the Politeness it
/// shares and the files it fetched once. Built once as the Run's crawl
/// starts, never per attempt (ADR 0138), and shared by each attempt's
/// [`HandOver`].
pub struct RunHandOver {
    /// The Run.
    pub run: Arc<BrowserRun>,
    /// How the Run keys its requests' domains.
    pub keys: DomainKeys,
    /// The Politeness the Run shares, once it opened; none while the Run's
    /// Politeness paces nothing, which consults no store (ADR 0138).
    pub politeness: Option<Politeness>,
    /// The Crawl-delays the Run records in the Politeness it shares, once
    /// it opened, whatever the Run's own pacing: a robots.txt's Crawl-delay
    /// is recorded there for every run sharing it (ADR 0086), once a Run
    /// while it asks the same (#1899).
    pub crawl_delays: Option<goodfetch_frontier::CrawlDelays>,
    /// `politeness.domain.delay`.
    pub domain_delay: Duration,
    /// `politeness.domain.adaptive_delay`: on, each hop's latency is
    /// recorded for its domain key, for every sharing run.
    pub adaptive_delay: bool,
    /// `politeness.domain.concurrency`: when `Some(1)` on a Run's own
    /// in-memory Politeness, no other request can overtake a reserved send.
    pub domain_concurrency: Option<u64>,
    /// The Run's delay between starts and its rate: the crawl request's
    /// own send waits for its delay after its domain's last send and for
    /// a token of its domain's sends, every sharing run's together.
    pub pace: goodfetch_frontier::Pace,
    /// What the site's preferences say of each request, the crawl
    /// request's own document, its redirect hops and its handler's pages
    /// alike, and the AI-use signal files the Run fetched for them.
    pub site_preferences: SitePreferences,
    /// Where the Run reads robots.txt: the copy its user's runs share
    /// once its crawl shared it, its own until then.
    pub robots_txt: RobotsTxtCopies,
    /// The Run's domain policy, which judges each redirect hop's address.
    pub egress: Arc<Policy>,
    /// How each redirect hop is checked against the visited set, and each
    /// redirected chain's final URL recorded in it: through the actor that
    /// owns the crawl's Run state (ADR 0142).
    pub hops: Arc<dyn HopChecks>,
    /// The address check of the Run's HTTP tier, which judges each
    /// redirect hop's URL and the addresses its name resolves to before
    /// its robots.txt is read; `None` without the tier, the URL alone then
    /// judged.
    pub addresses: Option<AddressCheck>,
    /// Redirect and refresh-following settings compiled once at crawl start
    /// (ADRs 0118 and 0138).
    pub following: Following,
    /// The Run's atomic counter of bytes waiting for analysis (spec #2194).
    pub pending_bytes: PendingBytes,
}

/// Crawl-level stop reason recorded when the browser tier's navigation gate
/// refuses a crawl request's own document fetch (ADRs 0104 and 0118). Clones
/// share the cell; the first recorded stop wins until taken.
#[derive(Clone, Debug, Default)]
pub(crate) struct BrowserStop(Arc<crate::sync::Mutex<Option<Stop>>>);

impl BrowserStop {
    /// Records `stop` if none is already recorded.
    pub(crate) fn record(&self, stop: Stop) {
        self.0.lock().get_or_insert(stop);
    }

    /// Takes the recorded stop reason, if any.
    #[must_use]
    pub(crate) fn take(&self) -> Option<Stop> {
        self.0.lock().take()
    }
}

/// One redirect or refresh hop proposed by [`Gate::judge_redirect`] or
/// `BrowserReader::follow_refresh`, held until [`Gate::admit`] accepts it
/// (or refuses it as [`SkipReason::Duplicate`], ADR 0120).
#[derive(Debug)]
pub(crate) struct PendingHop {
    redirected: Redirected,
    next_method: http::Method,
    next_body: Option<Bytes>,
}

#[derive(Debug, Default)]
struct BrowserChainState {
    first_url: String,
    current_method: http::Method,
    current_body: Option<Bytes>,
    pending: Option<PendingHop>,
    redirects: Vec<Redirected>,
}

/// Redirect chain state shared across the interception callbacks of one
/// browser crawl navigation (ADR 0118).
#[derive(Clone, Debug, Default)]
pub(crate) struct BrowserChain(Arc<crate::sync::Mutex<BrowserChainState>>);

impl BrowserChain {
    /// Resets the chain for a new browser navigation starting at `first_url`
    /// with `method` and `body`.
    pub(crate) fn start(&self, first_url: &str, method: &HttpMethod, body: Option<Bytes>) {
        let mut state = self.0.lock();
        first_url.clone_into(&mut state.first_url);
        state.current_method =
            http::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(http::Method::GET);
        state.current_body = body;
        state.pending = None;
        state.redirects.clear();
    }

    /// Checks whether `max` redirects have already been followed, without
    /// recording a new hop yet.
    ///
    /// # Errors
    ///
    /// `too_many_redirects` carrying `RedirectLimit::Setting` for
    /// `fetch.redirect.max` when `max` redirects were already followed.
    pub(crate) fn check_limit(&self, from: &Url, max: u32) -> Result<(), CallError> {
        let state = self.0.lock();
        if state.redirects.len() >= usize::try_from(max).unwrap_or(usize::MAX) {
            let hops: Vec<String> = state
                .redirects
                .iter()
                .map(|hop| hop.to.to_string())
                .collect();
            let first = if state.first_url.is_empty() {
                from.as_str()
            } else {
                state.first_url.as_str()
            };
            return Err(chain::too_many_redirects(first, hops, max));
        }
        Ok(())
    }

    /// The request body currently carried by the chain's active hop, if any.
    pub(crate) fn current_body(&self) -> Option<Bytes> {
        self.0.lock().current_body.clone()
    }

    /// Stages a redirect hop whose `Retry-After` and limit checks passed,
    /// awaiting [`Gate::admit`] before it enters [`Self::redirects`].
    pub(crate) fn stage_hop(
        &self,
        redirected: Redirected,
        next_method: http::Method,
        next_body: Option<Bytes>,
    ) {
        self.0.lock().pending = Some(PendingHop {
            redirected,
            next_method,
            next_body,
        });
    }

    /// Stages a refresh-stub hop from `from` to `to`, turning the next hop
    /// into a body-less `GET` (ADR 0118).
    pub(crate) fn stage_refresh(&self, from: Url, to: Url, status: u16) {
        let mut state = self.0.lock();
        let redirected = Redirected {
            from,
            to,
            method: state.current_method.clone(),
            body: state.current_body.clone(),
            status,
            refresh: true,
        };
        state.pending = Some(PendingHop {
            redirected,
            next_method: http::Method::GET,
            next_body: None,
        });
    }

    /// Takes the staged hop awaiting gate admission, if any.
    pub(crate) fn take_pending(&self) -> Option<PendingHop> {
        self.0.lock().pending.take()
    }

    /// Commits a staged hop after gate admission (or `Duplicate` refusal,
    /// ADR 0120), advancing the chain's current method and body.
    pub(crate) fn commit_pending(&self, pending: PendingHop) {
        let mut state = self.0.lock();
        state.redirects.push(pending.redirected);
        state.current_method = pending.next_method;
        state.current_body = pending.next_body;
    }

    /// Populates the chain from an opened navigation's observed
    /// [`ResponseRedirect`](goodfetch_protocol::page::ResponseRedirect) hops
    /// when interception did not record them directly (for instance on
    /// unintercepted CDP or scripted navigations).
    pub(crate) fn record_observed_chain(
        &self,
        hops: &[goodfetch_protocol::page::ResponseRedirect],
        final_url: &str,
    ) {
        let mut state = self.0.lock();
        if !state.redirects.is_empty() || hops.is_empty() {
            return;
        }
        for (idx, hop) in hops.iter().enumerate() {
            let next_str = hops
                .get(idx + 1)
                .map_or(final_url, |next| next.url.as_str());
            let (Ok(from), Ok(to)) = (Url::parse(&hop.url), Url::parse(next_str)) else {
                continue;
            };
            let method = state.current_method.clone();
            let body = state.current_body.clone();
            let turns_get = hop.refresh
                || matches!(hop.status, 303)
                || (matches!(hop.status, 301 | 302) && method == http::Method::POST);
            state.redirects.push(Redirected {
                from,
                to,
                method,
                body,
                status: hop.status,
                refresh: hop.refresh,
            });
            if turns_get {
                state.current_method = http::Method::GET;
                state.current_body = None;
            }
        }
    }

    /// Snapshots the redirect hops followed during this navigation.
    #[must_use]
    pub(crate) fn redirects(&self) -> Arc<[Redirected]> {
        Arc::from(self.0.lock().redirects.as_slice())
    }

    /// Builds the final [`ChainHop`] for [`HopChecks::reached`] using the
    /// chain's post-redirect method and body when `final_url` parses as a URL.
    #[must_use]
    pub(crate) fn final_hop(&self, crawl_request: &str, final_url: &str) -> Option<ChainHop> {
        let url = Url::parse(final_url).ok()?;
        let state = self.0.lock();
        let method =
            HttpMethod::parse(state.current_method.as_str()).unwrap_or_else(|_| HttpMethod::get());
        Some(ChainHop {
            crawl_request: crawl_request.to_owned(),
            url,
            method,
            body: state.current_body.clone(),
        })
    }
}

/// The HTTP admission the Resource governor gave an attempt (ADR 0040),
/// which its crawl request's own document is fetched under and which is
/// given back once that fetch ended, so a page being analysed holds no
/// place among the requests in flight (ADRs 0004 and 0138). Its clones
/// share it: the first [`FetchAdmission::give_back`] gives it back, and
/// the attempt's ending gives back one its fetch never reached.
#[derive(Clone, Debug, Default)]
pub struct FetchAdmission(Arc<AdmissionCell>);

type AdmissionCell = crate::sync::Mutex<Option<HttpAdmission>>;

impl FetchAdmission {
    /// One holding `admission` until it is given back.
    pub fn holding(admission: HttpAdmission) -> Self {
        Self(Arc::new(AdmissionCell::new(Some(admission))))
    }

    /// Gives the admission back, if no clone did yet, returning whether a live
    /// admission was released.
    pub fn give_back(&self) -> bool {
        let admission = self.0.lock().take();
        let released = admission.is_some();
        drop(admission);
        released
    }

    /// Holds `admission` in place of any prior one, as when a redirect or
    /// refresh hop takes a fresh HTTP admission after the previous hop gave
    /// its own back before analysis (#3246).
    pub fn replace(&self, admission: HttpAdmission) {
        let previous = self.0.lock().replace(admission);
        drop(previous);
    }
}

/// The moment an attempt's crawl request is to be sent, which its Permit's
/// grant reserved on a Politeness held in memory (#2171): the request's
/// first send waits until then and notes its true instant without waiting;
/// any later send of the attempt asks the Politeness as on the file. Its
/// clones share it.
#[derive(Clone, Debug, Default)]
pub struct ReservedSend(Arc<ReservedCell>);

#[expect(
    clippy::disallowed_types,
    reason = "a reserved send is a value taken once in one step, never across an `.await` or under another lock, so there is no lock order to test under loom (ADR 0060)"
)]
type ReservedCell = std::sync::atomic::AtomicU64;

impl ReservedSend {
    /// The send reserved at `at`, none for `None`.
    pub fn at(at: Option<SystemTime>) -> Self {
        Self(Arc::new(ReservedCell::new(nanos(at))))
    }

    /// Reserves the send at `at`, none for `None`, in place of what it
    /// held: the Permit of a request whose before-request Hooks ran first
    /// is granted after its attempt began (#2905).
    pub fn reserve(&self, at: Option<SystemTime>) {
        self.0.store(nanos(at), Ordering::Release);
    }

    /// The reserved moment, taken once: `None` after the first take, or
    /// when none was reserved.
    fn take(&self) -> Option<SystemTime> {
        match self.0.swap(0, Ordering::AcqRel) {
            0 => None,
            nanos => Some(SystemTime::UNIX_EPOCH + Duration::from_nanos(nanos)),
        }
    }
}

/// `at` as the nanoseconds since the epoch a reserved send holds, `0` for
/// none.
fn nanos(at: Option<SystemTime>) -> u64 {
    at.and_then(|at| at.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |since| {
            u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
        })
}

impl HandOver {
    /// Constructs a [`HandOver`] from immutable caller-supplied attempt
    /// inputs, initializing all fetch-tier-private coordination state cleanly.
    #[must_use]
    pub fn new(inputs: HandOverInputs) -> Self {
        Self {
            of_run: inputs.of_run,
            crawl_request: inputs.crawl_request,
            lease_epoch: inputs.lease_epoch,
            domain_key: inputs.domain_key,
            second_copies: inputs.second_copies,
            lease: inputs.lease,
            fetch_admission: inputs.fetch_admission,
            reserved_send: inputs.reserved_send,
            page_check: inputs.page_check,
            extractor: inputs.extractor,
            encoding: inputs.encoding,
            content_types: inputs.content_types,
            handle_statuses: inputs.handle_statuses,
            untouched: inputs.untouched,
            kept_config: inputs.kept_config,
            warc: inputs.warc,
            site_files: inputs.site_files,
            conditional_revisit: inputs.conditional_revisit,
            label_settings: inputs.label_settings,
            attempt_bytes: inputs.attempt_bytes,
            capture: None,
            kept_responses: None,
            secret_headers: std::collections::BTreeMap::new(),
            browser_stop: BrowserStop::default(),
            browser_chain: BrowserChain::default(),
            navigation_cancelled: None,
        }
    }

    /// Whether this attempt carries any secret placeholder headers from its
    /// crawl request or `before_request` Hooks.
    #[must_use]
    pub fn has_secret_headers(&self) -> bool {
        !self.secret_headers.is_empty()
    }

    /// Takes the crawl-level stop reason recorded by the browser navigation
    /// gate for this attempt, if any.
    #[must_use]
    pub fn take_browser_stop(&self) -> Option<Stop> {
        self.browser_stop.take()
    }

    /// Snapshots the redirect hops followed during this attempt's browser
    /// navigation.
    #[must_use]
    pub fn browser_redirects(&self) -> Arc<[Redirected]> {
        self.browser_chain.redirects()
    }

    /// Builds the final [`ChainHop`] for [`HopChecks::reached`] using the
    /// browser navigation's post-redirect method and body when `final_url`
    /// parses as a URL.
    #[must_use]
    pub fn browser_final_hop(&self, final_url: &str) -> Option<ChainHop> {
        self.browser_chain.final_hop(&self.crawl_request, final_url)
    }

    pub(crate) fn capture(&self) -> Option<&Capture> {
        self.capture.as_ref()
    }

    pub(crate) fn kept_responses(&self) -> Option<&crate::kept_responses::KeptResponses> {
        self.kept_responses.as_ref()
    }

    pub(crate) fn secret_headers(
        &self,
    ) -> &std::collections::BTreeMap<String, goodfetch_protocol::page::request::SecretHeader> {
        &self.secret_headers
    }

    pub(crate) fn record_browser_stop(&self, stop: Stop) {
        self.browser_stop.record(stop);
    }

    pub(crate) fn start_browser_chain(
        &self,
        first_url: &str,
        method: &HttpMethod,
        body: Option<Bytes>,
    ) {
        self.browser_chain.start(first_url, method, body);
    }

    pub(crate) fn record_observed_browser_chain(
        &self,
        hops: &[goodfetch_protocol::page::ResponseRedirect],
        final_url: &str,
    ) {
        self.browser_chain.record_observed_chain(hops, final_url);
    }

    pub(crate) fn check_browser_redirect_limit(
        &self,
        from: &Url,
        max: u32,
    ) -> Result<(), CallError> {
        self.browser_chain.check_limit(from, max)
    }

    pub(crate) fn stage_browser_refresh(&self, from: Url, to: Url, status: u16) {
        self.browser_chain.stage_refresh(from, to, status);
    }

    /// The attempt's Run.
    pub(crate) fn run(&self) -> &Arc<BrowserRun> {
        &self.of_run.run
    }

    /// The `(crawl_request_id, lease_epoch)` pair identifying this attempt.
    #[must_use]
    pub fn attempt(&self) -> PageAttempt {
        PageAttempt {
            crawl_request_id: self.crawl_request.clone(),
            lease_epoch: self.lease_epoch,
        }
    }

    /// A copy of this hand-over bound to a per-navigation cancellation flag
    /// and isolated per-navigation [`BrowserStop`] and [`BrowserChain`] cells
    /// (used by a tier race's browser branch so late document or interception
    /// callbacks from a cancelled loser neither charge bytes nor corrupt an
    /// escalating attempt's stop reason or redirect chain).
    #[must_use]
    pub fn with_navigation_cancelled(&self) -> (Self, NavigationCancel) {
        let flag = Arc::new(crate::sync::AtomicBool::new(false));
        let hand_over = Self {
            browser_stop: BrowserStop::default(),
            browser_chain: BrowserChain::default(),
            navigation_cancelled: Some(Arc::clone(&flag)),
            ..self.clone()
        };
        (hand_over, NavigationCancel(flag))
    }

    /// Whether this hand-over belongs to a cancelled race navigation.
    #[must_use]
    pub fn is_navigation_cancelled(&self) -> bool {
        self.navigation_cancelled
            .as_ref()
            .is_some_and(|flag| flag.load(crate::sync::Ordering::SeqCst))
    }

    /// A copy of this hand-over carrying `secret_headers` from the attempt's
    /// `before_request` Hooks (ADRs 0092 and 0104).
    #[must_use]
    pub fn with_secret_headers(
        &self,
        secret_headers: std::collections::BTreeMap<
            String,
            goodfetch_protocol::page::request::SecretHeader,
        >,
    ) -> Self {
        Self {
            secret_headers,
            ..self.clone()
        }
    }

    /// A copy of this hand-over with a fresh per-navigation [`KeptResponses`]
    /// collector built from [`HandOver::kept_config`] (ADR 0110).
    #[must_use]
    pub fn with_fresh_kept_responses(&self) -> Self {
        let kept_responses = self.kept_config.as_ref().map(|config| {
            crate::kept_responses::KeptResponses::new(
                self.crawl_request.clone(),
                config.clone(),
                Some(goodfetch_engine::run_trace::RequestLog::new(
                    &self.run().trace,
                )),
            )
        });
        Self {
            kept_responses,
            ..self.clone()
        }
    }

    /// Fetches `location`, a robots.txt or an AI-use signal file, with
    /// [`HandOver::site_files`]; unreachable without it.
    pub async fn site_file(&self, location: Url) -> robots_txt::Answer {
        match &self.site_files {
            Some(fetch) => fetch(self.of_run.run.identity.clone(), location).await,
            None => robots_txt::Answer::Unreachable(
                "the crawl has no transport to fetch robots.txt with".to_owned(),
            ),
        }
    }

    /// Waits until `until` on the Run's clock before a hop to `url` is
    /// sent, holding the attempt's lease through the wait.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future ends the wait; it holds nothing else.
    pub(crate) async fn wait_until(&self, url: &str, until: SystemTime) {
        if self.of_run.replaying() {
            return;
        }
        let _waiting =
            self.lease
                .permit_wait_for(url, BACKOFF, Some(POLITENESS_RETRY_AFTER_MAX.name));
        let clock = self.run().identity.clock();
        if let Ok(wait) = until.duration_since(clock.wall()) {
            clock.sleep(wait).await;
        }
    }

    /// Notes in the Run trace's request log a `Retry-After` of `value`
    /// that does not parse, which `url` answered its crawl request's
    /// fetch with, with `status` (ADR 0118); a note that cannot be written
    /// is logged.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before the note reaches the Run trace's writer
    /// loses the note; it holds nothing else.
    pub async fn unparsable_retry_after(&self, url: &str, status: u16, value: &str) {
        let run = self.run();
        let note = UnparsableRetryAfter {
            crawl_request_id: self.crawl_request.clone(),
            url: url.to_owned(),
            status,
            retry_after: value.to_owned(),
        };
        if let Err(error) = RequestLog::new(&run.trace)
            .note(RETRY_AFTER_UNPARSABLE, &note)
            .await
        {
            tracing::warn!(%error, run_id = %run.identity.id(), "a `Retry-After` that does not parse was not noted in the Run trace");
        }
    }

    /// This hand-over for a sample's browser run, whose page's JSON calls
    /// are captured into `capture` (ADR 0020).
    #[must_use]
    pub fn capturing(&self, capture: Capture) -> Self {
        Self {
            capture: Some(capture),
            ..self.clone()
        }
    }

    /// Records `hop`'s send as the last start of its domain key for every
    /// run sharing it (ADR 0086), when the Run's Politeness opened. The
    /// `lead` send, its crawl request's own, first waits for its delay
    /// after the key's last send and, in a rated run, for a token of the
    /// key's sends, renewing the lease meanwhile.
    ///
    /// # Errors
    ///
    /// [`Stop::Failed`] with `response_unavailable` when the send could not
    /// be recorded: the hop is then not sent (ADR 0086).
    pub(crate) async fn sending(&self, hop: &Hop, lead: bool) -> Result<(), Stop> {
        self.sent(hop.url.as_str(), lead)
            .await
            .map_err(Stop::failed)
    }

    /// Records the send of a request to `url` as the last start of its
    /// domain key for every run sharing it (ADR 0086), at the moment the
    /// Politeness file records it, when the Run's Politeness opened: the
    /// later of it and the start already recorded is kept. A `lead` send
    /// first waits for its delay after the key's last send and, in a rated
    /// run, for a token of the key's sends, renewing the lease meanwhile.
    /// On a Politeness held in memory (or a Delegated key), the attempt's
    /// first `lead` send instead waits for the moment its grant reserved
    /// with both taken and notes its true send without waiting on the store
    /// (#2171), escalating to a synchronous `settle_late_send` check only
    /// when a concurrent or shared request could have overtaken the
    /// reservation (material lateness past `pace.overtake_threshold()`, and
    /// never on `politeness.sharing: run` with `concurrency == 1`).
    ///
    /// # Errors
    ///
    /// `response_unavailable`, with no `status`, when the Politeness file's
    /// transaction failed, whatever its error, or the task that holds the
    /// Politeness stopped: the request's caller then
    /// sends nothing, so no request reaches a site with its start unrecorded
    /// and its delay unchecked (#2321).
    pub(crate) async fn sent(&self, url: &str, lead: bool) -> Result<(), CallError> {
        let of_run = &self.of_run;
        let Some(politeness) = &of_run.politeness else {
            return Ok(());
        };
        let run = &of_run.run.identity;
        let key = of_run.keys.key(url);
        let late_reserved = if let Some(send_at) = lead.then(|| self.reserved_send.take()).flatten()
        {
            if let Ok(wait) = send_at.duration_since(run.clock().wall())
                && !wait.is_zero()
            {
                let _waiting = self.lease.permit_wait_for(
                    url,
                    DOMAIN_DELAY,
                    Some(POLITENESS_DOMAIN_DELAY.name),
                );
                run.clock().sleep(wait).await;
            }
            let can_be_overtaken =
                !(politeness.held_in_memory() && of_run.domain_concurrency == Some(1));
            let late = run
                .clock()
                .wall()
                .duration_since(send_at)
                .unwrap_or_default();
            if can_be_overtaken
                && of_run
                    .pace
                    .overtake_threshold()
                    .is_some_and(|threshold| late >= threshold)
            {
                Some(send_at)
            } else {
                return goodfetch_frontier::settled_at_send(politeness, &key, run.clock(), send_at)
                    .await
                    .map_err(|error| {
                        tracing::warn!(%error, run_id = %run.id(), "a request's start at its send was not recorded: it is not sent");
                        unrecorded(url, &error)
                    });
            }
        } else {
            None
        };
        let pace = lead.then_some(of_run.pace);
        loop {
            let attempt = match late_reserved {
                Some(send_at) => {
                    goodfetch_frontier::settle_late_send(
                        politeness,
                        &key,
                        run.clock(),
                        send_at,
                        of_run.pace,
                    )
                    .await
                }
                None => {
                    goodfetch_frontier::started_at_send(politeness, &key, run.clock(), pace).await
                }
            };
            match attempt {
                Ok(Some(until)) => {
                    let _waiting = self.lease.permit_wait_for(
                        url,
                        DOMAIN_DELAY,
                        Some(POLITENESS_DOMAIN_DELAY.name),
                    );
                    if let Ok(wait) = until.duration_since(run.clock().wall()) {
                        run.clock().sleep(wait).await;
                    }
                }
                Ok(None) => return Ok(()),
                Err(error) => {
                    tracing::warn!(%error, run_id = %run.id(), "a request's start at its send was not recorded: it is not sent");
                    return Err(unrecorded(url, &error));
                }
            }
        }
    }
}

/// `response_unavailable` for the request to `url`, held unsent because its
/// start could not be recorded for its domain's Politeness: `error`.
fn unrecorded(url: &str, error: &PolitenessError) -> CallError {
    CallError::new(
        &RESPONSE_UNAVAILABLE,
        format!(
            "The request to {url} was not sent: its start could not be recorded for its domain's Politeness ({error}), so its delay could not be kept."
        ),
        &json!({ "url": url, "status": null, "fix": UNRECORDED_FIX }),
    )
}

/// What `response_unavailable` advises for a request held unsent.
const UNRECORDED_FIX: &str = "On a Politeness file, free space on the storage it is on, or repair it; `run.retry_failed` then admits the request again.";

impl RunHandOver {
    /// Whether this Run replays a Response recording (ADR 0105).
    pub fn replaying(&self) -> bool {
        self.run
            .engine
            .recordings()
            .is_replaying(self.run.identity.id())
    }

    /// Judges `url` by the Run's egress policy as its HTTP tier's
    /// connection to it would be judged: the URL, then the addresses its
    /// name resolves to (ADR 0017), the URL alone without the tier.
    ///
    /// # Errors
    ///
    /// The policy's refusal, whose `egress_refused` names the URL.
    pub(crate) async fn address_check(&self, url: &Url) -> Result<(), Refused> {
        if self.replaying() {
            return Ok(());
        }
        match &self.addresses {
            Some(addresses) => addresses.check(url).await,
            None => judged(url, &self.egress),
        }
    }

    /// Records `hop`'s `latency` for its domain key, for every run sharing
    /// it, while the Run's adaptive delay is on.
    pub(crate) async fn answered(&self, hop: &Hop, latency: Duration) {
        self.answered_url(hop.url.as_str(), latency).await;
    }

    /// Records the `latency` of a response from `url` for its domain key, for
    /// every run sharing it, while the Run's adaptive delay is on (#1621).
    pub(crate) async fn answered_url(&self, url: &str, latency: Duration) {
        let Some(politeness) = self.politeness.as_ref().filter(|_| self.adaptive_delay) else {
            return;
        };
        let key = self.keys.key(url);
        if let Err(error) = goodfetch_frontier::latency_measured(politeness, &key, latency).await {
            tracing::warn!(%error, run_id = %self.run.identity.id(), "a response's latency was not recorded for its domain");
        }
    }

    /// Records `reading`'s Crawl-delay for `key` in the shared Politeness
    /// while `site_preferences.respect_robots_txt` is on (ADR 0086).
    pub async fn record_crawl_delay(&self, key: &str, reading: Option<&Reading>) {
        if let (Some(reading), Some(crawl_delays)) = (reading, &self.crawl_delays)
            && self.site_preferences.respects_robots_txt()
            && let Err(error) = crawl_delays
                .read(
                    key,
                    reading.location().as_str(),
                    reading.shared_copy(),
                    self.site_preferences.crawl_delay_asked(reading),
                )
                .await
        {
            tracing::warn!(%error, run_id = %self.run.identity.id(), "a host's Crawl-delay was not recorded for its domain");
        }
    }
}

/// The navigation gate of the pages one attempt handed over.
pub(crate) struct Gate(Arc<HandOver>);

impl Gate {
    pub(crate) fn new(hand_over: Arc<HandOver>) -> Self {
        Self(hand_over)
    }
}

impl fmt::Debug for Gate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Gate")
            .field("run", self.0.run().identity.id())
            .field("domain_key", &self.0.domain_key)
            .finish_non_exhaustive()
    }
}

/// The navigation gate of the pages browser-fetch sends a crawl request's
/// hops from: it admits each at once, since the redirect chain already
/// took each hop through [`ChainGate`] (ADR 0118).
#[derive(Debug)]
pub(crate) struct Admitted;

impl NavigationGate for Admitted {
    fn admit<'a>(&'a self, _navigation: &'a Navigation) -> Admission<'a> {
        Box::pin(async { Ok(Permit::unlimited()) })
    }

    /// Hears nothing: [`ChainGate::sending`] recorded the hop's send.
    fn sending<'a>(&'a self, _url: &'a str) -> Sending<'a> {
        Box::pin(async {})
    }

    fn judge_document<'a>(&'a self, _response: &'a DocumentResponse<'a>) -> DocumentJudgment<'a> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn reads_document_body(&self) -> bool {
        false
    }
}

/// The lease check of the pages one attempt handed over: the attempt's.
pub(crate) struct Lease(Arc<HandOver>);

impl Lease {
    pub(crate) fn new(hand_over: Arc<HandOver>) -> Self {
        Self(hand_over)
    }
}

impl fmt::Debug for Lease {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.lease.fmt(formatter)
    }
}

impl LeaseCheck for Lease {
    fn check(&self) -> Result<(), LeaseEnded> {
        self.0.lease.check()
    }

    fn withheld(&self, ended: LeaseEnded, method: &str) -> CallError {
        self.0.lease.withheld(ended, method)
    }

    fn permit_wait(&self, url: &str) -> PermitWait {
        self.0.lease.permit_wait(url)
    }

    fn permit_wait_for(
        &self,
        url: &str,
        reason: &'static str,
        setting_key: Option<&'static str>,
    ) -> PermitWait {
        self.0.lease.permit_wait_for(url, reason, setting_key)
    }

    fn pause_wait(&self) -> PermitWait {
        self.0.lease.pause_wait()
    }

    fn admission_wait(&self, kind: goodfetch_protocol::governor::WorkKind) -> PermitWait {
        self.0.lease.admission_wait(kind)
    }

    fn enclosing(&self) -> Option<Enclosing> {
        self.0.lease.enclosing()
    }

    fn effect_attempt(&self) -> Option<EffectAttempt> {
        self.0.lease.effect_attempt()
    }
}

/// A lease check for a page opening whose `(crawl_request_id, lease_epoch)`
/// names no live attempt: fails closed with `attempt_ended` so a stale or
/// ended handler attempt can never open an ungated page.
#[derive(Debug)]
pub(crate) struct EndedLease {
    crawl_request_id: String,
    lease_epoch: u64,
}

impl EndedLease {
    pub(crate) fn new(attempt: &PageAttempt) -> Self {
        Self {
            crawl_request_id: attempt.crawl_request_id.clone(),
            lease_epoch: attempt.lease_epoch,
        }
    }
}

impl LeaseCheck for EndedLease {
    fn check(&self) -> Result<(), LeaseEnded> {
        Err(LeaseEnded::Released)
    }

    fn withheld(&self, ended: LeaseEnded, method: &str) -> CallError {
        let reason = match ended {
            LeaseEnded::Lost => "lease_lost",
            LeaseEnded::Released => "released",
        };
        CallError::new(
            &ATTEMPT_ENDED,
            format!(
                "the attempt `{}` (epoch {}) already ended ({ended}), so it sent nothing more (`{method}` withheld)",
                self.crawl_request_id, self.lease_epoch
            ),
            &json!({
                "crawl_request_id": self.crawl_request_id,
                "lease_epoch": self.lease_epoch,
                "reason": reason,
            }),
        )
    }
}

impl NavigationGate for Gate {
    fn reserve_for_lend(&self, session: SessionId) -> Gating<'_, Option<LendCommit>> {
        self.0
            .of_run
            .hops
            .reserve_for_lend(session, Arc::clone(&self.0.lease))
    }

    fn admit<'a>(&'a self, navigation: &'a Navigation) -> Admission<'a> {
        Box::pin(async move {
            let pending = (navigation.kind == NavigationKind::OwnRedirect)
                .then(|| self.0.browser_chain.take_pending())
                .flatten();
            match Url::parse(&navigation.url) {
                Ok(url) if matches!(url.scheme(), "http" | "https") => {
                    if navigation.kind == NavigationKind::RouteRewrite {
                        self.check_hop(&url, &navigation.method, None, true)
                            .await
                            .map_err(|(refusal, _)| refusal)?;
                    } else if navigation.kind == NavigationKind::OwnRedirect {
                        let body = pending.as_ref().and_then(|hop| hop.next_body.clone());
                        if let Err((refusal, duplicate)) =
                            self.check_hop(&url, &navigation.method, body, false).await
                        {
                            // A redirect that reaches a key already admitted for
                            // another request still counts as evidence (ADR 0120).
                            if duplicate && let Some(hop) = pending {
                                self.0.browser_chain.commit_pending(hop);
                            }
                            return Err(refusal);
                        }
                    }
                    if let Err(refused) = self.0.of_run.address_check(&url).await {
                        self.0.browser_stop.record(Stop::Skipped(Skip {
                            reason: SkipReason::DomainPolicy,
                            message: format!(
                                "A navigation to `{url}` is refused by the Run's egress policy: {refused}."
                            ),
                        }));
                        return Err(Refusal::Egress(refused));
                    }
                    let own_document = navigation.kind == NavigationKind::OwnDocument;
                    match self.admitted_for(&url, own_document).await {
                        Ok(permit) => {
                            if own_document
                                && self.0.of_run.keys.key(url.as_str()) == self.0.domain_key
                                && let Err(error) = self.0.sent(url.as_str(), true).await
                            {
                                let message = error.message().to_owned();
                                self.0.browser_stop.record(Stop::failed(error));
                                return Err(Refusal::Aborted { message });
                            }
                            if let Some(hop) = pending {
                                self.0.browser_chain.commit_pending(hop);
                            }
                            Ok(permit)
                        }
                        Err(not_allowed) => {
                            self.record_site_preference_stop(&url, &not_allowed);
                            Err(refusal(not_allowed))
                        }
                    }
                }
                _ => Ok(Permit::unlimited()),
            }
        })
    }

    /// Records the request's send as the last start of its domain key for
    /// every run sharing it, when later than the start its admission took:
    /// the browser sends it once the page sent it on, and a Session's first
    /// request through its egress relay only after the relay's `407`, so
    /// the next request would otherwise reach the site that much closer
    /// than the delay (ADR 0086).
    ///
    /// The browser sent the request before the page heard of it, so a send
    /// that cannot be recorded is only warned of here: nothing is left to
    /// hold back.
    fn sending<'a>(&'a self, url: &'a str) -> Sending<'a> {
        Box::pin(async move {
            if Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https")) {
                // Warned of where it failed.
                let _ = self.0.sent(url, false).await;
            }
        })
    }

    /// Records the response's send-to-answer `latency` for its domain key, for
    /// every run sharing it, while `politeness.domain.adaptive_delay` is on
    /// (#1621).
    fn answered<'a>(&'a self, url: &'a str, latency: Duration) -> Answered<'a> {
        Box::pin(async move {
            if Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https")) {
                self.0.of_run.answered_url(url, latency).await;
            }
        })
    }

    /// Refuses with `use_signals` a document whose response's AI-use
    /// signals refuse the Run's Purpose, while the Run honours them
    /// (ADRs 0016, 0045, 0086 and 0093): its headers, its markup, and the
    /// RSL license either names, fetched once for the Run.
    fn judge_document<'a>(&'a self, response: &'a DocumentResponse<'a>) -> DocumentJudgment<'a> {
        Box::pin(async move {
            let of_run = &self.0.of_run;
            if !of_run.site_preferences.honours_use_signals() {
                return Ok(());
            }
            let signals = UseSignals::of_pairs(response.headers);
            let signals = match Url::parse(response.url) {
                Ok(url) => {
                    // The markup's signals are ASCII: a document in another
                    // encoding reads the same for them.
                    let html = String::from_utf8_lossy(response.body).into_owned();
                    let readers = Arc::clone(&self.0.untouched);
                    let run = &self.0.run().identity;
                    let counted = run.metrics().counted_work();
                    let work = counted.clone();
                    run.owner()
                        .handler_analysis(counted, move || {
                            readers.markup_use_signals(signals, &html, &url, &work)
                        })
                        .await
                }
                Err(_) => signals,
            };
            of_run
                .site_preferences
                .document_judged(
                    response.url,
                    &signals,
                    Some(&of_run.robots_txt),
                    |location| self.0.site_file(location),
                )
                .await
                .map_err(|not_allowed| {
                    if let Ok(url) = Url::parse(response.url) {
                        self.record_site_preference_stop(&url, &not_allowed);
                    }
                    refusal(not_allowed)
                })
        })
    }

    /// Only while the Run honours AI-use signals, whose `<meta>` it reads.
    fn reads_document_body(&self) -> bool {
        self.0.of_run.site_preferences.honours_use_signals()
    }

    /// Judges a 3xx response on the crawl request's own browser navigation
    /// (ADR 0118): enforces `crawl.handle_statuses`, unfollowed 3xx
    /// (`response_not_ok`), `fetch.redirect.max`, and 3xx `Retry-After`.
    fn judge_redirect<'a>(&'a self, response: &'a RedirectResponse<'a>) -> RedirectJudgment<'a> {
        Box::pin(async move {
            let following = &self.0.of_run.following;
            if self.0.handle_statuses.contains(&response.status) {
                return RedirectAction::Handle;
            }
            let Ok(url) = Url::parse(response.url) else {
                return RedirectAction::Follow;
            };
            let method =
                http::Method::from_bytes(response.method.as_bytes()).unwrap_or(http::Method::GET);
            let location = response
                .headers
                .iter()
                .find(|(name, _)| name == "location")
                .map(|(_, value)| value.as_str());
            let hop = Hop {
                url: url.clone(),
                method: method.clone(),
                headers: Headers::new(),
                body: self.0.browser_chain.current_body(),
                read: true,
            };
            let next = match chain::next_redirect(&hop, response.status, location) {
                Next::Follow(next) => next,
                Next::Answer => return RedirectAction::Handle,
                Next::NotOk(reason) => {
                    let error = chain::not_ok_error(response.url, response.status, &reason);
                    let message = error.message().to_owned();
                    self.0.browser_stop.record(Stop::failed(error));
                    return RedirectAction::Abort(message);
                }
            };
            if let Err(error) = self.0.browser_chain.check_limit(&url, following.max) {
                let message = error.message().to_owned();
                self.0.browser_stop.record(Stop::failed(error));
                return RedirectAction::Abort(message);
            }
            let retry_after_header = response
                .headers
                .iter()
                .find(|(name, _)| name == "retry-after")
                .map(|(_, value)| value.as_str());
            let date_header = response
                .headers
                .iter()
                .find(|(name, _)| name == "date")
                .map(|(_, value)| value.as_str());
            let clock = self.0.run().identity.clock();
            match chain::retry_after_of(
                response.url,
                response.status,
                retry_after_header,
                date_header,
                following,
                &clock,
            ) {
                Ok(chain::Asked::Nothing) => {}
                Ok(chain::Asked::Unparsable(value)) => {
                    self.0
                        .unparsable_retry_after(response.url, response.status, value)
                        .await;
                }
                Ok(chain::Asked::Until(until)) => {
                    self.0.wait_until(next.url.as_str(), until).await;
                }
                Err(stop) => {
                    let message = format!(
                        "{} answered a {} whose `Retry-After` is past `politeness.retry_after.max`.",
                        response.url, response.status
                    );
                    self.0.browser_stop.record(stop);
                    return RedirectAction::Abort(message);
                }
            }
            self.0.browser_chain.stage_hop(
                Redirected {
                    from: url,
                    to: next.url,
                    method: hop.method,
                    body: hop.body,
                    status: response.status,
                    refresh: false,
                },
                next.method,
                next.body,
            );
            RedirectAction::Follow
        })
    }
}

impl Gate {
    /// Checks a redirect hop or route rewrite of a crawl request's own browser
    /// navigation against scope, domain policy, and (for redirects) duplicate
    /// visits via [`HopChecks`] (ADRs 0104, 0118, 0120 and 0142;
    /// `F3.hop_round_trips` <= 1 per hop). Returns `Err((refusal, is_duplicate))`.
    async fn check_hop(
        &self,
        url: &Url,
        method: &str,
        body: Option<Bytes>,
        rewrite: bool,
    ) -> Result<(), (Refusal, bool)> {
        let hop = ChainHop {
            crawl_request: self.0.crawl_request.clone(),
            url: url.clone(),
            method: HttpMethod::parse(method).unwrap_or_else(|_| HttpMethod::get()),
            body,
        };
        let run = &self.0.run().identity;
        let judged = if rewrite {
            self.0.of_run.hops.rewrite(hop).await
        } else {
            self.0.of_run.hops.check(hop).await
        }
        .unwrap_or_else(|error| {
            tracing::warn!(%error, run_id = %run.id(), "a browser navigation hop was not checked by the Frontier");
            goodfetch_frontier::Hop::Follow
        });
        let label = if rewrite { "route rewrite" } else { "redirect" };
        let skipped = match judged {
            goodfetch_frontier::Hop::OutOfScope => Some((
                SkipReason::OutOfScope,
                format!("A {label} to `{url}` leaves the crawl's scope."),
            )),
            goodfetch_frontier::Hop::DomainPolicy => Some((
                SkipReason::DomainPolicy,
                format!("A {label} to `{url}` goes to a host the Run's domain policy refuses."),
            )),
            goodfetch_frontier::Hop::Duplicate if !rewrite => Some((
                SkipReason::Duplicate,
                format!("A {label} to `{url}` reaches a URL already admitted for another request."),
            )),
            goodfetch_frontier::Hop::Follow | goodfetch_frontier::Hop::Duplicate => None,
        };
        if let Some((reason, message)) = skipped {
            let duplicate = reason == SkipReason::Duplicate;
            self.0.browser_stop.record(Stop::Skipped(Skip {
                reason,
                message: message.clone(),
            }));
            return Err((Refusal::Aborted { message }, duplicate));
        }
        Ok(())
    }

    fn record_site_preference_stop(&self, url: &Url, not_allowed: &site_preferences::NotAllowed) {
        match not_allowed {
            site_preferences::NotAllowed::Refused(refused)
                if refused.by == RefusedBy::UnreachableRobotsTxt =>
            {
                self.0.browser_stop.record(Stop::RobotsTxtUnreachable {
                    message: refused.message.clone(),
                    on_own_domain: self.0.of_run.keys.key(url.as_str()) == self.0.domain_key,
                });
            }
            site_preferences::NotAllowed::Refused(refused) => {
                self.0.browser_stop.record(Stop::Skipped(Skip {
                    reason: refused.by.skip_reason(),
                    message: refused.message.clone(),
                }));
            }
            site_preferences::NotAllowed::PastALimit(limit) => {
                self.0.browser_stop.record(Stop::failed(limit.error()));
            }
            site_preferences::NotAllowed::Withheld(error) => {
                self.0.browser_stop.record(Stop::failed(error.0.clone()));
            }
            site_preferences::NotAllowed::NotRecorded(missing) => {
                self.0
                    .browser_stop
                    .record(Stop::failed(missing.to_call_error()));
            }
        }
    }
}

/// A handler page's refusal by a site preference, an unreachable robots.txt
/// refusing it as robots.txt (RFC 9309 §2.3.1.4), or by a limit a file of the
/// preferences passed.
pub(crate) fn refusal(refused: impl Into<site_preferences::NotAllowed>) -> Refusal {
    match refused.into() {
        site_preferences::NotAllowed::Refused(refused) => Refusal::Preference {
            reason: refused.by.site_preference(),
            message: refused.message,
        },
        site_preferences::NotAllowed::PastALimit(limit) => Refusal::PastALimit(limit),
        site_preferences::NotAllowed::Withheld(error) => Refusal::Withheld(error),
        site_preferences::NotAllowed::NotRecorded(missing) => Refusal::NotRecorded(missing),
    }
}

impl Gate {
    /// Admits a request to `url`, or refuses it by the site's preferences
    /// ([`SitePreferences::judged`]).
    pub(crate) async fn admitted(&self, url: &Url) -> Result<Permit, site_preferences::NotAllowed> {
        self.admitted_inner(url, false, true).await
    }

    /// Admits a redirect hop after hop 0 released the crawl request's lead
    /// Permit, acquiring a fresh Permit even when redirecting onto the
    /// request's original domain key (ADR 0118; #4851).
    pub(crate) async fn admitted_redirect(
        &self,
        url: &Url,
    ) -> Result<Permit, site_preferences::NotAllowed> {
        self.admitted_inner(url, false, false).await
    }

    /// Admits a request to `url`, skipping a fresh own-key start/token when
    /// `own_document` is `true` because Frontier admission already took the
    /// crawl request's Permit and reserved its start (#1621).
    async fn admitted_for(
        &self,
        url: &Url,
        own_document: bool,
    ) -> Result<Permit, site_preferences::NotAllowed> {
        self.admitted_inner(url, own_document, true).await
    }

    async fn admitted_inner(
        &self,
        url: &Url,
        own_document: bool,
        holds_own_permit: bool,
    ) -> Result<Permit, site_preferences::NotAllowed> {
        let hand_over = &self.0.of_run;
        let run = &hand_over.run.identity;
        let preferences = &hand_over.site_preferences;
        let key = hand_over.keys.key(url.as_str());
        let own = holds_own_permit && key == self.0.domain_key;
        let replaying = hand_over.replaying();
        // Only another key's start runs from this last start: the attempt's
        // own key takes its start after the file's last one at once. Under
        // replay, no request reaches a site so no Politeness permit or wait
        // is taken (ADR 0105).
        let before = if own || replaying {
            None
        } else {
            self.last_start(&key).await
        };
        let permit = if own || replaying {
            Permit::unlimited()
        } else {
            self.beside(url.as_str(), &key).await
        };
        let reading = if preferences.reads_robots_txt(Request::Navigation) {
            self.robots_txt(url, &key).await
        } else {
            None
        };
        hand_over.record_crawl_delay(&key, reading.as_ref()).await;
        let allowed = preferences
            .judged(Request::Navigation, url, reading.as_ref(), |location| {
                self.0.site_file(location)
            })
            .await?;
        if !replaying {
            let crawl_delay = allowed.crawl_delay.unwrap_or_default();
            let start = if own_document && own {
                self.start_after_robots_txt(&key, reading.as_ref(), crawl_delay)
                    .await
            } else {
                self.start(&key, own, before, reading.as_ref(), crawl_delay)
                    .await
            };
            if let Some(wait) =
                start.and_then(|start| start.duration_since(run.clock().wall()).ok())
            {
                let (reason, setting_key) = if crawl_delay > hand_over.domain_delay {
                    (CRAWL_DELAY, Some(SITE_PREFERENCES_RESPECT_ROBOTS_TXT.name))
                } else {
                    (DOMAIN_DELAY, Some(POLITENESS_DOMAIN_DELAY.name))
                };
                let _waiting = self
                    .0
                    .lease
                    .permit_wait_for(url.as_str(), reason, setting_key);
                run.clock().sleep(wait).await;
            }
        }
        // Stamped before the request leaves, so their ways to the site take
        // no part in a gap here. A gap can still fall short of the delay by
        // how late the earlier request woke, since each start is taken before
        // its wait: under 1 ms measured, at 1999.16 ms for a 2 s delay.
        tracing::trace!(target: "goodfetch::navigation_gate", domain_key = %key, "a handler's request was admitted");
        Ok(permit)
    }

    /// The post-robots.txt start for a request of `key` whose admission already
    /// handled its own permit/rate (`OwnDocument` or another domain key whose
    /// `beside` Permit spaced it), or when no Politeness is open.
    async fn start_after_robots_txt(
        &self,
        key: &str,
        read: Option<&Reading>,
        crawl_delay: Duration,
    ) -> Option<SystemTime> {
        let hand_over = &self.0.of_run;
        let spacing = hand_over.domain_delay.max(crawl_delay);
        match read?
            .start_after(
                hand_over.politeness.as_ref(),
                &hand_over.run.identity,
                key,
                spacing,
            )
            .await
        {
            AfterRobotsTxt::At(start) => Some(start),
            AfterRobotsTxt::Kept => None,
        }
    }

    /// When a request of `key` admitted now starts, taken for every run
    /// sharing the domain at once, so that two handlers' requests never
    /// read the same last start and go together (ADR 0086): on the attempt's
    /// own key, paced by post-robots.txt spacing, delay, Crawl-delay,
    /// adaptive delay and rate in one Politeness step (`start_paced`, #1621);
    /// on another key, whose Permit its domain's rule already spaced, after
    /// any fresh robots.txt fetch ([`Reading::start_after`]) or the
    /// Crawl-delay after the start `before` it, advancing the send bucket
    /// when rated.
    async fn start(
        &self,
        key: &str,
        own: bool,
        before: Option<SystemTime>,
        read: Option<&Reading>,
        crawl_delay: Duration,
    ) -> Option<SystemTime> {
        let hand_over = &self.0.of_run;
        let run = &hand_over.run.identity;
        if own {
            let Some(politeness) = hand_over.politeness.as_ref() else {
                return self.start_after_robots_txt(key, read, crawl_delay).await;
            };
            let wall = run.clock().wall();
            let crawl = (!crawl_delay.is_zero()).then_some(crawl_delay);
            let robots_txt = read.map(|read| (read.location().as_str(), read.fetched()));
            return goodfetch_frontier::start_paced(
                politeness,
                key,
                wall,
                crawl,
                hand_over.pace,
                robots_txt,
            )
            .await
            .inspect_err(|error| {
                tracing::warn!(%error, run_id = %run.id(), "a handler's navigation start was not taken");
            })
            .ok()
            .or_else(|| {
                let spacing = hand_over.domain_delay.max(crawl_delay);
                (!spacing.is_zero())
                    .then(|| {
                        read.and_then(Reading::fetched)
                            .map(|fetched| fetched + spacing)
                    })
                    .flatten()
            });
        }
        if let Some(start) = self.start_after_robots_txt(key, read, crawl_delay).await {
            if hand_over.pace.is_rated()
                && let Some(politeness) = hand_over.politeness.as_ref()
                && let Err(error) =
                    goodfetch_frontier::started_again(politeness, key, start, Some(hand_over.pace))
                        .await
            {
                tracing::warn!(%error, run_id = %run.id(), "a handler's navigation start after robots.txt was not recorded");
            }
            return Some(start);
        }
        // No run shares the domain, and no last start is known: the request
        // goes once its robots.txt's spacing passed.
        let politeness = hand_over.politeness.as_ref()?;
        let wall = run.clock().wall();
        let start = before
            .map(|before| before + crawl_delay)
            .filter(|start| *start > wall);
        let pace = hand_over.pace.is_rated().then_some(hand_over.pace);
        if let Err(error) =
            goodfetch_frontier::started_again(politeness, key, start.unwrap_or(wall), pace).await
        {
            tracing::warn!(%error, run_id = %run.id(), "a handler's navigation start was not recorded");
        }
        start
    }

    /// When the last request of `key` started, by any sharing run.
    async fn last_start(&self, key: &str) -> Option<SystemTime> {
        let politeness = self.0.of_run.politeness.as_ref()?;
        goodfetch_frontier::last_start(politeness, key)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, run_id = %self.0.run().identity.id(), "a domain's last start could not be read");
                None
            })
    }

    /// A Permit of `key` beside the Run's own requests, once the domain
    /// has room, given back once released.
    async fn beside(&self, url: &str, key: &str) -> Permit {
        let run = &self.0.run().identity;
        let clock = run.clock();
        loop {
            let room = self.0.second_copies.take(key, clock.now()).await;
            let (reason, setting_key) = match &room {
                Room::Full => (DOMAIN_CONCURRENCY, Some(POLITENESS_DOMAIN_CONCURRENCY.name)),
                Room::Until(_) => (DOMAIN_DELAY, Some(POLITENESS_DOMAIN_DELAY.name)),
                Room::Taken(_) => (DOMAIN_CONCURRENCY, None),
            };
            match room_taken(room, clock.now()) {
                Ok(copy) => {
                    let (run, second_copies) = (run.clone(), self.0.second_copies.clone());
                    return Permit::new(move || {
                        run.spawn(async move { second_copies.give_back(copy).await });
                    });
                }
                Err(until) => {
                    let _waiting = self.0.lease.permit_wait_for(url, reason, setting_key);
                    clock.sleep_until(until).await;
                }
            }
        }
    }

    /// `url`'s robots.txt, read from the copy the Run shares
    /// ([`SitePreferences::read_robots_txt`]), its fetch, when this request
    /// made one, recorded as a start of `key` for every run sharing the
    /// domain from its response's arrival.
    async fn robots_txt(&self, url: &Url, key: &str) -> Option<Reading> {
        let hand_over = &self.0.of_run;
        let run = &hand_over.run.identity;
        let waiting = self.0.lease.permit_wait_for(
            url.as_str(),
            ROBOTS_TXT,
            Some(SITE_PREFERENCES_RESPECT_ROBOTS_TXT.name),
        );
        let reading = hand_over
            .site_preferences
            .read_robots_txt(
                &hand_over.robots_txt,
                &hand_over.run.trace,
                url,
                |location| self.0.site_file(location),
            )
            .await?;
        drop(waiting);
        if let (Some(at), Some(politeness)) = (reading.fetched(), &hand_over.politeness)
            && let Err(error) = goodfetch_frontier::started_again(politeness, key, at, None).await
        {
            tracing::warn!(%error, run_id = %run.id(), "a robots.txt fetch's start was not recorded");
        }
        Some(reading)
    }
}

/// The gate of a crawl request's redirect chain on a document tier: the
/// attempt's navigation gate, after the Frontier's checks of each hop.
pub(crate) struct ChainGate {
    pub(crate) hand_over: Arc<HandOver>,
}

impl ChainGate {
    /// What the Frontier says of `hop`: whether it leaves the scope, goes
    /// to a host the domain policy refuses or reaches a key admitted for
    /// another request. A run file that cannot answer leaves the hop to the
    /// navigation gate, and the transport's own judgment of it.
    async fn frontier(&self, hop: &Hop) -> goodfetch_frontier::Hop {
        let run = &self.hand_over.run().identity;
        self.hand_over
            .of_run
            .hops
            .check(chain_hop(&self.hand_over.crawl_request, hop))
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, run_id = %run.id(), "a redirect hop was not checked by the Frontier");
                goodfetch_frontier::Hop::Follow
            })
    }
}

/// What the Run state's actor is asked of `hop` of `crawl_request`.
fn chain_hop(crawl_request: &str, hop: &Hop) -> ChainHop {
    ChainHop {
        crawl_request: crawl_request.to_owned(),
        url: hop.url.clone(),
        method: HttpMethod::parse(hop.method.as_str()).unwrap_or_else(|_| HttpMethod::get()),
        body: hop.body.clone(),
    }
}

impl HopGate for ChainGate {
    fn admit<'a>(&'a self, hop: &'a Hop) -> Gating<'a, Result<Permit, Stop>> {
        Box::pin(async move {
            let skipped = |reason, message: String| Err(Stop::Skipped(Skip { reason, message }));
            match self.frontier(hop).await {
                goodfetch_frontier::Hop::OutOfScope => {
                    return skipped(
                        SkipReason::OutOfScope,
                        format!("A redirect to `{}` leaves the crawl's scope.", hop.url),
                    );
                }
                goodfetch_frontier::Hop::DomainPolicy => {
                    return skipped(
                        SkipReason::DomainPolicy,
                        format!(
                            "A redirect to `{}` goes to a host the Run's domain policy refuses.",
                            hop.url
                        ),
                    );
                }
                goodfetch_frontier::Hop::Duplicate => {
                    return skipped(
                        SkipReason::Duplicate,
                        format!(
                            "A redirect to `{}` reaches a page the crawl admitted for another request.",
                            hop.url
                        ),
                    );
                }
                goodfetch_frontier::Hop::Follow => {}
            }
            if let Err(refused) = self.hand_over.of_run.address_check(&hop.url).await {
                return skipped(
                    SkipReason::DomainPolicy,
                    format!(
                        "A redirect to `{}` is refused by the Run's egress policy: {refused}.",
                        hop.url
                    ),
                );
            }
            let _waiting = self.hand_over.lease.permit_wait(hop.url.as_str());
            match Gate::new(Arc::clone(&self.hand_over))
                .admitted_redirect(&hop.url)
                .await
            {
                Ok(permit) => Ok(permit),
                Err(site_preferences::NotAllowed::PastALimit(limit)) => {
                    Err(Stop::failed(limit.error()))
                }
                Err(site_preferences::NotAllowed::Withheld(error)) => Err(Stop::failed(error.0)),
                Err(site_preferences::NotAllowed::NotRecorded(missing)) => {
                    Err(Stop::failed(missing.to_call_error()))
                }
                // A crawl request retries a hop's unreachable robots.txt as
                // it retries its own (ADR 0086).
                Err(site_preferences::NotAllowed::Refused(refusal))
                    if refusal.by == RefusedBy::UnreachableRobotsTxt =>
                {
                    Err(Stop::RobotsTxtUnreachable {
                        message: refusal.message,
                        on_own_domain: self.hand_over.of_run.keys.key(hop.url.as_str())
                            == self.hand_over.domain_key,
                    })
                }
                Err(site_preferences::NotAllowed::Refused(refusal)) => {
                    skipped(refusal.by.skip_reason(), refusal.message)
                }
            }
        })
    }

    fn wait_until<'a>(&'a self, hop: &'a Hop, until: SystemTime) -> Gating<'a, ()> {
        Box::pin(self.hand_over.wait_until(hop.url.as_str(), until))
    }

    fn unparsable_retry_after<'a>(
        &'a self,
        hop: &'a Hop,
        status: u16,
        value: &'a str,
    ) -> Gating<'a, ()> {
        Box::pin(
            self.hand_over
                .unparsable_retry_after(hop.url.as_str(), status, value),
        )
    }

    /// Records the hop's send as the last start of its domain key for
    /// every run sharing it, when later than the start its admission took:
    /// what ran between them (robots.txt, the Frontier's checks, the
    /// hand-over) would otherwise bring the next request that much closer
    /// at the site than the delay (ADR 0086). It also moves the token the
    /// admission took from the domain's rate to the send, when later; the
    /// lead hop of a rated run first waits for a token of its domain's
    /// sends.
    fn sending<'a>(&'a self, hop: &'a Hop, lead: bool) -> Gating<'a, Result<(), Stop>> {
        Box::pin(self.hand_over.sending(hop, lead))
    }

    /// Records the hop's latency for its domain key, for every run sharing
    /// it, while the Run's adaptive delay is on (spec #582's Settings).
    fn answered<'a>(&'a self, hop: &'a Hop, latency: Duration) -> Gating<'a, ()> {
        Box::pin(self.hand_over.of_run.answered(hop, latency))
    }

    /// Records the chain's final URL under its key, unless another request
    /// was admitted for that key, or reached it, since the hop was checked:
    /// the request then ends `skipped` with `duplicate` (ADR 0120). A run
    /// file that cannot answer lets the chain end on its document.
    fn reached<'a>(&'a self, hop: &'a Hop) -> Gating<'a, Result<(), Stop>> {
        Box::pin(async move {
            let run = &self.hand_over.run().identity;
            let recorded = self
                .hand_over
                .of_run
                .hops
                .reached(chain_hop(&self.hand_over.crawl_request, hop))
                .await;
            match recorded {
                Ok(goodfetch_frontier::Hop::Duplicate) => Err(Stop::Skipped(Skip {
                    reason: SkipReason::Duplicate,
                    message: format!(
                        "A redirect to `{}` reaches a page the crawl reached for another request meanwhile.",
                        hop.url
                    ),
                })),
                Ok(_) => Ok(()),
                Err(error) => {
                    tracing::warn!(%error, run_id = %run.id(), "a redirect's final URL was not recorded");
                    Ok(())
                }
            }
        })
    }

    fn body_waiting(&self, bytes: u64) -> Option<PendingBytesGuard> {
        self.hand_over.attempt_bytes.body_waiting(bytes)
    }

    fn body_fetched(&self, bytes: u64) -> Option<PendingBytesGuard> {
        Some(self.hand_over.attempt_bytes.body_fetched(bytes))
    }

    fn release_fetch_admission(&self) {
        self.hand_over.fetch_admission.give_back();
    }

    fn acquire_fetch_admission<'a>(&'a self, hop: &'a Hop) -> Gating<'a, ()> {
        Box::pin(async move {
            let _waiting = self.hand_over.lease.permit_wait(hop.url.as_str());
            let permit = self
                .hand_over
                .run()
                .governor
                .share()
                .admit(WorkKind::Http)
                .await;
            self.hand_over.fetch_admission.replace(permit);
        })
    }

    fn release_lead_permit(&self) -> Gating<'_, ()> {
        Box::pin(async move {
            self.hand_over
                .of_run
                .hops
                .release_lead_permit(&self.hand_over.crawl_request, &self.hand_over.domain_key)
                .await;
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::egress::Policy;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::lease::{LeaseCheck, LeaseEnded, PermitWait};
    use goodfetch_engine::politeness::PolitenessOptions;
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::secrets::Keychain;
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_engine::tasks::BlockingPolicy;
    use goodfetch_engine::transport::{self, ConnectionReader, ConnectionWriter, Network};
    use goodfetch_engine::{
        CallContext, CallError, Channel, Composition, Contribution, Dependencies, Engine, Handler,
        Identity,
    };
    use goodfetch_frontier::{DomainKeys, Pace};
    use goodfetch_page::BrowserRun;
    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Product, Reach, Stability,
        schema_of,
    };
    use goodfetch_protocol::connection::{CALL_CANCELLED, ProductVersion};
    use goodfetch_protocol::run::RunId;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};

    use super::{
        ChainHop, FetchAdmission, HandOver, HandOverInputs, HopAnswer, HopChecks, Lease,
        ReservedSend, RunHandOver,
    };
    use crate::chain::Following;
    use crate::content_types::ContentTypes;
    use crate::site_preferences::{RobotsTxtCopies, SitePreferences};
    use crate::sync::{AtomicBool, AtomicU64, Ordering};
    use crate::untouched::{UntouchedDemand, UntouchedReaders};

    static VERIFY_GATE_LEASE: Operation = Operation {
        name: "test.verify_gate_lease",
        description: "Test-only gate::Lease::pause_wait delegation check",
        class: OperationClass::Read,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: true,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: PROTOCOL_VERSION,
    };

    struct PauseHold(Arc<AtomicBool>);

    impl Drop for PauseHold {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }

    #[derive(Debug)]
    struct RecordingLease {
        pause_calls: Arc<AtomicU64>,
        pause_active: Arc<AtomicBool>,
    }

    impl LeaseCheck for RecordingLease {
        fn check(&self) -> Result<(), LeaseEnded> {
            Ok(())
        }

        fn withheld(&self, ended: LeaseEnded, method: &str) -> CallError {
            CallError::new(&CALL_CANCELLED, format!("lease {ended}: `{method}`"), &())
        }

        fn pause_wait(&self) -> PermitWait {
            self.pause_calls.fetch_add(1, Ordering::SeqCst);
            self.pause_active.store(true, Ordering::SeqCst);
            PermitWait::holding(PauseHold(Arc::clone(&self.pause_active)))
        }
    }

    struct AllowHops;

    impl HopChecks for AllowHops {
        fn check(&self, _hop: ChainHop) -> HopAnswer<'_> {
            Box::pin(std::future::ready(Ok(goodfetch_frontier::Hop::Follow)))
        }

        fn rewrite(&self, _hop: ChainHop) -> HopAnswer<'_> {
            Box::pin(std::future::ready(Ok(goodfetch_frontier::Hop::Follow)))
        }

        fn reached(&self, _hop: ChainHop) -> HopAnswer<'_> {
            Box::pin(std::future::ready(Ok(goodfetch_frontier::Hop::Follow)))
        }
    }

    async fn send_rpc(
        writer: &mut ConnectionWriter,
        lines: &mut Lines<BufReader<ConnectionReader>>,
        msg: &Value,
    ) {
        let mut bytes = serde_json::to_vec(msg).unwrap();
        bytes.push(b'\n');
        writer.write_all(&bytes).await.unwrap();
        writer.flush().await.unwrap();
        let line = lines.next_line().await.unwrap().unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert!(reply.get("result").is_some(), "{reply}");
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture uses deterministic Entropy::seeded (ADR 0059)"
    )]
    fn test_dependencies(env: &goodfetch_test_support::TestEnv) -> Dependencies {
        Dependencies {
            environment: BTreeMap::new(),
            keychain: Keychain::absent(),
            home: Home::new(env.home().to_path_buf()),
            clock: Clock::system(),
            entropy: Entropy::seeded(1),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: PolitenessOptions::default(),
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test and tokio::spawn run an in-memory engine for the gate::Lease delegation test"
    )]
    #[tokio::test]
    async fn lease_pause_wait_delegates_to_inner_lease_and_holds_until_drop() {
        let pause_calls = Arc::new(AtomicU64::new(0));
        let pause_active = Arc::new(AtomicBool::new(false));
        let inner = Arc::new(RecordingLease {
            pause_calls: Arc::clone(&pause_calls),
            pause_active: Arc::clone(&pause_active),
        });

        let check_inner = Arc::clone(&inner);
        let check_calls = Arc::clone(&pause_calls);
        let check_active = Arc::clone(&pause_active);
        let verify = Contribution::new("test").with_handler(Handler::new(
            &VERIFY_GATE_LEASE,
            move |_params: Value, context: CallContext| {
                let inner = Arc::clone(&check_inner);
                let calls = Arc::clone(&check_calls);
                let active = Arc::clone(&check_active);
                async move {
                    let run_id = RunId::parse("gate-lease-pause-wait").unwrap();
                    let parts = context.runs().live(run_id).await.expect("live run");
                    let resolved =
                        resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
                    let admission = context
                        .runs()
                        .open_admission(
                            (&parts.state, Clock::system()),
                            &parts.entropy,
                            &parts.politeness,
                            &resolved,
                            false,
                        )
                        .await
                        .unwrap()
                        .unwrap();
                    let browser = BrowserRun::of(&parts, context.engine());
                    let of_run = Arc::new(RunHandOver {
                        run: browser,
                        keys: DomainKeys::default(),
                        politeness: None,
                        crawl_delays: None,
                        domain_delay: Duration::ZERO,
                        adaptive_delay: false,
                        domain_concurrency: None,
                        pace: Pace::default(),
                        site_preferences: SitePreferences::of(&resolved),
                        robots_txt: RobotsTxtCopies::of(&parts.identity, &parts.own_robots_txt),
                        egress: Arc::new(Policy::new(&["*"], &[] as &[&str]).unwrap()),
                        hops: Arc::new(AllowHops),
                        addresses: None,
                        following: Following::of(&resolved),
                        pending_bytes: crate::PendingBytes::for_run(parts.identity.metrics()),
                    });
                    let work = parts.identity.metrics().counted_work();
                    let hand_over = Arc::new(HandOver::new(HandOverInputs {
                        of_run: Arc::clone(&of_run),
                        crawl_request: "req-pause".to_owned(),
                        lease_epoch: 1,
                        domain_key: "access.test".to_owned(),
                        second_copies: admission.second_copies(),
                        lease: inner,
                        fetch_admission: FetchAdmission::default(),
                        reserved_send: ReservedSend::default(),
                        page_check: None,
                        extractor: None,
                        encoding: None,
                        content_types: ContentTypes::default(),
                        handle_statuses: of_run.following.handled.clone(),
                        untouched: Arc::new(UntouchedReaders::of(UntouchedDemand::default(), work)),
                        kept_config: None,
                        warc: None,
                        site_files: None,
                        conditional_revisit: None,
                        label_settings: Values::default(),
                        attempt_bytes: of_run.pending_bytes.attempt(),
                    }));

                    let wrapped = Lease::new(hand_over);
                    let hold = wrapped.pause_wait();
                    assert_eq!(
                        calls.load(Ordering::SeqCst),
                        1,
                        "gate::Lease::pause_wait must delegate to inner LeaseCheck::pause_wait"
                    );
                    assert!(
                        active.load(Ordering::SeqCst),
                        "inner PermitWait guard must remain active while wrapped PermitWait is held"
                    );
                    drop(hold);
                    assert!(
                        !active.load(Ordering::SeqCst),
                        "dropping wrapped PermitWait must release inner pause hold"
                    );
                    Ok::<Value, CallError>(json!({ "ok": true }))
                }
            },
        ));

        let engine = Engine::new(
            Identity {
                product: Product::Foxhound,
                product_version: ProductVersion::parse("1.4.0").unwrap(),
                channel: Channel::CratesIo,
            },
            &Composition::default()
                .with(goodfetch_engine::contribution())
                .with(goodfetch_frontier::contribution())
                .with(verify),
        )
        .unwrap();
        let env = goodfetch_test_support::TestEnv::new();
        let dependencies = test_dependencies(&env);
        let (network, dialer) = transport::in_memory();
        let server = tokio::spawn(async move {
            engine
                .run_attached(Network::InMemory(network), dependencies)
                .await
                .unwrap();
        });

        let (reader, mut writer) = dialer.connect().await.unwrap().split();
        let mut lines = BufReader::new(reader).lines();
        send_rpc(
            &mut writer,
            &mut lines,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "hello",
                "params": {
                    "protocol_version": "0.1",
                    "surface": "rust",
                    "needs": "foxhound",
                    "product_version": "1.4.0",
                },
            }),
        )
        .await;
        send_rpc(
            &mut writer,
            &mut lines,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "run.start",
                "params": { "run_id": "gate-lease-pause-wait" },
            }),
        )
        .await;
        send_rpc(
            &mut writer,
            &mut lines,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": VERIFY_GATE_LEASE.name,
                "params": {},
            }),
        )
        .await;
        send_rpc(
            &mut writer,
            &mut lines,
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "run.finish",
                "params": { "run_id": "gate-lease-pause-wait" },
            }),
        )
        .await;
        drop(writer);
        drop(lines);
        server.await.unwrap();

        assert_eq!(pause_calls.load(Ordering::SeqCst), 1);
        assert!(!pause_active.load(Ordering::SeqCst));
    }
}
