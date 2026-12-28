//! One attempt of a crawl's delivery (ADRs 0004, 0006 and 0024): its
//! `crawl_request.handle` request to a serving Connection, bounded by its
//! lease, and what its answer is. When the lease ends first, the request
//! is cancelled with `$/cancel` and an answer that still comes is a late
//! commit, refused with `lease_lost`. A request the program gives back,
//! answering `call_cancelled` by the program with nothing closed under it
//! (ADR 0102), ends its attempt released, uncounted. Its answer also says
//! what the Session that served it scored: a success, a block or a failed
//! Page check.
//!
//! Its request runs as the crawl's tier choice planned it (the
//! `tier_choice` module): alone, on one tier, or as a sample of the sample
//! comparison, run on `http`, on `light_browser` where the Run allows it,
//! and then on `browser`, the browser's run the one whose answer counts,
//! and whether the cheaper runs matched it classified once the attempt
//! settles. A run on `light_browser` is one on `http` whose page is served
//! from the document Lightpanda's run of the page's scripts left (ADR
//! 0020), escalated to the browser as `http`'s is. Under
//! `fetch.http_from: learned` (#2417), a sample whose `http` run differed
//! from the browser's runs once more after it, on `browser_fetch`, from the
//! hop page of the attempt's own browser Session.
//!
//! Under `fetch.tier_race` (ADR 0040; the `tier_race` module), an attempt
//! whose tier is not forced races instead: its document is fetched by a
//! first request on the document tier, and a full navigation of its URL in
//! the attempt's Session starts its race's delay later, taking room beside
//! the attempt's own as a second copy does, one `requests` in Usage and its
//! domain's delay. The first request leaves from where its Label learned
//! to leave from (#2421): under `fetch.http_from: learned`, from the own
//! transport of a Session drawn for it beside the attempt's when its Label
//! learned to send its HTTP from there, else through browser-fetch from
//! the hop page of the attempt's Session. The first page that passes the
//! Page check, the first request's only when it also agrees with its
//! Label's comparison, wins and is handed to the handler; the other is
//! cancelled: a first request in flight is dropped, its connection closed,
//! and a navigation not yet sent is never sent, while one sent has its page
//! closed, its load with it. Provenance records the race and names the tier
//! that sent the first request. A first request whose document arrived
//! gives its Label on its domain one latency, which times its later races.
//!
//! Under `fetch.tier: http` (spec #579), the attempt first fetches its
//! request's document on the Run's HTTP tier, under the same lease, and
//! hands the handler the page served from it, closed once the attempt
//! ends; a fetch that fails ends the attempt with its error, as a
//! handler's failure would, and sends the handler nothing. The fetch is
//! sent from the attempt's Session, whose identical requests in flight it
//! may share, and hedged under its domain key's room (ADR 0040). Before
//! it, the attempt reads its origin's robots.txt from the copy the user's
//! runs share (ADR 0086), which the crawl's Run reads from then on in
//! place of its own; when that copy has none to use, the robots.txt is
//! fetched under the attempt's own Permit of its domain key, and the
//! document then waits the domain's delay between starts, its start
//! recorded for every run sharing the domain, the lease renewed through
//! the wait as through a handler page's wait for a permit (ADR 0093). While
//! `site_preferences.respect_robots_txt` is on, a request robots.txt
//! disallows is never sent and ends `skipped` with `robots_txt`, before
//! any wait for its domain's delay; one whose robots.txt, or a redirect
//! hop's, cannot be read, with no earlier copy, is not sent either, the
//! failed fetch counting as one of its attempts and backing its domain
//! off, unless it is a hop's on another domain key, which says nothing of
//! the request's own; and it ends `skipped` with `robots_txt` once its
//! retries ran out.
//! While it is off, robots.txt is read only while
//! `site_preferences.mark_robots_txt_ignored` marks the Records taken
//! against it or the AI-use signals are honoured; otherwise it is neither
//! fetched, read nor stored (ADR 0138).
//! The Crawl-delay the robots.txt asks for is recorded for the request's
//! domain key, where every sharing run's admission folds it into the
//! delay between starts; after a robots.txt fetched here the document
//! waits it too. A Crawl-delay above `site_preferences.max_crawl_delay`
//! is not waited: the request is never sent and ends `skipped` with
//! `crawl_delay` (ADR 0086). While `site_preferences.respect_use_signals` is on, a document whose
//! response carries an AI-use signal refusing the Run's Purpose is closed
//! unhandled, its request `skipped` with `use_signals` (ADRs 0086 and
//! 0093). A handler that lets a `site_preferences_refused` its own
//! navigation raised escape ends its request `skipped` with that
//! refusal's reason, not `failed` (ADR 0093).
//!
//! Size: one attempt's way from its tier plan to its answer, each run on a
//! tier one method of [`On`], kept whole so every tier's run hands its
//! handler the same request, response and Provenance.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use goodfetch_engine::CallContext;
use goodfetch_engine::CallError;
use goodfetch_engine::admission::SecondCopies;
use goodfetch_engine::client::{ClientRequestError, Sent};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::metrics::Counted;
use goodfetch_engine::response_cache::WallAllowance;
use goodfetch_engine::response_limits::Limits;
use goodfetch_engine::retry_after::RetryAfter;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::runs::outcome::record_outcome;
use goodfetch_engine::settings::Resolved;
use goodfetch_fetch_tier::{
    AttemptPages, BrowserSampleFacts, Capture, Chosen, FetchFailure, FetchTiers, HandOver,
    HeldPlace, HopChecks, HttpTier, Judged, PAGE_CHECK_CALL, PageFacts, PooledSession, Redirected,
    RemovedFields, ReplayPlan, Request, Requester, RobotsTxtCopies, RunHandOver, SitePreferences,
    SourceKind, Stop, TierChoice, Unfollowed, infer_plan, light_browser_unsent, tier_provenance,
    tier_serves,
};
use goodfetch_frontier::revisit::RevisitHeaders;
use goodfetch_protocol::browser_cache::PinnedBy;
use goodfetch_protocol::connection::{CALL_CANCELLED, CallCancelledDetails, CancelledBy};
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::continuous::{RevisitChangeCheck, RevisitOnUnchanged};
use goodfetch_protocol::foxhound::crawl::{
    ATTEMPT_ENDED, CRAWL_REQUEST_HANDLE, CrawlRequestHandleParams, CrawlRequestHandled,
    HANDLER_FAILED, LEASE_LOST, RESPONSE_NOT_OK, WORK_ITEM_LEASED,
};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::hook::CrawlHookStage;
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::foxhound::progress::InFlightPhase;
use goodfetch_protocol::foxhound::provenance::{
    CertificateExceptionMark, EncodingProvenance, TierProvenance,
};
use goodfetch_protocol::foxhound::session_pool::ServingSession;
use goodfetch_protocol::governor::WorkKind;
use goodfetch_protocol::page::{LOGGED_OUT, NAVIGATION_FAILED, PageId, PageResponse};
use goodfetch_protocol::settings::SESSION_PAGE_CHECK;
use goodfetch_protocol::settings::page_check::PageCheck;
use goodfetch_session_pool::escalation::{self, Action, Met};
use goodfetch_session_pool::{Effect, PoolKey, PoolSettings, SendsFrom};
use serde_json::{Map, Value};

use crate::sync::AsyncMutex as Mutex;

use super::document_answer::{self, Document};
use super::failure::{AttemptFailure, Why};
use super::watch::{self, Watch};
use crate::code_free::CodeFree;
use crate::crawl_run::CrawlRun;
use crate::hooks::Hooks;
use crate::lease::{CommitError, SoFar, WorkItemLease};
use crate::progress::SharedInFlight;
use crate::run_state::{Asking, Escalated, PoolStatus};
use crate::tier_choice::weighing::{self, StagedRun};
use crate::tier_choice::{
    AttemptPlan, Between, ForcedOutcome, ForcedSample, Replay, Sampled, Weighed,
};
use crate::tier_race::Raced;
use crate::work_items::{Fetched, Leased};

mod decoy;
mod hook_call;
pub use hook_call::count_hook_wire_message;
pub(crate) use hook_call::{
    hook_raised_failure, invalid_hook_change_failure, unexpected_ending_failure,
    validate_before_request_headers,
};
mod learning;
mod lease;
mod permit;
mod race;
mod record_stage;
mod site_preferences;
mod source_fetch;

pub(super) use learning::{Lessons, learns};
pub(super) use lease::handler_lease;
use permit::Permitting;
use site_preferences::{escaped_refusal, share_robots_txt};

/// The Error code of a page the site refused, which Collie's page raises
/// with the Block cause in its details (ADRs 0035 and 0079), and the call
/// that moves a request to the browser when a Challenge escalates it.
const BLOCKED: &str = goodfetch_protocol::page::BLOCKED.name;

/// The Error code of a page that failed its Page check (ADR 0006), which
/// scores its Session down.
const PAGE_CHECK_FAILED: &str = goodfetch_protocol::page::PAGE_CHECK_FAILED.name;

/// How an attempt's document ended unserved: its answer, with the redirect
/// hops its chain followed before a hop ended it `skipped`, which still
/// teach (ADR 0120); none for any other ending.
pub(super) struct Unserved {
    pub(super) answer: Answer,
    pub(super) redirects: Arc<[Redirected]>,
}

impl From<Answer> for Unserved {
    fn from(answer: Answer) -> Self {
        Self {
            answer,
            redirects: Arc::new([]),
        }
    }
}

/// How an attempt ended, before its outcome is committed.
pub(super) enum Answer {
    /// The handler answered.
    Handled(CrawlRequestHandled),
    /// The handler failed, or answered no result.
    Failed(Box<AttemptFailure>),
    /// The request ended `skipped` before its handler ran: the site's
    /// preferences refused it (its robots.txt, or an AI-use signal its
    /// response carries; ADRs 0086 and 0093), or a hop of its document's
    /// redirect chain left the scope, reached a key admitted for another
    /// request or was refused by the navigation gate (ADRs 0118 and 0120).
    Refused(SkipReason),
    /// A `before_request` Hook ended the request with `skip(message)`
    /// (ADR 0104): ends `skipped` with reason `hook` and `message`.
    HookSkipped(String),
    /// Its origin's robots.txt answered 429 or 5xx, or no answer, with no
    /// earlier copy to apply, for the reason given: the request was not
    /// sent, and the failed fetch counts as one of its attempts (ADR 0086).
    RobotsTxtUnreachable(String),
    /// The same of a redirect hop on another domain key than the request's:
    /// counted alike, but it says nothing of the request's own domain.
    HopsRobotsTxtUnreachable(String),
    /// A sitemap or syndication feed's fetch read its entries (ADRs 0093 and
    /// 0139): no handler ran.
    SourceRead(crate::attempt_outcome::SourceDocument),
    /// A Continuous crawl revisit found the page unchanged (304 or matching
    /// Page signature) under `revisit.on_unchanged: skip`: no handler ran and
    /// no Record was pushed (ADR 0139).
    Unchanged,
    /// A Continuous crawl revisit answered 404 or 410 on `revisit.gone_after`
    /// revisits in a row: no handler ran, no Record was pushed, and the URL
    /// will not be revisited (ADR 0139).
    Gone,
    /// The lease ended with no answer.
    LeaseEnded,
    /// The program's Connection ended.
    ClientGone,
    /// The program gave the request back unhandled, its own stop (ADRs
    /// 0093 and 0102): its work item waits again, the attempt uncounted.
    Released,
}

impl Answer {
    /// The answer of an attempt that failed with `failure`.
    pub(super) fn failed(failure: AttemptFailure) -> Self {
        Self::Failed(Box::new(failure))
    }

    /// Whether the attempt ended with no answer of its handler to run
    /// again on another tier: its lease ended, its Connection ended or its
    /// program gave its request back.
    pub(super) fn unanswered(&self) -> bool {
        matches!(self, Self::LeaseEnded | Self::ClientGone | Self::Released)
    }
}

/// Continuous crawl revisit settings and previous state carried into an
/// attempt (ADR 0139).
#[derive(Clone, Debug, Default)]
pub(super) struct RevisitPlan {
    pub(super) continuous: bool,
    pub(super) change_check: RevisitChangeCheck,
    pub(super) on_unchanged: RevisitOnUnchanged,
    pub(super) gone_after: u32,
    pub(super) previous_consecutive_gone: u32,
    pub(super) previous_signature: Option<String>,
}

/// What the tier actually observed, independently of whether a handler runs.
#[derive(Clone, Debug)]
pub(super) enum PageRead {
    NotModified,
    SameSignature,
    Document(Option<String>),
    Gone(u32),
}

#[derive(Clone, Debug)]
pub(super) struct RevisitMeta {
    pub(super) headers: RevisitHeaders,
    pub(super) tier: FetchTier,
    pub(super) read: PageRead,
}

impl RevisitMeta {
    pub(super) fn gone_streak(&self) -> Option<u32> {
        match self.read {
            PageRead::Gone(count) => Some(count),
            _ => None,
        }
    }
}

fn hex_signature(bytes: [u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Per-attempt feed staging configuration, present only when `crawl.feed_dataset`
/// is configured for this attempt's Label or Run (spec #4755, #4857).
pub(super) struct AttemptFeedStaging {
    pub(super) target: crate::feed_staging::FeedStagingTarget,
    pub(super) crawls: crate::serving::Crawls,
    pub(super) source: crate::feed_staging::FeedRowSource,
}

/// What an attempt is handled with beside its tier: what it hands over
/// with its Run's pages, what a code-free crawl handles it with, none when
/// the program does, the Run's Hooks in code, and optional feed staging.
pub(super) struct Handling {
    pub(super) hand_over: Arc<HandOver>,
    pub(super) code_free: Option<Arc<CodeFree>>,
    pub(super) hooks: Arc<Hooks>,
    pub(super) feed_staging: Option<AttemptFeedStaging>,
}

/// The tier an attempt's request takes and what it is fetched with: the
/// Run's HTTP tier, the room its hedges take beside it, and the browser's
/// pages through the Run's `tiers`.
/// Pool-session traits carried from [`DrawnSession`](crate::run_state::DrawnSession)
/// into an attempt's tiering.
#[derive(Clone, Copy, Default)]
struct SessionFlags {
    status: PoolStatus,
    /// Whether the attempt's pool Session holds a login (from `session.source`,
    /// `session.pool.sources`, or a Label's `login` step).
    holds_login: bool,
}

pub(super) struct Tiering {
    tiers: FetchTiers,
    http: Option<HttpTier>,
    plan: AttemptPlan,
    /// Whether a sample also runs on `light_browser`.
    light: bool,
    /// Whether this request's Label on its domain learned to keep
    /// Filter-list blocking off (ADR 0047; issue 1637).
    blocking_off: bool,
    /// The Page check the request's Label declares of its own.
    page_check: Option<PageCheck>,
    second_copies: SecondCopies,
    /// The client the attempt's Session sends from.
    sends_from: SendsFrom,
    /// Pool-session traits (`status`, `holds_login`).
    session_flags: SessionFlags,
    /// The Session a sample's `http` run, or a race's first request, is
    /// sent from when its Label sends its HTTP from the transport
    /// (`fetch.http_from`, #2421): drawn beside the attempt's, sharing
    /// nothing with it.
    transport: Option<TransportSession>,
    /// The Session drawn only to read the attempt's site files from its
    /// own transport, when neither the attempt's Session nor `transport`
    /// sends from one (#2422).
    site_files: Option<ServingSession>,
    /// Where an escalation draws the Session it runs again in, when the
    /// attempt's Session sends from its own transport (#2416).
    escalating: Option<Escalating>,
    /// Where the attempt asks for its request's Permit once its
    /// before-request Hooks returned, when its crawl takes each Permit
    /// then (#2905); none when it was taken as the request was leased.
    permit: Option<Permitting>,
    /// Continuous crawl revisit plan for this attempt (ADR 0139).
    revisit: RevisitPlan,
    /// Per-attempt WARC capture tap when `warc.enabled` is true (ADRs 0105
    /// and 0122).
    warc: Option<goodfetch_fetch_tier::WarcCapture>,
}

/// What an attempt whose Session sends from its own transport asks the
/// crawl's Run state through, as it escalates to the browser, for a
/// Session whose client is its browser (#2416): the pool its Label draws
/// from among the crawl's `labels`, under the Run's pool `settings`.
pub(super) struct Escalating {
    pub(super) asking: Asking,
    pub(super) labels: std::sync::Arc<crate::labels::Declared>,
    pub(super) pool: PoolKey,
    pub(super) settings: PoolSettings,
}

/// The Session a sample's `http` run, or a race's first request, is sent
/// from, from its own transport, as it would run in the browser, with the
/// Run's HTTP tier as it sends on it: `None` when that tier could not be
/// built for it, which fails the sample or the race.
pub(super) struct TransportSession {
    pub(super) session: ServingSession,
    pub(super) in_browser: PooledSession,
    pub(super) http: Option<HttpTier>,
}

impl Tiering {
    /// `plan` on the Run's `tiers` and `http` tier, a sample also run on
    /// `light_browser` when `light`, its hedges taking `second_copies`,
    /// the request's Label declaring `page_check`.
    pub(super) fn of(
        tiers: &FetchTiers,
        http: Option<&HttpTier>,
        plan: AttemptPlan,
        light: bool,
        page_check: Option<PageCheck>,
        second_copies: &SecondCopies,
    ) -> Self {
        Self {
            tiers: tiers.clone(),
            http: http.cloned(),
            plan,
            light,
            blocking_off: false,
            page_check,
            second_copies: second_copies.clone(),
            sends_from: SendsFrom::Browser,
            session_flags: SessionFlags::default(),
            transport: None,
            site_files: None,
            escalating: None,
            permit: None,
            revisit: RevisitPlan::default(),
            warc: None,
        }
    }

    /// The same, disabling Filter-list blocking on its browser runs when
    /// `blocking_off` (ADR 0047; issue 1637).
    pub(super) fn blocking_off(mut self, blocking_off: bool) -> Self {
        self.blocking_off = blocking_off;
        self
    }

    /// Attaches a per-attempt WARC capture tap to this tiering's HTTP
    /// transports (ADRs 0105 and 0122).
    pub(super) fn with_warc(mut self, capture: goodfetch_fetch_tier::WarcCapture) -> Self {
        if let Some(http) = &self.http {
            self.http = Some(http.with_warc_capture(capture.clone()));
        }
        if let Some(transport) = &mut self.transport
            && let Some(http) = &transport.http
        {
            transport.http = Some(http.with_warc_capture(capture.clone()));
        }
        self.warc = Some(capture);
        self
    }

    /// Returns this attempt's WARC capture tap when `warc.enabled` is true.
    pub(super) fn warc(&self) -> Option<&goodfetch_fetch_tier::WarcCapture> {
        self.warc.as_ref()
    }

    /// Attaches the Continuous crawl [`RevisitPlan`] to this attempt.
    pub(super) fn revisiting(mut self, revisit: RevisitPlan) -> Self {
        self.revisit = revisit;
        self
    }

    /// The same, asking through `permit` for its request's Permit once its
    /// before-request Hooks returned, when given (#2905).
    pub(super) fn permitting(mut self, permit: Option<Asking>) -> Self {
        self.permit = permit.map(Permitting::through);
        self
    }

    /// The same, its Session sending from `sends_from`, and a sample's
    /// `http` run, or a race's first request, sent from `transport`'s
    /// Session when given.
    pub(super) fn sending(
        mut self,
        sends_from: SendsFrom,
        transport: Option<TransportSession>,
    ) -> Self {
        self.sends_from = sends_from;
        self.transport = transport;
        self
    }

    /// Sets the Session's assignment status and whether its pool holds a login.
    pub(super) fn session_flags(mut self, status: PoolStatus, holds_login: bool) -> Self {
        self.session_flags = SessionFlags {
            status,
            holds_login,
        };
        self
    }

    /// The same, its site files read from `site_files`' Session when
    /// given.
    pub(super) fn reading_site_files(mut self, site_files: Option<ServingSession>) -> Self {
        self.site_files = site_files;
        self
    }

    /// The same, an escalation drawing through `escalating` the Session it
    /// runs again in, when given.
    pub(super) fn escalating(mut self, escalating: Option<Escalating>) -> Self {
        self.escalating = escalating;
        self
    }

    /// The tier the attempt starts on, if any.
    pub(super) fn tier(&self) -> Option<FetchTier> {
        match &self.plan {
            AttemptPlan::Source(_) => None,
            AttemptPlan::On(choice)
            | AttemptPlan::OnNoWallTest(choice)
            | AttemptPlan::ForcedWalled(choice) => Some(choice.tier.clone()),
            AttemptPlan::Replayed(_) | AttemptPlan::ForcedReplayed(_, _) => {
                Some(FetchTier::DiscoveredApi)
            }
            AttemptPlan::ForcedProbe(sample) | AttemptPlan::ForcedSample(sample) => {
                Some(sample.choice.tier.clone())
            }
            AttemptPlan::Sample(_) | AttemptPlan::Race(_) => Some(FetchTier::Http),
        }
    }
}

/// The tier a sample's cheaper run takes: `http`, chosen by no one.
const SAMPLED: TierChoice = TierChoice {
    tier: FetchTier::Http,
    forced: None,
};

/// The tier a sample's light run takes: `light_browser`, chosen by no
/// one.
const LIGHT_SAMPLED: TierChoice = TierChoice {
    tier: FetchTier::LightBrowser,
    forced: None,
};

/// The tier a sample's run replaying its browser's calls takes, and a
/// learned one's: `discovered_api`, chosen by no one.
const REPLAYED: TierChoice = TierChoice {
    tier: FetchTier::DiscoveredApi,
    forced: None,
};

/// The tier a browser-fetch the engine chose serves its page on, a
/// race's, a sample's under `fetch.http_from: learned` and a Label's
/// learned onto `browser_fetch`: `http`, sent from inside the Session's
/// browser, chosen by no one. Provenance names `browser_fetch`, the tier
/// that sent it; its handler is told `http`, the tier its page serves as.
const FETCHED: TierChoice = SAMPLED;

/// The browser's tier, chosen by no one.
const BROWSER: TierChoice = TierChoice {
    tier: FetchTier::Browser,
    forced: None,
};

/// What every attempt of `run` hands over alike with its pages, built once
/// as its delivery opens, never per attempt (ADR 0138): its `settings` as
/// the navigation gate and the site's preferences read them, the
/// Politeness it shares, `http`, the Run's HTTP tier, whose address check
/// judges each redirect hop, `egress`, its domain policy, and `hops`, how each redirect hop
/// asks the delivery loop of the visited set (ADR 0142).
pub(crate) async fn run_hand_over(
    run: &CrawlRun,
    settings: &Resolved,
    http: Option<&HttpTier>,
    egress: &Arc<Policy>,
    hops: Arc<dyn HopChecks>,
) -> Arc<RunHandOver> {
    let site_preferences = SitePreferences::of(settings);
    let replaying = run.is_replaying();
    // The Run reads robots.txt from the copy its user's runs share in the
    // Politeness file (ADR 0086); a crawl whose Politeness paces nothing
    // records no start, send or latency in it (ADR 0138). A replaying Run
    // takes no Politeness permit/delay/backoff and neither reads nor writes
    // the shared robots.txt copy (ADR 0105).
    let paces = !replaying && goodfetch_frontier::paces(settings);
    let robots_txt = RobotsTxtCopies::of(run.identity(), run.own_robots_txt());
    let shared = if !replaying
        && (paces
            || site_preferences.reads_robots_txt(Request::CrawlRequest)
            || site_preferences.reads_robots_txt(Request::Navigation))
    {
        share_robots_txt(run, &robots_txt, settings).await
    } else {
        None
    };
    run.hand_over(
        settings,
        http,
        (egress, hops),
        (site_preferences, robots_txt),
        shared,
        (replaying, paces),
    )
}

/// Facts from the attempt run that gate `crawl.retry.rate_limit` eligibility
/// (#4851).
#[derive(Clone, Copy, Debug)]
pub(super) struct RateLimitEligibility {
    /// Whether the crawl's handler (or code-free handler) ran during this
    /// attempt.
    pub(super) handler_ran: bool,
    /// Whether `crawl.handle_statuses` accepts status 429 for this request.
    pub(super) handles_429: bool,
    /// Whether this attempt's HTTP tier sent through a configured Fetch
    /// backend provider rather than direct/Session HTTP.
    pub(super) from_backend: bool,
}

impl RateLimitEligibility {
    pub(super) const fn permits_rate_limit_retry(self) -> bool {
        !self.handler_ran && !self.handles_429 && !self.from_backend
    }
}

pub(super) struct Attempt {
    /// The server, by its place in the delivery's list, its request went to.
    pub(super) server: usize,
    pub(super) leased: Leased,
    /// Its count in `goodfetch.work_item.leased`, until it drops.
    _counted: Counted,
    /// The Session of the crawl's Session pool that served it.
    pub(super) session: ServingSession,
    /// The Session a sample's `http` run, or a race's first request, was
    /// sent from, from its own transport, when its Label sends its HTTP
    /// from there.
    pub(super) transport: Option<ServingSession>,
    /// Whether its answer is that of its race's first request, sent from
    /// `transport`'s Session (#2421), which that Session's score then
    /// takes in place of its own Session's.
    pub(super) transport_answered: bool,
    /// The Session drawn only to read its site files, when one was.
    pub(super) site_files: Option<ServingSession>,
    /// The Session whose client is its browser that it ran again in, when
    /// it escalated from its Session's own transport (#2416): its answer
    /// is this Session's.
    pub(super) escalated: Option<ServingSession>,
    pub(super) lease: WorkItemLease,
    pub(super) answer: Answer,
    /// The sample it was, with how its runs weighed and whether it needed
    /// Filter-list blocking off, once both answered.
    pub(super) sampled: Option<(Sampled, Weighed, bool)>,
    /// The forced tier's one-shot browser sample outcome, when this attempt
    /// ran it (ADRs 0020 and 0048; issue 1638).
    pub(super) forced: Option<(ForcedSample, ForcedOutcome)>,
    /// The race it was, with its first request's latency, once its
    /// document arrived.
    pub(super) raced: Option<(Raced, Duration)>,
    /// Sanitized HTTP exchanges captured for WARC output during this attempt
    /// (ADRs 0105 and 0122); empty when `warc.enabled` is false.
    pub(super) warc_exchanges: Vec<goodfetch_engine::response_recording::SanitizedExchange>,
    /// The site's answer to its request's own document, when the engine
    /// fetched it, on any tier: its domain's Politeness reads it whatever
    /// the handler made of the page (the `backoff_classes` rule).
    pub(super) document: Option<Document>,
    /// When its handler request last went out: the moment a handler's
    /// failure measures the time its site asked for against, so the time
    /// the handler and the engine took to report it never counts against
    /// the site's wait (ADR 0118). `None` when no handler request went.
    pub(super) handed_at: Option<SystemTime>,
    /// Whether a Challenge met on a tier short of the browser moved it to
    /// the browser, which its domain then learns (`escalation`).
    pub(super) moved: bool,
    /// Whether its site refused the request its Session's own transport
    /// sent on the tier its Label's comparison chose, which drops that
    /// choice and retries the request as a sample (`escalation`, #2419).
    pub(super) refused: bool,
    /// The effective domain key when the answering URL differed from the
    /// original request's domain (via redirect, cut 429/5xx response, or
    /// `before_request` URL rewrite; ADRs 0053 and 0104).
    pub(super) domain_key: Option<String>,
    /// Where the attempt's document came from when not fetched live from the
    /// origin (`ResponseCache` or `ResponseRecording`; `None` for a live fetch).
    pub(super) response_origin: Option<goodfetch_protocol::foxhound::provenance::ResponseOrigin>,
    /// Attempt-level gates for `crawl.retry.rate_limit` (#4851).
    pub(super) rate_limit: RateLimitEligibility,
    /// Validators, Page signature, and tier captured for a Continuous crawl
    /// revisit (ADR 0139).
    pub(super) revisit_meta: Option<RevisitMeta>,
    /// RSS/Atom feed URLs discovered via `<link rel="alternate">` during the
    /// untouched Page analysis stage (`crawl.syndication.discover`, ADR 0139).
    pub(super) discovered_feeds: Vec<String>,
    /// If the attempt's lease expired while waiting for a Resource governor
    /// admission, the kind of work it waited for (ADR 0040).
    pub(super) waiting_for_admission: Option<goodfetch_protocol::governor::WorkKind>,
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

pub(super) struct AttemptArgs<'a> {
    pub(super) run: Arc<CrawlRun>,
    pub(super) server: usize,
    pub(super) context: CallContext,
    pub(super) leased: Leased,
    pub(super) session: ServingSession,
    pub(super) in_browser: PooledSession,
    pub(super) counted: Counted,
    pub(super) lease: WorkItemLease,
    pub(super) watch: Watch,
    pub(super) tiering: Tiering,
    pub(super) handling: Handling,
    pub(super) in_flight: SharedInFlight,
    pub(super) lessons: &'a Lessons,
}

/// One attempt: the handler request, bounded by its lease, on the tier its
/// request takes. On `http` the request's document is fetched first and
/// the handler given a page served from it; a call that tier cannot serve
/// exactly under `auto` escalates the request to the browser, where the
/// handler runs again on Collie's page, neither a retry nor a failure, the
/// first answer discarded. On `browser` the engine opens Collie's page
/// for the handler, navigated to the request's URL through the gate. When
/// the lease ends first, the request is cancelled and its answer left to
/// [`late`]. Once its handler answered, the Records it is about to commit
/// go through the Run's Record-stage Hooks in code ([`record_stage`]). A
/// panic in the attempt, or in a task it started while it runs, ends it
/// failed with `engine_panicked` ([`Watch`]); what it holds
/// is given back as for any other end.
#[derive(Default)]
struct AttemptScratch {
    document: Mutex<Option<Document>>,
    response_origin: Mutex<Option<goodfetch_protocol::foxhound::provenance::ResponseOrigin>>,
    sent_at: Mutex<Option<SystemTime>>,
    revisit_meta: crate::sync::Mutex<Option<RevisitMeta>>,
    discovered_feeds: Mutex<Vec<String>>,
    before_request: Mutex<Option<hook_call::BeforeRequestChanges>>,
    moved: OnceLock<()>,
    refused: OnceLock<()>,
    escalated: OnceLock<(ServingSession, goodfetch_fetch_tier::PooledSession)>,
    handler_ran: OnceLock<()>,
}

pub(super) async fn attempt(args: AttemptArgs<'_>) -> Attempt {
    let Handling {
        ref hand_over,
        ref code_free,
        ref hooks,
        ref feed_staging,
    } = args.handling;
    let mut scratch = AttemptScratch::default();
    let handles_429 = hand_over.handle_statuses.contains(&429);
    let from_backend = args
        .tiering
        .http
        .as_ref()
        .is_some_and(goodfetch_fetch_tier::HttpTier::has_backend);
    let attempt_pages = args.tiering.tiers.attempt_pages(Arc::clone(hand_over));
    let on = On {
        permit: args.tiering.permit.as_ref(),
        revisit: &args.tiering.revisit,
        revisit_meta: &scratch.revisit_meta,
        discovered_feeds: &scratch.discovered_feeds,
        document: &scratch.document,
        response_origin: &scratch.response_origin,
        before_request: &scratch.before_request,
        escalated_to: &scratch.escalated,
        sent_at: &scratch.sent_at,
        handler_ran: &scratch.handler_ran,
        moved: &scratch.moved,
        refused: &scratch.refused,
        run: &args.run,
        context: &args.context,
        leased: &args.leased,
        session: &args.session,
        in_browser: &args.in_browser,
        http: args.tiering.http.as_ref(),
        sends_from: args.tiering.sends_from,
        exempt: args.tiering.session_flags.status == PoolStatus::Exempt,
        holds_login: args.tiering.session_flags.holds_login,
        lease: &args.lease,
        hand_over,
        attempt_pages: &attempt_pages,
        code_free: code_free.as_deref(),
        hooks,
        feed_staging: feed_staging.as_ref(),
        in_flight: &args.in_flight,
        lessons: args.lessons,
        watch: &args.watch,
    };
    // Boxed: the attempt's future is large, and the watch holds it only
    // while it runs.
    let ran = args.watch.ended(Box::pin(on.run_plan(&args.tiering))).await;
    drop(attempt_pages);
    let outcome = unpack_run_outcome(ran);
    let ran = outcome.ran;
    let document = scratch.document.into_inner().filter(|_| ran);
    let cut_head = match &outcome.answer {
        Answer::Failed(failure) if ran => failure.cut_head(),
        _ => None,
    };
    note_unparsable_retry_after(args.run.identity(), hand_over, document.as_ref(), cut_head).await;
    let waiting_for_admission = args
        .in_flight
        .lock()
        .await
        .take_admission_wait_loss(&args.leased.crawl_request.id);
    let rewritten_url = scratch
        .before_request
        .into_inner()
        .and_then(|changes| changes.url);
    let domain_key = answering_domain_key(
        &hand_over.of_run.keys,
        &args.leased.waiting.key,
        document.as_ref(),
        cut_head,
        rewritten_url.as_ref(),
    );
    finish_attempt(
        args,
        outcome,
        AttemptCaptured {
            document,
            handed_at: scratch.sent_at.into_inner(),
            moved: scratch.moved.into_inner().is_some(),
            refused: scratch.refused.into_inner().is_some(),
            domain_key,
            response_origin: scratch.response_origin.into_inner(),
            rate_limit: RateLimitEligibility {
                handler_ran: ran && scratch.handler_ran.into_inner().is_some(),
                handles_429,
                from_backend,
            },
            revisit_meta: scratch.revisit_meta.get_mut().take(),
            discovered_feeds: scratch.discovered_feeds.into_inner(),
            escalated: scratch.escalated.into_inner().map(|(session, _)| session),
            waiting_for_admission,
        },
    )
}

type RunPlanResult = (
    Answer,
    Option<(Sampled, Weighed, bool)>,
    Option<(ForcedSample, ForcedOutcome)>,
    (Option<(Raced, Duration)>, bool),
);

struct UnpackedRunOutcome {
    answer: Answer,
    sampled: Option<(Sampled, Weighed, bool)>,
    forced: Option<(ForcedSample, ForcedOutcome)>,
    raced: Option<(Raced, Duration)>,
    transport_answered: bool,
    ran: bool,
}

struct AttemptCaptured {
    document: Option<Document>,
    handed_at: Option<SystemTime>,
    moved: bool,
    refused: bool,
    domain_key: Option<String>,
    response_origin: Option<goodfetch_protocol::foxhound::provenance::ResponseOrigin>,
    rate_limit: RateLimitEligibility,
    revisit_meta: Option<RevisitMeta>,
    discovered_feeds: Vec<String>,
    escalated: Option<ServingSession>,
    waiting_for_admission: Option<goodfetch_protocol::governor::WorkKind>,
}

fn finish_attempt(
    args: AttemptArgs<'_>,
    outcome: UnpackedRunOutcome,
    captured: AttemptCaptured,
) -> Attempt {
    let ran = outcome.ran;
    Attempt {
        document: captured.document,
        handed_at: captured.handed_at.filter(|_| ran),
        moved: ran && captured.moved,
        refused: ran && captured.refused,
        domain_key: captured.domain_key,
        response_origin: captured.response_origin.filter(|_| ran),
        rate_limit: captured.rate_limit,
        revisit_meta: captured.revisit_meta.filter(|_| ran),
        discovered_feeds: if ran {
            captured.discovered_feeds
        } else {
            Vec::new()
        },
        server: args.server,
        leased: args.leased,
        _counted: args.counted,
        session: args.session,
        transport: args.tiering.transport.map(|drawn| drawn.session),
        transport_answered: ran && outcome.transport_answered,
        site_files: args.tiering.site_files,
        escalated: captured.escalated,
        lease: args.lease,
        answer: outcome.answer,
        sampled: outcome.sampled,
        forced: outcome.forced,
        raced: outcome.raced,
        warc_exchanges: take_warc_exchanges(ran, args.tiering.warc.as_ref()),
        waiting_for_admission: captured.waiting_for_admission,
    }
}

fn unpack_run_outcome(ran: Result<RunPlanResult, CallError>) -> UnpackedRunOutcome {
    match ran {
        Ok((answer, sampled, forced, (raced, transport_answered))) => UnpackedRunOutcome {
            answer,
            sampled,
            forced,
            raced,
            transport_answered,
            ran: true,
        },
        // What the attempt met before it panicked says nothing of its site:
        // its domain neither backs off nor learns from it.
        Err(panicked) => UnpackedRunOutcome {
            answer: Answer::failed(AttemptFailure::panicked(&panicked)),
            sampled: None,
            forced: None,
            raced: None,
            transport_answered: false,
            ran: false,
        },
    }
}

fn answering_domain_key(
    keys: &goodfetch_frontier::DomainKeys,
    waiting_key: &str,
    document: Option<&Document>,
    cut_head: Option<&goodfetch_fetch_tier::CutResponseHead>,
    rewritten_url: Option<&goodfetch_frontier::ParsedUrl>,
) -> Option<String> {
    let answering_url = document
        .map(|doc| doc.response.url.as_str())
        .or_else(|| cut_head.map(|head| head.url.as_str()))
        .or_else(|| rewritten_url.map(goodfetch_frontier::ParsedUrl::as_str));
    answering_url
        .map(|url| keys.key(url))
        .filter(|key| key != waiting_key)
}

fn take_warc_exchanges(
    ran: bool,
    warc: Option<&goodfetch_fetch_tier::WarcCapture>,
) -> Vec<goodfetch_engine::response_recording::SanitizedExchange> {
    if ran {
        warc.map(goodfetch_fetch_tier::WarcCapture::take)
            .unwrap_or_default()
    } else {
        Vec::new()
    }
}

/// Notes in `run`'s Run trace, through the attempt's `hand_over`, the
/// `Retry-After` of `document`, the answer to its crawl request's own
/// document when the engine fetched one, when it does not parse and the
/// engine reads it: on a 429, 502, 503 or 504 of the site's, never on one
/// the Run's proxy gave itself (ADR 0118). Once per such response, which
/// adds no wait.
async fn note_unparsable_retry_after(
    run: &RunIdentity,
    hand_over: &HandOver,
    document: Option<&Document>,
    cut_head: Option<&goodfetch_fetch_tier::CutResponseHead>,
) {
    if let Some(document) =
        document.filter(|document| document.response.headers.contains_key("retry-after"))
    {
        let asked =
            document_answer::asked(&document.response, document.forwarded, run.clock().wall());
        if let Some((value, RetryAfter::Unparsable)) = asked.retry_after {
            hand_over
                .unparsable_retry_after(&document.response.url, document.response.status, value)
                .await;
        }
        return;
    }
    let Some(head) = cut_head else {
        return;
    };
    let Some(value) = head.retry_after.as_deref() else {
        return;
    };
    let met = goodfetch_frontier::backoff_classes::class(
        goodfetch_frontier::backoff_classes::Met::Response {
            status: head.status,
            proxy_status: head.proxy_status.as_deref(),
            forwarded: head.forwarded,
        },
    );
    if matches!(
        met,
        goodfetch_frontier::backoff_classes::Class::TooManyRequests
            | goodfetch_frontier::backoff_classes::Class::BackOff
    ) && matches!(
        goodfetch_engine::retry_after::read(value, head.date.as_deref(), run.clock().wall()),
        RetryAfter::Unparsable
    ) {
        hand_over
            .unparsable_retry_after(&head.url, head.status, value)
            .await;
    }
}

/// The `fix` of a response status a handler is not handed (ADR 0093).
const NOT_OK_FIX: &str =
    "List the status in `crawl.handle_statuses` for the handler to be given the response as it is.";

/// The `fix` of a 5xx or 408 response that stayed unavailable after retries,
/// or whose `Retry-After` asked for a wait past `politeness.retry_after.max`
/// (ADRs 0093 and 0118).
const UNAVAILABLE_FIX: &str = "The site is failing for now: re-admit the request with `run.retry_failed` once the site is back, or raise `politeness.retry_after.max` if it asked for a longer `Retry-After`.";

/// The failure of a crawl request's own document response under the crawl's
/// status rules (ADRs 0093 and 0118).
pub(crate) fn status_failure(
    response: &PageResponse,
    forwarded: bool,
    handled: &BTreeSet<u16>,
    wall: SystemTime,
) -> Option<AttemptFailure> {
    let status = response.status;
    if (200..300).contains(&status) || handled.contains(&status) {
        return None;
    }
    if (500..600).contains(&status) || status == 408 {
        let asked = document_answer::asked(response, forwarded, wall);
        let retry_after = match asked.retry_after {
            Some((_, RetryAfter::Until(until))) => {
                serde_json::Value::from(goodfetch_engine::retry_after::detail(until))
            }
            _ => serde_json::Value::Null,
        };
        let mut details = serde_json::Map::new();
        details.insert(
            "url".to_owned(),
            serde_json::Value::from(response.url.as_str()),
        );
        details.insert("status".to_owned(), serde_json::Value::from(status));
        details.insert(super::failure::RETRY_AFTER.to_owned(), retry_after);
        details.insert("fix".to_owned(), serde_json::Value::from(UNAVAILABLE_FIX));
        let failure = AttemptFailure::entered(
            goodfetch_protocol::foxhound::crawl::RESPONSE_UNAVAILABLE
                .name
                .to_owned(),
            goodfetch_protocol::foxhound::crawl::RESPONSE_UNAVAILABLE.retryable,
            format!(
                "{} answered {status}, which is unavailable for now.",
                response.url
            ),
            details,
        );
        return Some(
            if asked.class == goodfetch_frontier::backoff_classes::Class::ProxyRefusal {
                failure.with_why(Why::Proxy)
            } else {
                failure
            },
        );
    }
    let mut details = serde_json::Map::new();
    details.insert(
        "url".to_owned(),
        serde_json::Value::from(response.url.as_str()),
    );
    details.insert("status".to_owned(), serde_json::Value::from(status));
    details.insert("fix".to_owned(), serde_json::Value::from(NOT_OK_FIX));
    Some(AttemptFailure::entered(
        RESPONSE_NOT_OK.name.to_owned(),
        RESPONSE_NOT_OK.retryable,
        format!("{} answered {status}.", response.url),
        details,
    ))
}

/// What a run on a document tier finds of its served page before the
/// Frontier learns from it or its handler runs, in the one order every
/// run checks it: a document only a guess could read first (ADR 0119), then
/// a block the Block classification finds that the run stops at; each
/// caller then runs the Page check on a page that is neither ([`judged`]).
enum Found {
    /// The document declares no encoding and is not UTF-8: the call that
    /// escalates it to the browser, which reads it, under `auto`.
    Unreadable(&'static str),
    /// A block of this cause the run stops at, with the `blocked` it ends
    /// with where it is not moved (`escalation`): a Challenge, which checks
    /// the browser, so that under `auto` the request moves there and under
    /// a forced tier it ends; or an IP block met by the Session's own
    /// transport on the tier its Label's comparison chose, which drops that
    /// choice (#2419). Other blocks still reach the handler until the
    /// proxy-tier escalation ends them (#1137).
    Blocked(BlockCause, CallError),
    /// Neither: the Page check comes next.
    Readable,
}

/// A page a tier served for an attempt, held until its attempt closes it
/// ([`Served::close`]): dropped before, as the future that holds it is when
/// a race's navigation wins or its attempt is abandoned, it closes on its
/// tiers, so no served page outlives its attempt, nor holds its Run's
/// handles past the Run's end.
struct Served<'t> {
    tiers: &'t FetchTiers,
    /// The page, until it is closed.
    page_id: Option<PageId>,
}

impl Served<'_> {
    /// The page's ID.
    fn page_id(&self) -> &PageId {
        self.page_id
            .as_ref()
            .expect("invariant: a served page is held until it is closed")
    }

    /// Closes the page once its handler answered, as [`FetchTiers::close`]
    /// does, and answers what it held as it closed.
    fn close(mut self) -> Option<PageFacts> {
        let page_id = self
            .page_id
            .take()
            .expect("invariant: a served page is closed once");
        self.tiers.close(&page_id)
    }
}

impl Drop for Served<'_> {
    fn drop(&mut self) {
        if let Some(page_id) = self.page_id.take() {
            self.tiers.close(&page_id);
        }
    }
}

/// A live `light_browser` page held until its attempt closes it
/// ([`ServedLight::close`]): dropped before, as the future that holds it is
/// when its attempt is cancelled or aborted, it detaches synchronously from
/// `light_pages` so Lightpanda's single open-page slot never leaks (issue 1653).
struct ServedLight<'t> {
    tiers: &'t FetchTiers,
    page_id: Option<PageId>,
}

impl<'t> ServedLight<'t> {
    fn new(tiers: &'t FetchTiers, page_id: PageId) -> Self {
        Self {
            tiers,
            page_id: Some(page_id),
        }
    }

    fn id(&self) -> &PageId {
        self.page_id
            .as_ref()
            .expect("invariant: a light_browser page is held until it is closed")
    }

    /// Checks whether a redirected navigation reached an already-visited final
    /// URL ([`check_browser_reached_page`]).
    async fn check_reached(
        &self,
        hand_over: &Arc<HandOver>,
        navigated: &goodfetch_protocol::page::Navigated,
    ) -> Option<Arc<[Redirected]>> {
        check_browser_reached_page(self.tiers, hand_over, self.id(), navigated).await
    }

    /// Returns a content-type refusal skip if interception stopped this page's
    /// document before its body was read ([`refused_type`]).
    async fn refused_type(&self, run: &RunIdentity, leased: &Leased) -> Option<Answer> {
        refused_type(self.tiers, self.id(), run, leased).await
    }

    /// The encoding the browser read the page's document in ([`read_by_browser`]).
    fn read_encoding(&self, response: Option<&PageResponse>) -> Option<EncodingProvenance> {
        read_by_browser(self.tiers, self.id(), response)
    }

    /// Any TLS certificate exception recorded on `url` for this page.
    fn light_exception(&self, url: &str) -> Option<CertificateExceptionMark> {
        self.tiers.light_exception(self.id(), url)
    }

    /// Builds `crawl_request.handle` parameters for this live `light_browser` page.
    fn handle_params(
        &self,
        run: &CrawlRun,
        leased: &Leased,
        session: &ServingSession,
        response: Option<PageResponse>,
    ) -> CrawlRequestHandleParams {
        build_handle_params(
            run,
            leased,
            session,
            FetchTier::LightBrowser,
            self.id().clone(),
            response,
        )
    }

    /// The call that escalated this page during handling, if any.
    fn escalated(&self) -> Option<&'static str> {
        self.tiers.light_escalated(self.id())
    }

    /// The URL this page ended on after handling, if recorded.
    fn ended_at(&self) -> Option<String> {
        self.tiers.browser_ended_at(self.id())
    }

    /// The browser sample facts collected for this page.
    async fn sample_facts(&self) -> BrowserSampleFacts {
        self.tiers.browser_sample_facts(self.id()).await
    }

    /// Closes the page on its tiers and releases Lightpanda's open-page slot.
    async fn close(mut self) {
        if let Some(page_id) = self.page_id.as_ref() {
            self.tiers.close_light(page_id).await;
        }
        self.page_id = None;
    }
}

impl Drop for ServedLight<'_> {
    fn drop(&mut self) {
        if let Some(page_id) = self.page_id.take() {
            self.tiers.release_light(&page_id);
        }
    }
}

/// What a run on the `http` tier gave: the handler's answer, the call
/// that escalated its page, if one did, whether its page held a document,
/// the encoding it was read in (ADR 0119), the URL its document came
/// from, its redirects followed (ADR 0118), and the `page.formats` fields
/// ADR 0047's removal took elements out of (issue 1637).
struct HttpRun {
    answer: Answer,
    escalated: Option<&'static str>,
    document: bool,
    encoding: Option<String>,
    url: Option<String>,
    removed_fields: RemovedFields,
    lesson: Option<goodfetch_frontier::Lesson>,
}

/// What a run on the `browser` tier gave: the handler's answer, the
/// encoding its document was read in, `document.characterSet`, the URL
/// of the last main-frame document its page reached, its Filter-list and
/// extraction-removal facts, and the document its response held.
struct BrowserRun {
    answer: Answer,
    encoding: Option<String>,
    ended_at: Option<String>,
    sample_facts: BrowserSampleFacts,
    document: Option<Document>,
}

/// What one attempt runs its handler with.
#[derive(Clone, Copy)]
struct On<'a> {
    run: &'a Arc<CrawlRun>,
    context: &'a CallContext,
    leased: &'a Leased,
    session: &'a ServingSession,
    /// That Session as the browser tier opens its page in it.
    in_browser: &'a PooledSession,
    /// The Run's HTTP tier, when it could be built, whose address check
    /// judges the request's URL before a browser tier opens it.
    http: Option<&'a HttpTier>,
    /// The client the Session sends its HTTP from.
    sends_from: SendsFrom,
    /// Whether the Session's pool is exempt from rotation and retirement
    /// (ADR 0056).
    exempt: bool,
    /// Whether the Session's pool holds a login.
    holds_login: bool,
    lease: &'a WorkItemLease,
    /// What the attempt hands over with its Run's pages, built once as it
    /// was leased: each of its runs on a tier takes it whole.
    hand_over: &'a Arc<HandOver>,
    /// The attempt's page ownership guard in [`FetchTiers`].
    attempt_pages: &'a AttemptPages,
    /// What a code-free crawl handles its requests with, in place of the
    /// program's handler; none when the program handles them.
    code_free: Option<&'a CodeFree>,
    /// The Run's Hooks in code, each stage's chain.
    hooks: &'a Hooks,
    /// Optional feed staging target and source when `crawl.feed_dataset` is set.
    feed_staging: Option<&'a AttemptFeedStaging>,
    in_flight: &'a SharedInFlight,
    /// Where its page notes what it teaches the Frontier.
    lessons: &'a Lessons,
    /// The attempt's watch, over each task it starts on its Run while it
    /// runs.
    watch: &'a Watch,
    /// The site's answer to the request's own document, as the last run
    /// that fetched it met it, which its domain's Politeness reads (the
    /// `backoff_classes` rule).
    document: &'a Mutex<Option<Document>>,
    /// Where the request's own document came from when not fetched live.
    response_origin: &'a Mutex<Option<goodfetch_protocol::foxhound::provenance::ResponseOrigin>>,
    /// Plain headers and Secret placeholder headers accumulated by the
    /// attempt's `before_request` Hooks (ADRs 0092 and 0104).
    before_request: &'a Mutex<Option<hook_call::BeforeRequestChanges>>,
    /// When its handler request last went out ([`Attempt::handed_at`]).
    sent_at: &'a Mutex<Option<SystemTime>>,
    /// Whether the crawl's handler (or code-free handler) ran during this attempt.
    handler_ran: &'a OnceLock<()>,
    /// Whether a Challenge met on a tier short of the browser moved the
    /// request to the browser, set once it did.
    moved: &'a OnceLock<()>,
    /// Whether its site refused the request its Session's own transport
    /// sent on the tier its Label's comparison chose, set once it did
    /// ([`Attempt::refused`]).
    refused: &'a OnceLock<()>,
    /// The Session whose client is its browser that the request ran again
    /// in, as that Session runs in the browser, set once its attempt
    /// escalated from a Session's own transport (#2416).
    escalated_to: &'a OnceLock<(ServingSession, PooledSession)>,
    /// Where it asks for its request's Permit once its before-request
    /// Hooks returned, when its crawl takes each Permit then (#2905).
    permit: Option<&'a Permitting>,
    /// Continuous crawl revisit plan for this attempt (ADR 0139).
    revisit: &'a RevisitPlan,
    /// Validators, Page signature, and tier captured by this attempt.
    revisit_meta: &'a crate::sync::Mutex<Option<RevisitMeta>>,
    discovered_feeds: &'a Mutex<Vec<String>>,
}

impl On<'_> {
    /// Runs `tiering.plan` for this attempt and passes any handled, unskipped
    /// answer through the Record-stage Hooks.
    async fn run_plan(
        &self,
        tiering: &Tiering,
    ) -> (
        Answer,
        Option<(Sampled, Weighed, bool)>,
        Option<(ForcedSample, ForcedOutcome)>,
        (Option<(Raced, Duration)>, bool),
    ) {
        let mut sampled = None;
        let mut forced = None;
        let mut raced = (None, false);
        if tiering.session_flags.status == PoolStatus::Reserved {
            return (reserved_session(self.session), sampled, forced, raced);
        }
        let answer = match (&tiering.plan, &tiering.http) {
            (AttemptPlan::Source(kind), Some(http)) => self.source(http, *kind).await,
            (AttemptPlan::Source(SourceKind::Sitemap), None) => without_http_tier("sitemap"),
            (AttemptPlan::Source(SourceKind::Syndication), None) => {
                without_http_tier("syndication")
            }
            (AttemptPlan::On(choice), _) if choice.tier == FetchTier::Browser => {
                self.browser(
                    &tiering.tiers,
                    choice,
                    Chosen::AsChosen,
                    tiering.blocking_off,
                )
                .await
            }
            (AttemptPlan::On(choice), Some(http)) => {
                self.http(tiering, http, HttpFetch::plain(served_as(choice)))
                    .await
            }
            (AttemptPlan::OnNoWallTest(choice), Some(http)) => {
                self.http(tiering, http, HttpFetch::no_wall_test(served_as(choice)))
                    .await
            }
            (AttemptPlan::Replayed(replay), Some(http)) => {
                self.http(
                    tiering,
                    http,
                    HttpFetch::replayed(&REPLAYED, Some(&replay.plan)),
                )
                .await
            }
            (AttemptPlan::ForcedReplayed(choice, replay), Some(http)) => {
                self.http(
                    tiering,
                    http,
                    HttpFetch::replayed(choice, replay.as_ref().map(|replay| &replay.plan)),
                )
                .await
            }
            (AttemptPlan::ForcedWalled(_), _) => {
                record_block(
                    self.run.trace(),
                    self.leased,
                    self.session,
                    &BlockCause::ConsentRequired,
                )
                .await;
                decoy::consent_walled(&self.leased.crawl_request.url)
            }
            (AttemptPlan::ForcedProbe(sample), Some(http)) => {
                let (answer, outcome, transport_answered) =
                    Box::pin(self.forced_probe(tiering, http, sample)).await;
                forced = outcome;
                raced.1 = transport_answered;
                answer
            }
            (AttemptPlan::ForcedSample(sample), Some(http)) => {
                let (answer, outcome) = Box::pin(self.forced_sample(tiering, http, sample)).await;
                forced = outcome;
                answer
            }
            (AttemptPlan::Sample(sample), Some(http)) => {
                let (answer, weighed) =
                    Box::pin(self.sample(tiering, http, sample.browser_fetch)).await;
                sampled =
                    weighed.map(|(weighed, blocking_off)| (sample.clone(), weighed, blocking_off));
                answer
            }
            (AttemptPlan::Race(race), Some(http)) => {
                let (answer, ran) = Box::pin(self.race(tiering, http, race)).await;
                raced = ran;
                answer
            }
            (
                AttemptPlan::On(_)
                | AttemptPlan::OnNoWallTest(_)
                | AttemptPlan::Replayed(_)
                | AttemptPlan::ForcedReplayed(_, _)
                | AttemptPlan::ForcedProbe(_)
                | AttemptPlan::ForcedSample(_)
                | AttemptPlan::Sample(_)
                | AttemptPlan::Race(_),
                None,
            ) => without_http_tier("request"),
        };
        (self.record_stage_once(answer).await, sampled, forced, raced)
    }

    /// The Record stage runs once, on the answer that counts: a handled,
    /// unskipped one, when the Run has Record-stage Hooks.
    async fn record_stage_once(&self, answer: Answer) -> Answer {
        match answer {
            Answer::Handled(handled)
                if handled.skipped.is_none() && self.hooks.at_record_stage() =>
            {
                record_stage::passed(self.hook_target(), handled).await
            }
            answer => answer,
        }
    }

    /// Where the run `how` names on `choice` met a block (`escalation`):
    /// from the Session's own transport when it sends from there and the
    /// run is on the tier its Label's comparison chose, not a sample's,
    /// an escalation's or a race's.
    fn met(&self, choice: &TierChoice, how: Chosen) -> Met {
        Met {
            tier: Some(choice.tier.clone()),
            forced: choice.forced.is_some(),
            from_transport: self.sends_from == SendsFrom::Transport && how == Chosen::AsChosen,
        }
    }

    /// What the crawl does with the request, run as `how` names on
    /// `choice`, whose Session met a block of `cause`, the Block
    /// classification's or one the program's code named alike
    /// (`escalation`): a move to the browser is noted, for its domain to
    /// learn, and a refusal of its transport, for its Label to be sampled
    /// again.
    fn on_block(&self, cause: &BlockCause, choice: &TierChoice, how: Chosen) -> Action {
        let action = escalation::on_block(cause, &self.met(choice, how));
        // Set once: a second move or refusal says nothing more.
        match action {
            Action::MoveToBrowser => {
                let _ = self.moved.set(());
            }
            Action::Sample => {
                let _ = self.refused.set(());
            }
            Action::Blocked => {}
        }
        action
    }

    /// The call that escalated a served page, as it closed once its
    /// handler answered (`closed`), if one did: `blocked` names a Challenge
    /// or a captcha the handler's own navigation met under `auto`, which
    /// moved the request to the browser, a move noted as [`On::on_block`]
    /// notes one, for its domain to learn (spec #600).
    fn escalated(&self, closed: Option<PageFacts>) -> Option<&'static str> {
        let escalated = closed.and_then(|facts| facts.escalated);
        if escalated == Some(BLOCKED) {
            // Set once: a second move says nothing more.
            let _ = self.moved.set(());
        }
        escalated
    }

    /// Whether `answer`, a handler's on a run as `how` names on `choice`,
    /// names a block that moves the request to the browser
    /// ([`On::on_block`]); one that refused its transport ends it as it is.
    fn moves(&self, answer: &Answer, choice: &TierChoice, how: Chosen) -> bool {
        match answer {
            Answer::Failed(failure) => failure
                .block_cause()
                .is_some_and(|cause| self.on_block(cause, choice, how) == Action::MoveToBrowser),
            _ => false,
        }
    }

    /// The handler request of the attempt on `tier`, its page `page_id`,
    /// its request's own document answered `response`.
    fn params(
        &self,
        tier: FetchTier,
        page_id: PageId,
        response: Option<PageResponse>,
    ) -> CrawlRequestHandleParams {
        build_handle_params(self.run, self.leased, self.session, tier, page_id, response)
    }

    pub(super) fn hook_target(&self) -> hook_call::HookTarget<'_> {
        hook_call::HookTarget {
            run: self.run,
            context: self.context,
            leased: self.leased,
            lease: self.lease,
            hooks: self.hooks,
            hand_over: self.hand_over,
        }
    }

    /// The attempt through the Hooks in code of each of `stages` in turn
    /// ([`hook_call::ended_in_stage`]): `None` once every call returned,
    /// else how the first that did not ended the attempt. Stages before a
    /// request then take its Permit, in a crawl that takes it after them
    /// ([`On::permitted`]).
    async fn ended_in(
        &self,
        stages: &[CrawlHookStage],
        stage_ctx: hook_call::StageContext<'_>,
    ) -> Option<Answer> {
        let release_admission = stages.contains(&CrawlHookStage::BeforeRequest)
            && (self.permit.is_some() || self.hooks.before_request());
        let released = release_admission && self.hand_over.fetch_admission.give_back();
        for stage in stages {
            if *stage == CrawlHookStage::BeforeRequest {
                let previous_error = if self.leased.attempt > 1 && self.hooks.before_request() {
                    let id = self.leased.crawl_request.id.clone();
                    self.run
                        .state()
                        .read(move |connection| {
                            crate::work_items::last_attempt_error(connection, &id)
                        })
                        .await
                        .ok()
                        .flatten()
                } else {
                    None
                };
                let ctx = hook_call::StageContext {
                    previous_error: previous_error.as_ref(),
                    ..stage_ctx
                };
                match Box::pin(hook_call::before_request(self.hook_target(), ctx)).await {
                    Ok(Some(changes)) => *self.before_request.lock().await = Some(changes),
                    Ok(None) => {}
                    Err(ended) => return Some(ended),
                }
            } else {
                let before = self.before_request.lock().await.clone();
                let page_stage_ran = stage_ctx.settings_hooks_already_ran
                    && matches!(
                        stage,
                        CrawlHookStage::BeforeNavigation
                            | CrawlHookStage::AfterNavigation
                            | CrawlHookStage::PageReady
                    );
                let ctx = hook_call::StageContext {
                    settings_hooks_already_ran: page_stage_ran,
                    ..stage_ctx
                };
                if let Some(ended) = Box::pin(hook_call::ended_in_stage(
                    self.hook_target(),
                    before,
                    stage,
                    ctx,
                ))
                .await
                {
                    return Some(ended);
                }
            }
        }
        if stages.contains(&CrawlHookStage::BeforeRequest) {
            if let Some(ended) = self.permitted().await {
                return Some(ended);
            }
            if released {
                return self.reacquire_fetch_admission().await;
            }
        }
        None
    }

    /// Runs `after_response` and optional `after_navigation` Hooks after the
    /// fetch completed, applying any `{ body }` replacement returned by
    /// `after_response` to `tiers`' page and returning updated [`PageFacts`]
    /// when a served page's body changed (ADR 0104).
    async fn ended_in_after(
        &self,
        tiers: &FetchTiers,
        stages: &[CrawlHookStage],
        stage_ctx: hook_call::StageContext<'_>,
    ) -> Result<Option<PageFacts>, Answer> {
        let mut updated_facts: Option<PageFacts> = None;
        for stage in stages {
            let before = self.before_request.lock().await.clone();
            if *stage == CrawlHookStage::AfterResponse {
                let ctx = hook_call::StageContext {
                    settings_hooks_already_ran: false,
                    ..stage_ctx
                };
                if let Some(facts) = Box::pin(hook_call::after_response(
                    self.hook_target(),
                    before,
                    ctx,
                    tiers,
                ))
                .await?
                {
                    updated_facts = Some(facts);
                }
            } else {
                let page_stage_ran = stage_ctx.settings_hooks_already_ran
                    && matches!(
                        stage,
                        CrawlHookStage::BeforeNavigation
                            | CrawlHookStage::AfterNavigation
                            | CrawlHookStage::PageReady
                    );
                let ctx = hook_call::StageContext {
                    response: updated_facts
                        .as_ref()
                        .and_then(|facts| facts.response.as_ref())
                        .or(stage_ctx.response),
                    settings_hooks_already_ran: page_stage_ran,
                    ..stage_ctx
                };
                if let Some(ended) = Box::pin(hook_call::ended_in_stage(
                    self.hook_target(),
                    before,
                    stage,
                    ctx,
                ))
                .await
                {
                    return Err(ended);
                }
            }
        }
        if let Some(facts) = &updated_facts {
            *self.document.lock().await = facts.response.clone().map(|response| Document {
                response,
                forwarded: facts.forwarded,
            });
        }
        Ok(updated_facts)
    }

    /// The crawl request and hand-over with any `before_request` Hook plain
    /// headers and Secret-placeholder `secret_headers` applied (never
    /// resolved values); borrows the leased request without cloning when no
    /// `before_request` Hook ran.
    pub(super) async fn effective_request(
        &self,
        hand_over: &Arc<HandOver>,
    ) -> (
        std::borrow::Cow<'_, goodfetch_protocol::foxhound::crawl::CrawlRequest>,
        Option<goodfetch_frontier::ParsedUrl>,
        Arc<HandOver>,
    ) {
        let guard = self.before_request.lock().await;
        let Some(changes) = guard.as_ref() else {
            let hand_over = if self.leased.secret_headers.is_empty() {
                Arc::clone(hand_over)
            } else {
                let updated =
                    Arc::new(hand_over.with_secret_headers(self.leased.secret_headers.clone()));
                self.attempt_pages.update_hand_over(Arc::clone(&updated));
                updated
            };
            return (
                std::borrow::Cow::Borrowed(&self.leased.crawl_request),
                self.leased.url.clone(),
                hand_over,
            );
        };
        let mut request = self.leased.crawl_request.clone();
        let parsed_url = if let Some(url) = &changes.url {
            url.as_str().clone_into(&mut request.url);
            Some(url.clone())
        } else {
            self.leased.url.clone()
        };
        request.headers = changes.headers.clone();
        let hand_over = if changes.secret_headers.is_empty() {
            Arc::clone(hand_over)
        } else {
            let updated = Arc::new(hand_over.with_secret_headers(changes.secret_headers.clone()));
            self.attempt_pages.update_hand_over(Arc::clone(&updated));
            updated
        };
        (std::borrow::Cow::Owned(request), parsed_url, hand_over)
    }

    /// The attempt's handler request `params`, once its page-ready Hooks
    /// returned ([`handled`]); else how the first that did not ended it.
    async fn page_ready(&self, params: &CrawlRequestHandleParams) -> Answer {
        struct ActiveGuard<'a>(&'a WorkItemLease);
        impl Drop for ActiveGuard<'_> {
            fn drop(&mut self) {
                self.0.clear_active_page();
            }
        }
        let browser_navigated = matches!(params.tier, FetchTier::Browser | FetchTier::LightBrowser);
        if let Some(ended) = self
            .ended_in(
                &[CrawlHookStage::PageReady],
                hook_call::StageContext {
                    tier: Some(&params.tier),
                    page: Some(hook_call::CallingPage::new(
                        &params.page_id,
                        &params.session.id,
                    )),
                    settings_hooks_already_ran: browser_navigated,
                    ..hook_call::StageContext::default()
                },
            )
            .await
        {
            return ended;
        }
        let keeps_responses = self
            .hand_over
            .kept_config
            .as_ref()
            .is_some_and(|config| !config.is_empty());
        self.lease.set_active_page(
            params.page_id.clone(),
            params.tier.clone(),
            params.crawl_request.label.clone(),
            keeps_responses,
        );
        let _active = ActiveGuard(self.lease);
        let _ = self.handler_ran.set(());
        let answer = handled(
            self.run,
            self.context,
            self.code_free,
            params,
            self.sent_at,
            self.lease,
        )
        .await;
        if self.feed_staging.is_some() {
            Box::pin(self.maybe_stage_feed_rows(params, answer)).await
        } else {
            answer
        }
    }

    /// Stages feed rows into the configured `crawl.feed_dataset` right after
    /// `handled` succeeds on a feed response, bounded by the attempt's lease.
    async fn maybe_stage_feed_rows(
        &self,
        params: &CrawlRequestHandleParams,
        answer: Answer,
    ) -> Answer {
        let Some(feed_staging) = self.feed_staging else {
            return answer;
        };
        let Answer::Handled(ref handled_answer) = answer else {
            return answer;
        };
        if handled_answer.skipped.is_some() {
            return answer;
        }
        let Some(response) = params.response.as_ref() else {
            return answer;
        };
        let Some(content_type) = response
            .headers
            .get("content-type")
            .or_else(|| {
                response
                    .headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                    .map(|(_, v)| v)
            })
            .map(String::as_str)
        else {
            return answer;
        };
        if !crate::feed_staging::is_feed_content_type(content_type) {
            return answer;
        }
        let parent_url = if response.url.is_empty() {
            params.crawl_request.url.as_str()
        } else {
            response.url.as_str()
        };
        let request = crate::feed_staging::FeedStageRequest {
            run_id: &params.run_id,
            crawl_request_id: &params.crawl_request.id,
            lease_epoch: params.lease_epoch,
            label: &params.crawl_request.label,
            page_id: &params.page_id,
            parent_url,
            content_type,
            encoding: response.encoding.as_deref(),
            target: &feed_staging.target,
        };
        let owner = self.run.identity().owner();
        let work = self.run.identity().metrics().counted_work();
        tokio::select! {
            biased;
            _ = self.lease.ended() => Answer::LeaseEnded,
            staged = crate::feed_staging::stage_feed_rows(
                owner,
                work,
                &feed_staging.source,
                &request,
                |dataset, records| async {
                    crate::push::stage(
                        &params.run_id,
                        &params.crawl_request.id,
                        params.lease_epoch,
                        dataset,
                        records,
                        &feed_staging.crawls,
                    )
                    .await
                },
            ) => match staged {
                Ok(_) => answer,
                Err(error) => failed(&error),
            },
        }
    }

    /// The attempt on the `http` tier: its run there ([`On::on_http`]),
    /// escalated to the browser at the first call the tier cannot serve
    /// under `auto`, in the same attempt, the first answer discarded
    /// ([`On::escalate`]).
    /// Answers how it ended. On `discovered_api`, its page replays
    /// `plan`'s calls.
    async fn http(&self, tiering: &Tiering, http: &HttpTier, fetch: HttpFetch<'_>) -> Answer {
        let choice = fetch.choice;
        // Lightpanda sends a bodiless `GET` alone: under `auto` any other
        // request goes to the browser before it is sent (issue 2471).
        if choice.tier == FetchTier::LightBrowser
            && choice.forced.is_none()
            && let Some(call) = light_browser_unsent(&self.leased.crawl_request)
        {
            return Box::pin(self.escalate(tiering, choice, call)).await;
        }
        let run = match self.on_http(tiering, http, fetch, Chosen::AsChosen).await {
            Ok(ran) => ran,
            Err(ended) => return ended,
        };
        match run.escalated {
            // The first answer, whatever it says, is discarded.
            Some(call) if !run.answer.unanswered() => {
                // The browser's run takes a whole lease of its own, and
                // stages anew: what the first run staged goes with it.
                self.lease.renew(self.lease.length());
                drop(self.lease.restage());
                Box::pin(self.escalate(tiering, choice, call)).await
            }
            // A Challenge the program's code named moves as one the rules
            // found does; an IP block it named on the transport is decided
            // as one they found is, the answer standing.
            None if self.moves(&run.answer, choice, Chosen::AsChosen) => {
                self.lease.renew(self.lease.length());
                drop(self.lease.restage());
                Box::pin(self.escalate(tiering, choice, BLOCKED)).await
            }
            _ => {
                self.lessons.note_if(!run.answer.unanswered(), run.lesson);
                run.answer
            }
        }
    }

    /// The request run again on the browser, escalated at `call` from a
    /// run as `choice` says: in the attempt's Session when it sends from
    /// its browser (`fetch.http_from: browser`), else in a Session whose
    /// client is its browser, drawn for it from its Label's pool, which
    /// carries nothing of the first (#2416). A failed answer, retried, when
    /// the crawl ended before that Session was drawn.
    /// Re-reserves a body slot under `all_bodies` before an escalated browser
    /// fetch runs (after the HTTP page already dropped its settled bytes),
    /// without holding a browser-page place while waiting.
    pub(super) async fn reserve_for_escalation(&self) -> Option<Answer> {
        tokio::select! {
            biased;
            _ = self.lease.ended() => Some(Answer::LeaseEnded),
            () = self.hand_over.attempt_bytes.reserve_slot() => None,
        }
    }

    async fn escalate(&self, tiering: &Tiering, choice: &TierChoice, call: &'static str) -> Answer {
        if let Some(ended) = self.reserve_for_escalation().await {
            return ended;
        }
        let how = Chosen::Escalated(call);
        let escalating = match &tiering.escalating {
            Some(escalating) if self.sends_from == SendsFrom::Transport => escalating,
            _ => {
                return self
                    .browser(&tiering.tiers, choice, how, tiering.blocking_off)
                    .await;
            }
        };
        // Its page needs a browser-page place, which it waits for before
        // its Session is drawn, so the draw may open one for it (#2178).
        self.in_flight.lock().await.session_open_began(
            self.run,
            &self.leased.crawl_request.id,
            &self.leased.waiting.key,
        );
        let place = self
            .run
            .governor()
            .share()
            .admit(WorkKind::BrowserPage)
            .await;
        // The loop answers from memory, at once: the attempt waits for it
        // whatever its lease, so the Session it draws is always settled.
        let drawn = escalating
            .asking
            .escalated(Escalated {
                attempt: self.leased.attempt_key().owned(),
                labels: std::sync::Arc::clone(&escalating.labels),
                pool: escalating.pool.clone(),
                domain_key: self.leased.waiting.key.clone(),
                host: goodfetch_frontier::host_of(&self.leased.crawl_request.url).to_owned(),
                settings: escalating.settings,
                now: self.run.identity().clock().wall(),
                place: HeldPlace::holding(place),
            })
            .await;
        self.in_flight
            .lock()
            .await
            .session_open_ended(self.run, &self.leased.crawl_request.id);
        let Ok(drawn) = drawn else {
            return Answer::failed(AttemptFailure::named(
                NAVIGATION_FAILED.name,
                true,
                "The crawl ended before a browser Session was drawn for the escalated request, so it was not fetched again."
                    .to_owned(),
            ));
        };
        // An attempt escalates once, so nothing was set before.
        let exempt = drawn.status == PoolStatus::Exempt;
        let holds_login = drawn.holds_login;
        let (session, in_browser) = self
            .escalated_to
            .get_or_init(|| (drawn.session, drawn.in_browser));
        if drawn.status == PoolStatus::Reserved {
            return reserved_session(session);
        }
        On {
            session,
            in_browser,
            sends_from: SendsFrom::Browser,
            exempt,
            holds_login,
            ..*self
        }
        .browser(&tiering.tiers, choice, how, tiering.blocking_off)
        .await
    }

    /// The client the Session was drawn for (`AttemptPlan::sends_from`)
    /// on the Run's HTTP tier `http`: the hop page of its browser, or its
    /// own transport, keeping its cookies.
    fn client(&self, tiers: &FetchTiers, http: &HttpTier) -> HttpTier {
        match self.sends_from {
            SendsFrom::Browser => tiers.in_browser(
                http,
                self.run.identity(),
                self.in_browser,
                self.hand_over,
                self.context,
            ),
            SendsFrom::Transport => http.keeping_cookies_of(&self.session.id),
        }
    }

    /// Where a sample's `http` run, or a race's first request, is sent
    /// from, on the Run's HTTP tier as it sends there: the Session drawn
    /// for it from the transport when there is one, else the attempt's own
    /// on `http`; a failed answer when that Session's tier could not be
    /// built.
    fn sent_from<'s>(
        &'s self,
        tiering: &'s Tiering,
        http: &'s HttpTier,
    ) -> Result<(On<'s>, &'s HttpTier), Answer> {
        let Some(sample) = &tiering.transport else {
            return Ok((*self, http));
        };
        let Some(http) = &sample.http else {
            return Err(Answer::failed(AttemptFailure::named(
                NAVIGATION_FAILED.name,
                true,
                "The crawl's HTTP tier could not be built for the Session drawn to send the request from its own transport, so the request was not fetched."
                    .to_owned(),
            )));
        };
        Ok((
            On {
                session: &sample.session,
                in_browser: &sample.in_browser,
                http: Some(http),
                sends_from: SendsFrom::Transport,
                exempt: false,
                ..*self
            },
            http,
        ))
    }

    /// One-shot blocking-off browser wall probe for a forced `http`,
    /// `browser_fetch` or `light_browser` tier (ADR 0048; issue 1638).
    ///
    /// Navigates once with Filter-list blocking off so the Consent prompt
    /// runner sees any consent wall. An unapproved wall outside
    /// `wall_domains` records `ForcedOutcome::Walled` and fails the attempt
    /// with `consent_required`; otherwise closes the probe page, records
    /// `ForcedOutcome::Clear`, and runs the request on the forced tier. If no
    /// browser can start, falls back to the forced tier with
    /// `no_wall_test: true` in Provenance.
    async fn forced_probe(
        &self,
        tiering: &Tiering,
        http: &HttpTier,
        sample: &ForcedSample,
    ) -> (Answer, Option<(ForcedSample, ForcedOutcome)>, bool) {
        // A forced `light_browser` request that Lightpanda cannot send
        // (non-GET method, body, or custom headers) must fail with
        // `browser_required` before sending anything to the site (issue 2471).
        if sample.choice.tier == FetchTier::LightBrowser
            && light_browser_unsent(&self.leased.crawl_request).is_some()
        {
            let (sender, sent_on) = match self.sent_from(tiering, http) {
                Ok(sender) => sender,
                Err(answer) => return (answer, None, false),
            };
            let answer = sender
                .http(
                    tiering,
                    sent_on,
                    HttpFetch {
                        choice: served_as(&sample.choice),
                        plan: None,
                        no_wall_test: false,
                    },
                )
                .await;
            return (answer, None, tiering.transport.is_some());
        }
        if let Err(answer) = self.check_browser_start().await {
            return (answer, None, false);
        }
        let opened = self
            .open_browser_page(
                &tiering.tiers,
                self.hand_over,
                &self.leased.crawl_request,
                true,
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
            Err(Unserved { answer, .. }) if is_consent_wall(&answer) => {
                if self.wall_allowed() {
                    (
                        Some((sample.clone(), ForcedOutcome::Clear { replay: None })),
                        false,
                    )
                } else {
                    return (answer, Some((sample.clone(), ForcedOutcome::Walled)), false);
                }
            }
            Err(Unserved { answer, .. })
                if browser_could_not_start(&answer) || is_non_consent_block(&answer) =>
            {
                (None, true)
            }
            Err(Unserved { answer, .. }) => return (answer, None, false),
        };
        self.lease.renew(self.lease.length());
        let (sender, sent_on) = match self.sent_from(tiering, http) {
            Ok(sender) => sender,
            Err(answer) => return (answer, outcome, false),
        };
        let answer = sender
            .http(
                tiering,
                sent_on,
                HttpFetch {
                    choice: served_as(&sample.choice),
                    plan: None,
                    no_wall_test,
                },
            )
            .await;
        (answer, outcome, tiering.transport.is_some())
    }

    /// One-shot blocking-off browser sample for a forced `discovered_api`
    /// tier (ADRs 0020 and 0048; issue 1638): runs the handler on a
    /// blocking-off browser page capturing JSON calls to infer the replay
    /// plan while also running the consent wall test when `consent.handling`
    /// is not `off`.
    async fn forced_sample(
        &self,
        tiering: &Tiering,
        http: &HttpTier,
        sample: &ForcedSample,
    ) -> (Answer, Option<(ForcedSample, ForcedOutcome)>) {
        let limits = Limits::of_run(self.run.identity().settings());
        let capture = Capture::under(limits);
        let browser = self
            .browser_run(
                &tiering.tiers,
                &BROWSER,
                Chosen::Sample(None),
                Some(&capture),
                true,
            )
            .await;
        if is_consent_wall(&browser.answer) {
            if self.wall_allowed() {
                self.lease.renew(self.lease.length());
                drop(self.lease.restage());
                let answer = self
                    .http(
                        tiering,
                        http,
                        HttpFetch {
                            choice: &sample.choice,
                            plan: None,
                            no_wall_test: false,
                        },
                    )
                    .await;
                return (
                    answer,
                    Some((sample.clone(), ForcedOutcome::Clear { replay: None })),
                );
            }
            return (
                browser.answer,
                Some((sample.clone(), ForcedOutcome::Walled)),
            );
        }
        if browser.answer.unanswered() {
            return (browser.answer, None);
        }
        let replay = self
            .leased
            .parsed_url(self.run.identity().metrics().counted_work())
            .and_then(|document| {
                let calls = capture.calls();
                let plan = infer_plan(document.as_url(), &calls);
                tracing::debug!(
                    run_id = %self.run.identity().id(),
                    work_item = %self.leased.crawl_request.id,
                    calls = calls.len(),
                    ?plan,
                    "a forced discovered_api browser sample's calls were read as a plan"
                );
                plan
            })
            .map(|plan| Replay {
                plan,
                from: crate::tier_choice::sends_from(&sample.choice),
            });
        (
            browser.answer,
            Some((sample.clone(), ForcedOutcome::Clear { replay })),
        )
    }

    /// A sample of the crawl's sample comparison: its run on `http`, sent
    /// from the Session drawn for it when its Label sends its HTTP from the
    /// transport (`fetch.http_from`), else from the attempt's, then, unless
    /// that run ended the attempt, its run on `browser` under a whole lease
    /// of its own, whose answer is the attempt's, matched or not. Answers
    /// it and how the two runs weighed once the browser's answered: what each run
    /// staged, the Records it pushed then those of its answer and the
    /// requests it enqueued, before any Hook (ADR 0103), the URL each ended
    /// on and the encoding each read in (ADRs 0118 and 0119). A browser run
    /// that met a consent wall keeps its Label on `browser` (ADR 0048).
    /// When `browser_fetch` (`fetch.http_from: learned`), a sample whose
    /// `http` run differed runs once more on `browser_fetch`, and one whose
    /// replay differed from the transport replays once more from the
    /// browser ([`Self::replays`]).
    /// Converts an `IpBlock` or `response_not_ok` failure from a sample's
    /// initial HTTP run into an unhandled `HttpRun` so the sample falls through
    /// to `browser_sample()` and `aside()` without running the handler on the
    /// rejected response. For an exempt Session (`exempt == true`, ADR 0056),
    /// any retiring Block cause (`challenge`, `captcha`, `rate_limit`,
    /// `ip_block`) also falls through to `browser_sample()` so the browser can
    /// raise a Human pause on the first request. If the browser also receives a
    /// rejected status, `browser_sample()` ends with that failure and no tier
    /// is learned.
    fn sample_http_failure_fallback(answer: Answer, exempt: bool) -> Result<HttpRun, Answer> {
        if matches!(
            &answer,
            Answer::Failed(f)
                if f.block_cause() == Some(&BlockCause::IpBlock)
                    || f.code == RESPONSE_NOT_OK.name
                    || (exempt && f.block_cause().is_some_and(BlockCause::retires_session))
        ) {
            Ok(HttpRun {
                answer,
                escalated: None,
                document: true,
                encoding: None,
                url: None,
                removed_fields: RemovedFields::EMPTY,
                lesson: None,
            })
        } else {
            Err(answer)
        }
    }

    async fn sample(
        &self,
        tiering: &Tiering,
        http: &HttpTier,
        browser_fetch: bool,
    ) -> (Answer, Option<(Weighed, bool)>) {
        let (sender, sent_on) = match self.sent_from(tiering, http) {
            Ok(sender) => sender,
            Err(answer) => return (answer, None),
        };
        let run = match sender
            .on_http(
                tiering,
                sent_on,
                HttpFetch::plain(&SAMPLED),
                Chosen::Sample(None),
            )
            .await
            .or_else(|answer| Self::sample_http_failure_fallback(answer, self.exempt))
        {
            Ok(ran) => ran,
            Err(answer) => return (answer, None),
        };
        // A page holding no document has nothing to compare, and the
        // browser would hold none either (ADR 0119): its answer stands.
        if run.answer.unanswered() || !run.document {
            return (run.answer, None);
        }
        // A Challenge its handler named moves the domain to the browser,
        // where the sample's browser run then serves the request.
        self.moves(&run.answer, &SAMPLED, Chosen::Sample(None));
        self.lease.renew(self.lease.length());
        let cheaper = self.lease.restage();
        let light = match self.light_sampled(tiering, http).await {
            Ok(light) => light,
            Err(ended) => return (ended, None),
        };
        let (browser, chosen_staged, capture, blocking_off) =
            match self.browser_sample(tiering, run.escalated).await {
                Ok(chosen) => chosen,
                Err(ended) => return (ended, None),
            };
        let browser_enqueues = chosen_staged
            .as_ref()
            .map(crate::staging::SetAside::enqueues)
            .unwrap_or_default();
        let browser_pushed = chosen_staged
            .as_ref()
            .map_or(&[][..], crate::staging::SetAside::records);
        let weighed = match &browser.answer {
            Answer::Failed(failure)
                if failure.block_cause() == Some(&BlockCause::ConsentRequired) =>
            {
                Some(Weighed::Walled)
            }
            Answer::Handled(CrawlRequestHandled { skipped: None, .. }) => {
                let not_compared = self.not_compared();
                let browser_run = StagedRun {
                    pushed: browser_pushed,
                    enqueues: &browser_enqueues,
                    ended_at: browser.ended_at.as_deref(),
                    encoding: browser.encoding.as_deref(),
                };
                if matches_browser(&run, &cheaper, &browser_run, not_compared) {
                    Some(Weighed::Matched)
                } else {
                    let light = light.as_ref().is_some_and(|(light, staged)| {
                        matches_browser(light, staged, &browser_run, not_compared)
                    });
                    // `discovered_api` serves the document `http` did, so
                    // its run can only differ from that one where `http`
                    // escalated at a call only it serves: a network wait.
                    let replayed = match run.escalated {
                        Some(call)
                            if tier_serves(call, &FetchTier::DiscoveredApi)
                                && !tier_serves(call, &FetchTier::Http) =>
                        {
                            Box::pin(self.replays(ReplayArgs {
                                tiering,
                                sender: &sender,
                                sent_on,
                                http,
                                browser_fetch,
                                capture: &capture,
                                browser: &browser_run,
                            }))
                            .await
                        }
                        _ => None,
                    };
                    let fetch = browser_fetch
                        && Box::pin(self.aside(tiering, http, &FETCHED, None, &browser_run)).await;
                    Some(Weighed::Differed(Between {
                        api: replayed,
                        fetch,
                        light,
                    }))
                }
            }
            _ => None,
        };
        if let Some(staged) = chosen_staged {
            self.lease.put_back(staged);
        }
        (
            browser.answer,
            weighed.map(|weighed| (weighed, blocking_off)),
        )
    }

    /// The sample's browser run(s), comparing Filter-list blocking on against
    /// blocking off whenever the lists touched the blocking-on run (ADRs 0047
    /// and 0052; issue 1637). Answers the committing browser attempt, its
    /// set-aside staging (kept without cloning Records), its captured calls,
    /// and whether the Label keeps blocking off.
    async fn browser_sample(
        &self,
        tiering: &Tiering,
        escalated: Option<&'static str>,
    ) -> Result<(BrowserRun, Option<crate::staging::SetAside>, Capture, bool), Answer> {
        let limits = Limits::of_run(self.run.identity().settings());
        if tiering.blocking_off {
            let capture = Capture::under(limits);
            let browser = self
                .browser_run(
                    &tiering.tiers,
                    &BROWSER,
                    Chosen::Sample(escalated),
                    Some(&capture),
                    true,
                )
                .await;
            let staged = self.lease.set_aside();
            if browser.answer.unanswered() {
                return Err(browser.answer);
            }
            return Ok((browser, staged, capture, true));
        }
        let capture_on = Capture::under(limits);
        let browser_on = self
            .browser_run(
                &tiering.tiers,
                &BROWSER,
                Chosen::Sample(escalated),
                Some(&capture_on),
                false,
            )
            .await;
        let on_staged = self.lease.set_aside();
        if browser_on.answer.unanswered() {
            return Err(browser_on.answer);
        }
        let facts = browser_on.sample_facts;
        let wall_allowed = self.wall_allowed();
        let all_wall_scripts = wall_allowed
            && facts.lists_blocked > 0
            && facts.lists_blocked == facts.lists_blocked_wall;
        if facts.lists_blocked == 0 || all_wall_scripts {
            return Ok((browser_on, on_staged, capture_on, false));
        }
        self.lease.renew(self.lease.length());
        let capture_off = Capture::under(limits);
        let browser_off = self
            .browser_run(
                &tiering.tiers,
                &BROWSER,
                Chosen::Sample(escalated),
                Some(&capture_off),
                true,
            )
            .await;
        let off_staged = self.lease.set_aside();
        if browser_off.answer.unanswered() {
            return Err(browser_off.answer);
        }
        let differs = blocking_differs(
            BrowserSample {
                run: &browser_on,
                staged: on_staged.as_ref(),
            },
            BrowserSample {
                run: &browser_off,
                staged: off_staged.as_ref(),
            },
            self.not_compared(),
            wall_allowed,
        );
        if differs {
            Ok((browser_off, off_staged, capture_off, true))
        } else {
            *self.document.lock().await = browser_on.document.clone();
            Ok((browser_on, on_staged, capture_on, false))
        }
    }

    /// Whether this request's host is covered by the Run's `wall_domains`
    /// allowance (and not in `wall_denied_domains`; ADR 0052).
    fn wall_allowed(&self) -> bool {
        let Some(settings) = self.run.identity().settings() else {
            return false;
        };
        let host = goodfetch_frontier::host_of(&self.leased.crawl_request.url);
        WallAllowance::of(settings.resolved()).allows(host, false)
    }

    /// A sample's runs on `discovered_api`, after its browser's: the calls
    /// the browser's page made, `capture`, read as a plan and replayed for
    /// the same request ([`Self::aside`]; ADRs 0020 and 0103), from
    /// `sender`, the Session its `http` run was sent from, over `sent_on`,
    /// and, where `browser_fetch` (`fetch.http_from: learned`) and that
    /// replay left from the transport and differed, once more from the hop
    /// page of the attempt's own browser Session, over `http` (#2420).
    /// Answers the plan and the client of the first run that staged what
    /// the browser's run `browser` did; `None` when the calls follow no
    /// plan or every run differed, escalated or failed.
    async fn replays(&self, args: ReplayArgs<'_>) -> Option<Replay> {
        let ReplayArgs {
            tiering,
            sender,
            sent_on,
            http,
            browser_fetch,
            capture,
            browser,
        } = args;
        let document = self
            .leased
            .parsed_url(self.run.identity().metrics().counted_work())?;
        let calls = capture.calls();
        let plan = infer_plan(document.as_url(), &calls);
        tracing::debug!(run_id = %self.run.identity().id(), work_item = %self.leased.crawl_request.id, calls = calls.len(), ?plan, "a sample's browser calls were read as a plan");
        let plan = plan?;
        let from =
            if Box::pin(sender.aside(tiering, sent_on, &REPLAYED, Some(&plan), browser)).await {
                sender.sends_from
            } else if browser_fetch
                && sender.sends_from == SendsFrom::Transport
                && Box::pin(self.aside(tiering, http, &REPLAYED, Some(&plan), browser)).await
            {
                self.sends_from
            } else {
                return None;
            };
        Some(Replay { plan, from })
    }

    /// A sample's run on `choice`, replaying `plan` where it names one,
    /// after its browser's, whose staging is set aside meanwhile and kept
    /// to commit, its own staging then discarded: on `discovered_api`
    /// ([`Self::replays`]), or on `browser_fetch` under `fetch.http_from:
    /// learned` (#2417), the same request sent from the hop page of the
    /// attempt's own browser Session. Answers whether the run staged what
    /// the browser's run `browser` did; not when it differed, escalated or
    /// failed.
    async fn aside(
        &self,
        tiering: &Tiering,
        http: &HttpTier,
        choice: &TierChoice,
        plan: Option<&ReplayPlan>,
        browser: &StagedRun<'_>,
    ) -> bool {
        let Some(browsers) = self.lease.set_aside() else {
            return false;
        };
        self.lease.renew(self.lease.length());
        let ran = self
            .on_http(
                tiering,
                http,
                HttpFetch {
                    choice,
                    plan,
                    no_wall_test: false,
                },
                Chosen::Sample(None),
            )
            .await;
        let staged = self.lease.restage();
        self.lease.put_back(browsers);
        ran.is_ok_and(|run| matches_browser(&run, &staged, browser, self.not_compared()))
    }

    /// Where the Run allows it, the sample's run on `light_browser`, before
    /// the browser, whose run stages what commits; `None` where it is not
    /// allowed, cannot send the request or failed, and the answer that
    /// ends the attempt where its lease ended or its client left.
    async fn light_sampled(
        &self,
        tiering: &Tiering,
        http: &HttpTier,
    ) -> Result<Option<(HttpRun, SoFar)>, Answer> {
        // Lightpanda sends a bodiless `GET` alone (issue 2471).
        if !tiering.light || light_browser_unsent(&self.leased.crawl_request).is_some() {
            return Ok(None);
        }
        match self
            .on_http(
                tiering,
                http,
                HttpFetch {
                    choice: &LIGHT_SAMPLED,
                    plan: None,
                    no_wall_test: false,
                },
                Chosen::Sample(None),
            )
            .await
        {
            Ok(light) if light.answer.unanswered() => Err(light.answer),
            Ok(light) => {
                self.lease.renew(self.lease.length());
                Ok(Some((light, self.lease.restage())))
            }
            Err(ended) if ended.unanswered() => Err(ended),
            Err(_) => {
                self.lease.renew(self.lease.length());
                drop(self.lease.restage());
                Ok(None)
            }
        }
    }

    /// The fields of a Record that two runs of one attempt never hold
    /// alike, which a sample's comparison leaves out: a code-free crawl's
    /// ([`crate::code_free::NOT_COMPARED`]), none of a handler's.
    fn not_compared(&self) -> &'static BTreeSet<String> {
        static NONE: BTreeSet<String> = BTreeSet::new();
        if self.code_free.is_some() {
            &crate::code_free::NOT_COMPARED
        } else {
            &NONE
        }
    }

    /// One run on the `http` tier: its origin's robots.txt read and its
    /// document fetched under the lease, the tier recorded as `how` says,
    /// the page judged by its Label's Page check, else the Run's (ADR
    /// 0093), its lesson then noted with the Frontier unless the run is a
    /// sample's, and the handler given a page
    /// served from it, closed once it answered. A page failing its expected
    /// page under `auto` escalates at `session.page_check` without its
    /// handler running. Its Hooks in code run around it (ADR 0104): before
    /// request, and before navigation on `light_browser`, before the fetch;
    /// after response, and after navigation on `light_browser`, before
    /// anything judges the page; and page ready just before the handler.
    /// Answers the run or, when the attempt ended before its handler ran,
    /// its answer.
    #[expect(
        clippy::too_many_lines,
        reason = "single document-tier attempt lifecycle from before_request Hooks through fetch, after_response, and page_ready"
    )]
    async fn on_http(
        &self,
        tiering: &Tiering,
        http: &HttpTier,
        fetch: HttpFetch<'_>,
        how: Chosen,
    ) -> Result<HttpRun, Answer> {
        let HttpFetch {
            choice,
            plan,
            no_wall_test,
        } = fetch;
        if choice.tier == FetchTier::LightBrowser && tiering.tiers.light_uses_browser() {
            return self
                .on_light(tiering, http, choice, no_wall_test, how)
                .await;
        }
        let (run, leased) = (self.run, self.leased);
        let tiers = &tiering.tiers;
        let hand_over = self.hand_over;
        let http = &self.client(tiers, http);
        // Lightpanda navigates to the request's URL; the other tiers fetch
        // it (ADR 0104).
        let navigates = choice.tier == FetchTier::LightBrowser;
        if let Some(ended) = Box::pin(self.ended_in(
            before_fetch(navigates),
            hook_call::StageContext::before_tier(&choice.tier),
        ))
        .await
        {
            return Err(ended);
        }
        // Lightpanda cannot send headers or before_request Hook secret headers;
        // under `auto` escalate to the browser (or skip a light sample) before
        // fetching.
        if choice.tier == FetchTier::LightBrowser && choice.forced.is_none() {
            let (effective, _, effective_hand_over) = self.effective_request(hand_over).await;
            if let Some(outcome) = light_browser_unsent_auto(&effective, &effective_hand_over, how)
            {
                return outcome;
            }
        }
        let (served, mut facts) = self
            .document(tiering, http, choice, hand_over)
            .await
            .map_err(|Unserved { answer, redirects }| {
                // A sample's runs and revisits teach nothing (ADR 0005, ADR 0139).
                if !matches!(how, Chosen::Sample(_)) && !self.leased.is_revisit {
                    self.lessons.skipped(&redirects);
                }
                answer
            })?;
        // `served` is held until its handler answered: an attempt abandoned
        // while its handler runs, as an abort abandons it, closes its page
        // as it drops, so the page never holds the Run's handles past the
        // Run.
        let page_id = served.page_id().clone();
        *self.document.lock().await = facts.response.clone().map(|response| Document {
            response,
            forwarded: facts.forwarded,
        });
        *self.response_origin.lock().await = facts.origin.clone();
        // Its after-response Hooks see the response before anything judges
        // it; an attempt they end closes its page as `served` drops.
        let after = after_fetch(facts.response.is_some(), navigates);
        let after_ctx = hook_call::StageContext::after_fetch(
            &choice.tier,
            facts.response.as_ref(),
            hook_call::CallingPage::new(&page_id, &self.session.id),
            false,
        );
        if let Some(updated) = Box::pin(self.ended_in_after(tiers, after, after_ctx)).await? {
            facts = updated;
        }
        // A `discovered_api` page replays its Label's calls (ADR 0020).
        if let Some(plan) = plan {
            tiers.replay_on(&page_id, plan.clone());
        }
        // Provenance names the tier that sent the document, whoever chose
        // it (ADR 0023), and the one a replay's calls are sent on (#2420).
        let recorded = TierProvenance {
            calls_sent_on: plan.map(|_| http.sent_on(FetchTier::Http)),
            ..tier_provenance(
                &TierChoice {
                    tier: http.sent_on(choice.tier.clone()),
                    ..choice.clone()
                },
                how,
            )
        };
        if let Some(ended) = self
            .ended_unhandled(EndedUnhandledArgs {
                tiering,
                page_id: &page_id,
                facts: &facts,
                choice,
                how,
                recorded: &recorded,
                no_wall_test,
            })
            .await
        {
            return ended;
        }
        if let Some(ended) = self.http_revisit_ending(&facts, choice.tier.clone(), how) {
            let _ = served.close();
            return Err(ended);
        }
        tiers.commit_cached(&page_id).await;
        let lesson = self.read_lesson(tiers, &page_id, how).await;
        self.in_flight
            .lock()
            .await
            .went_on(run, &leased.crawl_request.id, InFlightPhase::Handling);
        let PageFacts {
            response,
            not_document,
            encoding,
            ..
        } = facts;
        let url = response.as_ref().map(|response| response.url.clone());
        if let Some(ref final_url) = url {
            self.lease.set_final_url(final_url);
        }
        let params = self.params(choice.tier.clone(), page_id.clone(), response);
        let answer = self.page_ready(&params).await;
        let closed = served.close();
        let removed_fields = closed
            .as_ref()
            .map_or(RemovedFields::EMPTY, |facts| facts.removed_fields);
        let escalated = self.escalated(closed);
        Ok(HttpRun {
            answer,
            escalated,
            document: not_document.is_none(),
            encoding: encoding.map(|encoding| encoding.encoding),
            url,
            removed_fields,
            lesson,
        })
    }

    /// One run of the attempt on a live Lightpanda CDP page (`lightpanda
    /// serve`, one process per Session), driven through `goodfetch-cdp` and
    /// `goodfetch-page`'s driver and interception (issue 1653).
    async fn on_light(
        &self,
        tiering: &Tiering,
        http: &HttpTier,
        choice: &TierChoice,
        no_wall_test: bool,
        how: Chosen,
    ) -> Result<HttpRun, Answer> {
        let (run, leased, lease) = (self.run, self.leased, self.lease);
        let tiers = &tiering.tiers;
        let http = &self.client(tiers, http);
        let before_ctx = hook_call::StageContext::before_tier(&choice.tier);
        if let Some(ended) = self
            .ended_in(&[CrawlHookStage::BeforeRequest], before_ctx)
            .await
        {
            return Err(ended);
        }
        let (request, parsed_url, hand_over) = self.effective_request(self.hand_over).await;
        if choice.forced.is_none()
            && let Some(outcome) = light_browser_unsent_auto(&request, &hand_over, how)
        {
            return outcome;
        }
        let (page_id, navigated) = self
            .open_light_page(
                tiers,
                http,
                goodfetch_fetch_tier::ServeRequest {
                    request: &request,
                    parsed_url: parsed_url.as_ref(),
                },
                choice,
                &hand_over,
            )
            .await
            .map_err(|Unserved { answer, redirects }| {
                hand_over.fetch_admission.give_back();
                self.note_redirects(&redirects, how);
                answer
            })?;
        hand_over.fetch_admission.give_back();
        let light_page_id = page_id.clone();
        let served = ServedLight::new(tiers, page_id);
        if let Some(redirects) = served.check_reached(&hand_over, &navigated).await {
            self.note_redirects(&redirects, how);
            return Err(Answer::Refused(SkipReason::Duplicate));
        }
        if let Some(refused) = served.refused_type(run.identity(), leased).await {
            return Err(refused);
        }
        let after = after_fetch(navigated.response.is_some(), true);
        let after_ctx = hook_call::StageContext::after_fetch(
            &choice.tier,
            navigated.response.as_ref(),
            hook_call::CallingPage::new(&light_page_id, &self.session.id),
            true,
        );
        if let Err(ended) = self.ended_in_after(tiers, after, after_ctx).await {
            served.close().await;
            return Err(ended);
        }
        let encoding = served.read_encoding(navigated.response.as_ref());
        *self.document.lock().await = navigated.response.clone().map(|response| Document {
            response,
            forwarded: false,
        });
        let certificate_exception = navigated
            .response
            .as_ref()
            .and_then(|response| served.light_exception(&response.url));
        record_tier(RecordTierArgs {
            trace: run.trace(),
            leased,
            lease,
            tier: tier_provenance(choice, how),
            no_wall_test,
            encoding: encoding.clone(),
            certificate_exception,
            origin: None,
        })
        .await;
        if let Some(ended) = self
            .status_rejected(navigated.response.as_ref(), false)
            .await
        {
            served.close().await;
            return Err(ended);
        }
        self.finish_light_page(
            served,
            navigated.response,
            &hand_over,
            how,
            encoding.map(|encoding| encoding.encoding),
        )
        .await
    }

    async fn finish_light_page(
        &self,
        served: ServedLight<'_>,
        response: Option<goodfetch_protocol::page::PageResponse>,
        hand_over: &Arc<HandOver>,
        how: Chosen,
        encoding: Option<String>,
    ) -> Result<HttpRun, Answer> {
        let (run, leased) = (self.run, self.leased);
        self.in_flight
            .lock()
            .await
            .went_on(run, &leased.crawl_request.id, InFlightPhase::Handling);
        let url = response.as_ref().map(|r| r.url.clone());
        let params = served.handle_params(run, leased, self.session, response);
        let answer = self.page_ready(&params).await;
        let (escalated, ended_at) = (served.escalated(), served.ended_at());
        let sample_facts = served.sample_facts().await;
        let lesson = self.light_redirects_lesson(&answer, hand_over, how);
        served.close().await;
        let final_url = ended_at.or(url);
        if let Some(ref final_url) = final_url {
            self.lease.set_final_url(final_url);
        }
        Ok(HttpRun {
            answer,
            escalated,
            document: true,
            encoding,
            url: final_url,
            removed_fields: sample_facts.removed_fields,
            lesson,
        })
    }

    /// Reads what the run `how` names, its page `page_id` served and past
    /// its Page check, teaches the Frontier ([`Lessons::read`]). Only a
    /// run that may commit reads a lesson: a sample's runs on a cheaper
    /// tier are discarded for the browser's, whatever they find, so they
    /// teach nothing (ADR 0020's #768 note). The caller notes it with
    /// [`Lessons::note_if`] only when the run is not escalated or moved to
    /// the browser (issue 1775).
    async fn read_lesson(
        &self,
        tiers: &FetchTiers,
        page_id: &PageId,
        how: Chosen,
    ) -> Option<goodfetch_frontier::Lesson> {
        if matches!(how, Chosen::Sample(_)) || self.leased.is_revisit {
            return None;
        }
        self.lessons
            .read(tiers, page_id, &self.leased.crawl_request)
            .await
    }

    /// How the run `how` names on `choice` ends before its handler runs,
    /// its page `page_id` served with `facts`, by what it found of the page
    /// ([`Found`]), the page closed; `None` when its handler runs. Records
    /// the run's tier either way, `recorded`.
    async fn ended_unhandled(
        &self,
        args: EndedUnhandledArgs<'_>,
    ) -> Option<Result<HttpRun, Answer>> {
        let EndedUnhandledArgs {
            tiering,
            page_id,
            facts,
            choice,
            how,
            recorded,
            no_wall_test,
        } = args;
        let (run, leased, lease) = (self.run, self.leased, self.lease);
        let tiers = &tiering.tiers;
        match self.found(tiering, page_id, facts).await {
            Found::Unreadable(call) => {
                tiers.close(page_id);
                record_tier(RecordTierArgs {
                    trace: run.trace(),
                    leased,
                    lease,
                    tier: recorded.clone(),
                    no_wall_test,
                    encoding: None,
                    certificate_exception: None,
                    origin: facts.origin.clone(),
                })
                .await;
                let message = "The document declares no encoding and is not UTF-8: only the browser reads it.";
                return Some(Ok(escalated_unhandled(ATTEMPT_ENDED.name, message, call)));
            }
            Found::Blocked(cause, error) => {
                *self.sent_at.lock().await = Some(run.identity().clock().wall());
                tiers.close(page_id);
                record_tier(RecordTierArgs {
                    trace: run.trace(),
                    leased,
                    lease,
                    tier: recorded.clone(),
                    no_wall_test,
                    encoding: None,
                    certificate_exception: None,
                    origin: facts.origin.clone(),
                })
                .await;
                record_block(run.trace(), leased, self.session, &cause).await;
                if self.exempt
                    && (choice.forced.is_none() || choice.tier == FetchTier::BrowserFetch)
                    && !matches!(how, Chosen::Sample(_))
                    && cause.retires_session()
                {
                    return Some(Ok(escalated_unhandled(
                        BLOCKED,
                        "A retiring block on an exempt pool Session moved to the browser for a Human pause.",
                        BLOCKED,
                    )));
                }
                return Some(match self.on_block(&cause, choice, how) {
                    Action::MoveToBrowser => Ok(escalated_unhandled(
                        BLOCKED,
                        "A Challenge met on a tier short of the browser moved the request there.",
                        BLOCKED,
                    )),
                    Action::Sample | Action::Blocked => Err(failed(&error)),
                });
            }
            Found::Readable => {}
        }
        record_tier(RecordTierArgs {
            trace: run.trace(),
            leased,
            lease,
            tier: recorded.clone(),
            no_wall_test,
            encoding: facts.encoding.clone(),
            certificate_exception: facts.certificate_exception.clone(),
            origin: facts.origin.clone(),
        })
        .await;
        if matches!(
            facts.origin,
            Some(goodfetch_protocol::foxhound::provenance::ResponseOrigin::ResponseCache { .. })
        ) {
            let _ = self.run.charging().reclassify_request_as_cache_hit().await;
        }
        if let Some(ended) = self
            .reject_readable_page(facts, choice.tier.clone(), how)
            .await
        {
            tiers.close(page_id);
            return Some(Err(ended));
        }
        self.judge_unhandled(tiering, page_id, facts, choice, how)
            .await
    }

    async fn reject_readable_page(
        &self,
        facts: &PageFacts,
        tier: FetchTier,
        how: Chosen,
    ) -> Option<Answer> {
        if let Some(ended) = self.revisit_gone(facts.response.as_ref().map(|r| r.status), tier, how)
        {
            return Some(ended);
        }
        self.status_rejected(facts.response.as_ref(), facts.forwarded)
            .await
    }

    /// Judges a served non-browser page against its Page check (and, on a
    /// resumed Session's first page with `revalidate: true`, escalates a login
    /// page or built-in login redirect to the browser recovery ladder; #2393).
    async fn judge_unhandled(
        &self,
        tiering: &Tiering,
        page_id: &PageId,
        facts: &PageFacts,
        choice: &TierChoice,
        how: Chosen,
    ) -> Option<Result<HttpRun, Answer>> {
        let tiers = &tiering.tiers;
        let page_check = tiering
            .page_check
            .clone()
            .or_else(|| run_page_check(self.run.identity()));
        match judged_with(tiering, page_id, page_check.as_ref()).await {
            Some(Judged::Passed) | None => {
                // On the first page after a resume (`revalidate: true`), if no
                // `session.page_check` is declared (and it is not explicitly
                // `off`) and the Session holds a login, check ADR 0006's
                // built-in login redirect detector and escalate to the browser
                // recovery ladder. When `revalidate` is `false` or a non-browser
                // tier is forced (including `fetch.strict_http`), never escalate
                // (#2393).
                if self.session.revalidate
                    && (choice.forced.is_none() || choice.tier == FetchTier::BrowserFetch)
                    && !matches!(how, Chosen::Sample(_))
                    && page_check.is_none()
                    && self.holds_login
                    && (facts.response.as_ref().is_some_and(|response| {
                        goodfetch_fetch_tier::is_login_redirect(
                            &self.leased.crawl_request.url,
                            &response.url,
                        )
                    }) || tiers.has_login_password_input(page_id).await)
                {
                    tiers.close(page_id);
                    let message = "The resumed Session reached a login page on a tier short of the browser and escalates to the recovery ladder.";
                    return Some(Ok(escalated_unhandled(
                        LOGGED_OUT.name,
                        message,
                        PAGE_CHECK_CALL,
                    )));
                }
                None
            }
            Some(Judged::Failed(error))
                if self.session.revalidate
                    && (choice.forced.is_none() || choice.tier == FetchTier::BrowserFetch)
                    && !matches!(how, Chosen::Sample(_))
                    && error.code() == LOGGED_OUT.name =>
            {
                tiers.close(page_id);
                let message = "The resumed Session reached a login page on a tier short of the browser and escalates to the recovery ladder.";
                Some(Ok(escalated_unhandled(
                    LOGGED_OUT.name,
                    message,
                    PAGE_CHECK_CALL,
                )))
            }
            Some(Judged::Failed(error)) => {
                tiers.close(page_id);
                Some(Err(failed(&error)))
            }
            Some(Judged::Escalated) => {
                tiers.close(page_id);
                // Its handler never ran: the run escalates at the Page
                // check, and the caller runs the request in the browser.
                let message = "The page failed its expected page on a tier short of the browser.";
                Some(Ok(escalated_unhandled(
                    PAGE_CHECK_FAILED,
                    message,
                    PAGE_CHECK_CALL,
                )))
            }
        }
    }

    /// What an attempt finds of its served page `page_id`, whose `facts` it
    /// read as it was served, before the Frontier learns from it or its
    /// handler runs, checked in one order on every document tier, a tier
    /// race's first request included ([`Found`]).
    async fn found(&self, tiering: &Tiering, page_id: &PageId, facts: &PageFacts) -> Found {
        if let Some(call) = facts.escalated {
            return Found::Unreadable(call);
        }
        if let Some((block, error)) = tiering.tiers.block(page_id).await {
            let checks_the_browser = block.checks_the_browser();
            let cause = BlockCause::from(block.cause);
            if checks_the_browser
                || matches!(
                    cause,
                    BlockCause::IpBlock
                        | BlockCause::RateLimit
                        | BlockCause::PaymentRequired
                        | BlockCause::ConsentRequired
                        | BlockCause::Decoy
                )
            {
                return Found::Blocked(cause, error);
            }
        }
        Found::Readable
    }

    /// The document of the attempt's request fetched on `http` under the
    /// lease, served as `choice` says, once its origin's robots.txt was
    /// read, and opened as a served page, its pages gated with
    /// `hand_over`; one whose AI-use signals refuse the Run's Purpose is
    /// closed unhandled. Answers the page, held from the moment it was
    /// served so that dropping the future closes it, with what it holds of
    /// its document, read once, or how the attempt ended.
    async fn document<'t>(
        &self,
        tiering: &'t Tiering,
        http: &HttpTier,
        choice: &TierChoice,
        hand_over: &Arc<HandOver>,
    ) -> Result<(Served<'t>, PageFacts), Unserved> {
        let (run, leased, lease) = (self.run, self.leased, self.lease);
        let requester = Requester {
            request_id: &leased.crawl_request.id,
            session: &self.session.id,
            label: &leased.crawl_request.label,
            domain_key: &leased.waiting.key,
            second_copies: &tiering.second_copies,
            // A work item that declared an Effect is never hedged or
            // coalesced from then on (ADR 0106); no crawl request is a
            // Paid fetch before ADR 0045's.
            declares_effect: lease.declares_effect(),
            paid: false,
        };
        let tiers = &tiering.tiers;
        if http.needs_session_open() {
            self.in_flight.lock().await.session_open_began(
                run,
                &leased.crawl_request.id,
                &leased.waiting.key,
            );
            let opened: Result<(), Unserved> = tokio::select! {
                biased;
                opened = http.open_session() => opened.map_err(|error| failed(&error).into()),
                _ = lease.ended() => Err(Answer::LeaseEnded.into()),
            };
            self.in_flight
                .lock()
                .await
                .session_open_ended(run, &leased.crawl_request.id);
            opened?;
        }
        let (request, parsed_url, hand_over) = self.effective_request(hand_over).await;
        let fetched = match lease
            .held_while(Box::pin(async {
                let parsed = self.parse_document_url(&request.url, parsed_url)?;
                address_check(run.identity(), http, leased, parsed.as_url()).await?;
                self.site_preferences_judged(Request::CrawlRequest, parsed.as_url())
                    .await?;
                let serve_request = goodfetch_fetch_tier::ServeRequest {
                    request: &request,
                    parsed_url: Some(&parsed),
                };
                let served: Result<PageId, Unfollowed> = if choice.tier == FetchTier::LightBrowser {
                    run.light_in_memory(tiers, http, serve_request, &requester, choice, &hand_over)
                        .await
                } else {
                    run.serve(tiers, http, serve_request, &requester, choice, &hand_over)
                        .await
                };
                served.map_err(|unfollowed| {
                    self.unfollowed_to_unserved(unfollowed, choice.tier.clone())
                })
            }))
            .await
        {
            Ok(document) => document,
            Err(_) => Err(Answer::LeaseEnded.into()),
        };
        let served = Served {
            tiers,
            page_id: Some(fetched?),
        };
        let facts = tiers
            .facts(served.page_id())
            .expect("invariant: a served page is open while it is held");
        self.record_discovered_feeds(&facts).await;
        let document_url = facts
            .response
            .as_ref()
            .map_or(self.leased.crawl_request.url.as_str(), |r| r.url.as_str());
        if let Some(refused) = self
            .document_refusal(document_url, &facts.use_signals)
            .await
        {
            return Err(refused.into());
        }
        Ok((served, facts))
    }

    fn parse_document_url(
        &self,
        url: &str,
        parsed_url: Option<goodfetch_frontier::ParsedUrl>,
    ) -> Result<goodfetch_frontier::ParsedUrl, Unserved> {
        match parsed_url {
            Some(url) => Ok(url),
            None => goodfetch_frontier::ParsedUrl::parse_counted(
                self.run.identity().metrics().counted_work(),
                url,
            )
            .map_err(|error| {
                failed(&CallError::new(
                    &goodfetch_protocol::page::NAVIGATION_FAILED,
                    format!("The crawl request's URL `{url}` does not parse: {error}."),
                    &goodfetch_protocol::page::NavigationFailedDetails {
                        url: Some(url.to_owned()),
                        error: None,
                    },
                ))
                .into()
            }),
        }
    }

    fn unfollowed_to_unserved(&self, unfollowed: Unfollowed, tier: FetchTier) -> Unserved {
        let Unfollowed { stop, redirects } = unfollowed;
        match stop {
            Stop::Failed(failure) => {
                if failure.cut_head().is_some()
                    && let Some(mut guard) = self.sent_at.try_lock()
                {
                    *guard = Some(self.run.identity().clock().wall());
                }
                fetch_failed(&failure).into()
            }
            Stop::RobotsTxtUnreachable {
                message,
                on_own_domain: true,
            } => Answer::RobotsTxtUnreachable(message).into(),
            Stop::RobotsTxtUnreachable {
                message,
                on_own_domain: false,
            } => Answer::HopsRobotsTxtUnreachable(message).into(),
            // A failed chain's hops are followed again by its
            // retry; a skipped request's are noted now (ADR 0120).
            Stop::Skipped(skip) => {
                tracing::debug!(
                    run_id = %self.run.identity().id(),
                    work_item = %self.leased.crawl_request.id,
                    reason = ?skip.reason,
                    message = skip.message,
                    "a redirect hop ended its request skipped"
                );
                Unserved {
                    answer: Answer::Refused(skip.reason),
                    redirects,
                }
            }
            Stop::NotModified { headers } => {
                *self.revisit_meta.lock() = Some(RevisitMeta {
                    headers: RevisitHeaders::from_pairs(&headers),
                    tier,
                    read: PageRead::NotModified,
                });
                Unserved {
                    answer: Answer::Unchanged,
                    redirects,
                }
            }
        }
    }

    async fn record_discovered_feeds(&self, facts: &PageFacts) {
        if !facts.discovered_feeds.is_empty() {
            *self.discovered_feeds.lock().await = facts
                .discovered_feeds
                .iter()
                .map(ToString::to_string)
                .collect();
        }
    }

    /// The handler request of the attempt on `tier`, given the page
    /// `page_id`, whose request's own document answered `response`,
    /// bounded by its lease, once the attempt went through its page-ready
    /// Hooks. It serves a race's winner (`race`), whose Label no
    /// navigation or after-response Hook reaches ([`Hooks::lets_race`]).
    async fn handle(
        &self,
        page_id: &PageId,
        tier: FetchTier,
        response: Option<PageResponse>,
    ) -> Answer {
        self.in_flight.lock().await.went_on(
            self.run,
            &self.leased.crawl_request.id,
            InFlightPhase::Handling,
        );
        let params = self.params(tier, page_id.clone(), response);
        self.page_ready(&params).await
    }

    /// The attempt on the `browser` tier: the Run's pages handed over,
    /// Collie's page opened and navigated to the request's URL through the
    /// gate under the lease, and the handler given it, closed once it
    /// answered. Its Hooks in code run around it (ADR 0104): before request
    /// first, before navigation before the page opens, after response, when
    /// a response came, and after navigation once it landed, and page ready
    /// just before the handler. `how` says how the request came here: as
    /// chosen, as a sample's run, or by an escalation from a cheaper tier.
    async fn browser(
        &self,
        tiers: &FetchTiers,
        choice: &TierChoice,
        how: Chosen,
        filter_lists_off: bool,
    ) -> Answer {
        self.browser_run(tiers, choice, how, None, filter_lists_off)
            .await
            .answer
    }

    /// Address and `mark_robots_txt_ignored` checks run before a browser page
    /// opens for the attempt: the address check mirrors the HTTP tier, and
    /// when `site_preferences.respect_robots_txt` is off and
    /// `site_preferences.mark_robots_txt_ignored` is on, reads the origin's
    /// robots.txt from the shared copy without obeying it so disallowed
    /// browser-tier Records carry `robots_txt: "ignored"` (issue 1649).
    async fn check_browser_start(&self) -> Result<(), Answer> {
        let needs_address = self.http.is_some_and(|http| !http.replaying());
        let needs_robots = self
            .hand_over
            .of_run
            .site_preferences
            .marks_robots_txt_ignored();
        if !needs_address && !needs_robots {
            return Ok(());
        }
        let (run, leased, lease) = (self.run, self.leased, self.lease);
        let rewritten_url = self
            .before_request
            .lock()
            .await
            .as_ref()
            .and_then(|changes| changes.url.clone());
        let parsed =
            rewritten_url.or_else(|| leased.parsed_url(run.identity().metrics().counted_work()));
        let Some(url) = parsed.as_ref() else {
            return Ok(());
        };
        if let Some(http) = self.http
            && needs_address
        {
            tokio::select! {
                biased;
                checked = address_check(run.identity(), http, leased, url.as_url()) => checked?,
                _ = lease.ended() => return Err(Answer::LeaseEnded),
            }
        }
        if needs_robots {
            tokio::select! {
                biased;
                judged = self.site_preferences_judged(Request::CrawlRequest, url.as_url()) => {
                    judged?;
                }
                _ = lease.ended() => return Err(Answer::LeaseEnded),
            }
        }
        Ok(())
    }

    /// Opens this attempt's browser Session when it has not opened yet,
    /// reporting `session` as the domain's waiting reason until it opens
    /// (spec #600; ADR 0102).
    async fn ensure_browser_session_open(
        &self,
        tiers: &FetchTiers,
        hand_over: &Arc<HandOver>,
    ) -> Result<(), Answer> {
        if tiers
            .browser_session_open(self.run.identity().id(), self.in_browser)
            .await
        {
            return Ok(());
        }
        self.in_flight.lock().await.session_open_began(
            self.run,
            &self.leased.crawl_request.id,
            &self.leased.waiting.key,
        );
        let opened = match self
            .lease
            .held_while(tiers.open_browser_session(hand_over, self.in_browser, self.context))
            .await
        {
            Ok(opened) => opened.map_err(|error| failed(&error)),
            Err(_) => Err(Answer::LeaseEnded),
        };
        self.in_flight
            .lock()
            .await
            .session_open_ended(self.run, &self.leased.crawl_request.id);
        opened
    }

    async fn run_before_navigation_code_hook(
        &self,
        tier: &FetchTier,
        page_id: PageId,
        ended_slot: &Mutex<Option<Answer>>,
    ) -> Result<(), CallError> {
        let before = self.before_request.lock().await.clone();
        let ctx = hook_call::StageContext {
            tier: Some(tier),
            page: Some(hook_call::CallingPage::new(&page_id, &self.session.id)),
            settings_hooks_already_ran: true,
            ..hook_call::StageContext::default()
        };
        if let Some(answer) = hook_call::ended_in_stage(
            self.hook_target(),
            before,
            &CrawlHookStage::BeforeNavigation,
            ctx,
        )
        .await
        {
            *ended_slot.lock().await = Some(answer);
            return Err(CallError::protocol(
                goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
                "before_navigation Hook ended the attempt",
            ));
        }
        Ok(())
    }

    /// Opens this attempt's `light_browser` page under its lease, running
    /// pre-flight address and site-preference checks and mapping browser gate
    /// stops and egress refusals just as [`Self::open_browser_page`] does.
    async fn open_light_page(
        &self,
        tiers: &FetchTiers,
        http: &HttpTier,
        serve_request: goodfetch_fetch_tier::ServeRequest<'_>,
        choice: &TierChoice,
        hand_over: &Arc<HandOver>,
    ) -> Result<(PageId, goodfetch_protocol::page::Navigated), Unserved> {
        let goodfetch_fetch_tier::ServeRequest {
            request,
            parsed_url,
        } = serve_request;
        tokio::select! {
            biased;
            checked = async {
                let fallback;
                let parsed = if let Some(url) = parsed_url {
                    Some(url)
                } else {
                    fallback = goodfetch_frontier::ParsedUrl::parse_counted(
                        self.run.identity().metrics().counted_work(),
                        &request.url,
                    )
                    .ok();
                    fallback.as_ref()
                };
                if let Some(url) = parsed {
                    address_check(self.run.identity(), http, self.leased, url.as_url()).await?;
                    self.site_preferences_judged(Request::CrawlRequest, url.as_url())
                        .await?;
                }
                Ok::<(), Unserved>(())
            } => checked?,
            _ = self.lease.ended() => return Err(Answer::LeaseEnded.into()),
        }
        let identity = self.context.identity();
        let pinned_by = PinnedBy {
            product: identity.product,
            product_version: identity.product_version.clone(),
        };
        let _ = hand_over.browser_stop.take();
        let has_before_nav = self.hooks.has_code_hook(
            &CrawlHookStage::BeforeNavigation,
            self.leased.crawl_request.label.as_str(),
        );
        let hook_ended: Mutex<Option<Answer>> = Mutex::new(None);
        let before_nav_cb = |page_id: PageId| {
            let ended_slot = &hook_ended;
            Box::pin(async move {
                self.run_before_navigation_code_hook(&FetchTier::LightBrowser, page_id, ended_slot)
                    .await
            }) as goodfetch_fetch_tier::Opening<'_, Result<(), CallError>>
        };
        let before_nav_arg: Option<goodfetch_fetch_tier::BeforeNavigate<'_>> =
            has_before_nav.then_some(&before_nav_cb as goodfetch_fetch_tier::BeforeNavigate<'_>);
        tokio::select! {
            biased;
            opened = self.run.open_light(
                tiers,
                http,
                self.in_browser,
                request,
                choice,
                hand_over,
                (self.context.engine().home(), &pinned_by),
                before_nav_arg,
                self.context,
            ) => match opened {
                Ok(opened) => Ok(opened),
                Err(error) => {
                    if let Some(answer) = hook_ended.lock().await.take() {
                        Err(answer.into())
                    } else {
                        Err(self.map_browser_open_error(hand_over, &error, FetchTier::LightBrowser))
                    }
                }
            },
            _ = self.lease.ended() => Err(Answer::LeaseEnded.into()),
        }
    }

    fn light_redirects_lesson(
        &self,
        answer: &Answer,
        hand_over: &HandOver,
        how: Chosen,
    ) -> Option<goodfetch_frontier::Lesson> {
        if !matches!(answer, Answer::Handled(_))
            || matches!(how, Chosen::Sample(_))
            || self.leased.is_revisit
        {
            return None;
        }
        self.lessons.redirects(&hand_over.browser_chain.redirects())
    }

    fn note_redirects(&self, redirects: &[goodfetch_fetch_tier::Redirected], how: Chosen) {
        if matches!(how, Chosen::Sample(_)) || self.leased.is_revisit || redirects.is_empty() {
            return;
        }
        self.lessons.skipped(redirects);
    }

    fn map_browser_open_error(
        &self,
        hand_over: &HandOver,
        error: &CallError,
        tier: FetchTier,
    ) -> Unserved {
        if let Some(stop) = hand_over.browser_stop.take() {
            return self.unfollowed_to_unserved(
                Unfollowed {
                    stop,
                    redirects: hand_over.browser_chain.redirects(),
                },
                tier,
            );
        }
        if error.code() == goodfetch_protocol::egress::EGRESS_REFUSED.name {
            return Unserved {
                answer: Answer::Refused(SkipReason::DomainPolicy),
                redirects: hand_over.browser_chain.redirects(),
            };
        }
        Unserved::from(failed(error))
    }

    /// Records the final URL of a redirected browser or `light_browser`
    /// navigation via [`HopChecks::reached`] (ADR 0120); closes `page_id`,
    /// teaches the Frontier the followed hops (since the request ends
    /// `skipped` with `duplicate`), and returns `Some(Answer::Refused(Duplicate))`
    /// when another request reached the final URL's key first.
    async fn check_browser_reached(
        &self,
        tiers: &FetchTiers,
        hand_over: &Arc<HandOver>,
        page_id: &PageId,
        navigated: &goodfetch_protocol::page::Navigated,
        how: Chosen,
    ) -> Option<Answer> {
        let redirects = check_browser_reached_page(tiers, hand_over, page_id, navigated).await?;
        self.note_redirects(&redirects, how);
        Some(Answer::Refused(SkipReason::Duplicate))
    }

    /// Opens this attempt's browser page under its lease, with Filter-list
    /// blocking disabled when `filter_lists_off` (issue 1637). When the crawl
    /// declares `before_navigation` Hooks in code for this Label, runs them
    /// right after settings-named `before_navigation` Hooks with the opened
    /// `PageId` and before the browser navigates (ADR 0104).
    async fn open_browser_page(
        &self,
        tiers: &FetchTiers,
        hand_over: &Arc<HandOver>,
        request: &goodfetch_protocol::foxhound::crawl::CrawlRequest,
        filter_lists_off: bool,
    ) -> Result<(PageId, goodfetch_protocol::page::Navigated), Unserved> {
        self.ensure_browser_session_open(tiers, hand_over)
            .await
            .map_err(Unserved::from)?;
        let _ = hand_over.browser_stop.take();
        let has_before_nav = self.hooks.has_code_hook(
            &CrawlHookStage::BeforeNavigation,
            self.leased.crawl_request.label.as_str(),
        );
        let hook_ended: Mutex<Option<Answer>> = Mutex::new(None);
        let before_nav_cb = |page_id: PageId| {
            let ended_slot = &hook_ended;
            Box::pin(async move {
                self.run_before_navigation_code_hook(&FetchTier::Browser, page_id, ended_slot)
                    .await
            }) as goodfetch_fetch_tier::Opening<'_, Result<(), CallError>>
        };
        let before_nav_arg: Option<goodfetch_fetch_tier::BeforeNavigate<'_>> =
            has_before_nav.then_some(&before_nav_cb as goodfetch_fetch_tier::BeforeNavigate<'_>);
        tokio::select! {
            biased;
            opened = async {
                if before_nav_arg.is_some() {
                    tiers
                        .browser_with_before_navigation(
                            hand_over,
                            self.in_browser,
                            request,
                            filter_lists_off,
                            before_nav_arg,
                            self.context,
                        )
                        .await
                } else if filter_lists_off {
                    tiers
                        .browser_without_blocking(hand_over, self.in_browser, request, self.context)
                        .await
                } else {
                    tiers
                        .browser(hand_over, self.in_browser, request, self.context)
                        .await
                }
            } => match opened {
                Ok(opened) => Ok(opened),
                Err(error) => {
                    if let Some(answer) = hook_ended.lock().await.take() {
                        Err(answer.into())
                    } else {
                        Err(self.map_browser_open_error(hand_over, &error, FetchTier::Browser))
                    }
                }
            },
            _ = self.lease.ended() => Err(Answer::LeaseEnded.into()),
        }
    }

    /// [`On::browser`], answering also the encoding the browser read the
    /// request's own document in, its `document.characterSet`; its page's
    /// JSON calls are captured into `capture`, when given.
    #[expect(
        clippy::too_many_lines,
        reason = "runs one browser attempt through open, tier provenance, revisit/handle, and Spare release"
    )]
    async fn browser_run(
        &self,
        tiers: &FetchTiers,
        choice: &TierChoice,
        how: Chosen,
        capture: Option<&Capture>,
        filter_lists_off: bool,
    ) -> BrowserRun {
        let ended = |answer| BrowserRun {
            answer,
            encoding: None,
            ended_at: None,
            sample_facts: BrowserSampleFacts::default(),
            document: None,
        };
        let (run, leased, lease) = (self.run, self.leased, self.lease);
        if let Some(answer) = self
            .ended_in(
                &[CrawlHookStage::BeforeRequest],
                hook_call::StageContext {
                    tier: Some(&FetchTier::Browser),
                    ..hook_call::StageContext::default()
                },
            )
            .await
        {
            return ended(answer);
        }
        if let Err(answer) = self.check_browser_start().await {
            return ended(answer);
        }
        // A sample's `http` run was already sent: its browser run is
        // weighed like any other, so the request counts toward its Label's
        // choice (ADR 0035's #1153 note).
        if !matches!(how, Chosen::Sample(_))
            && let Some(decoy) = reached_through_trap(leased)
        {
            tracing::debug!(run_id = %run.identity().id(), work_item = %leased.crawl_request.id, "a page reached through a suspected trap link is a decoy on the browser tier");
            return ended(decoy);
        }
        let (request, _, base_hand_over) = self.effective_request(self.hand_over).await;
        let (hand_over, _capture_scope) = match capture {
            Some(capture) => {
                let updated = Arc::new(base_hand_over.capturing(capture.clone()));
                let scope = self.attempt_pages.scoped_hand_over(Arc::clone(&updated));
                (updated, Some(scope))
            }
            None => (base_hand_over, None),
        };
        let (page_id, navigated) = match self
            .open_browser_page(tiers, &hand_over, &request, filter_lists_off)
            .await
        {
            Ok(opened) => opened,
            Err(Unserved { answer, redirects }) => {
                hand_over.fetch_admission.give_back();
                self.note_redirects(&redirects, how);
                return ended(answer);
            }
        };
        hand_over.fetch_admission.give_back();
        if let Some(answer) = self
            .check_browser_reached(tiers, &hand_over, &page_id, &navigated, how)
            .await
        {
            return ended(answer);
        }
        if let Some(refused) = refused_type(tiers, &page_id, run.identity(), leased).await {
            return ended(refused);
        }
        let after = after_fetch(navigated.response.is_some(), true);
        if let Err(answer) = self
            .ended_in_after(
                tiers,
                after,
                hook_call::StageContext {
                    tier: Some(&FetchTier::Browser),
                    response: navigated.response.as_ref(),
                    page: Some(hook_call::CallingPage::new(&page_id, &self.session.id)),
                    settings_hooks_already_ran: true,
                    ..hook_call::StageContext::default()
                },
            )
            .await
        {
            tiers.close_browser(&page_id).await;
            return ended(answer);
        }
        let browser = TierChoice {
            tier: FetchTier::Browser,
            forced: choice.forced.clone().filter(|_| how == Chosen::AsChosen),
        };
        let encoding = read_by_browser(tiers, &page_id, navigated.response.as_ref());
        let forwarded = match &navigated.response {
            Some(response) => tiers.browser_forwarded(&page_id, response).await,
            None => false,
        };
        let document = navigated.response.clone().map(|response| Document {
            response,
            forwarded,
        });
        *self.document.lock().await = document.clone();
        // A document the Session's egress relay reached under an
        // invalid-certificate exception marks its Records (ADR 0042).
        let certificate_exception = match &navigated.response {
            Some(response) => tiers.browser_exception(&page_id, &response.url).await,
            None => None,
        };
        record_tier(RecordTierArgs {
            trace: run.trace(),
            leased,
            lease,
            tier: tier_provenance(&browser, how),
            no_wall_test: false,
            encoding: encoding.clone(),
            certificate_exception,
            origin: None,
        })
        .await;
        let answer = self
            .browser_revisit_or_handle(tiers, &page_id, navigated.response, forwarded, how)
            .await;
        if matches!(answer, Answer::Handled(_)) {
            self.note_redirects(&hand_over.browser_chain.redirects(), how);
        }
        let ended_at = tiers.browser_ended_at(&page_id);
        if let Some(final_url) = ended_at
            .as_deref()
            .or_else(|| document.as_ref().map(|doc| doc.response.url.as_str()))
        {
            lease.set_final_url(final_url);
        }
        let sample_facts = tiers.browser_sample_facts(&page_id).await;
        let healthy = matches!(answer, Answer::Handled(_));
        tiers
            .release_browser(run.identity(), &page_id, healthy)
            .await;
        BrowserRun {
            answer,
            encoding: encoding.map(|encoding| encoding.encoding),
            ended_at,
            sample_facts,
            document,
        }
    }

    /// Ends the attempt when `response`'s HTTP status fails the crawl's
    /// status rules (ADRs 0093 and 0118): 5xx and 408 fail
    /// `response_unavailable`, other non-2xx statuses fail `response_not_ok`
    /// naming `crawl.handle_statuses`, and 2xx or statuses listed in
    /// `crawl.handle_statuses` reach the handler.
    pub(super) async fn status_rejected(
        &self,
        response: Option<&PageResponse>,
        forwarded: bool,
    ) -> Option<Answer> {
        let response = response?;
        let wall = self.run.identity().clock().wall();
        let failure = status_failure(response, forwarded, &self.hand_over.handle_statuses, wall)?;
        *self.sent_at.lock().await = Some(wall);
        Some(Answer::failed(failure))
    }

    /// Records Continuous crawl revisit metadata on a document tier and
    /// returns an early [`Answer`] when the revisit skips an unchanged page
    /// (ADR 0139). `revisit_gone` runs earlier inside `ended_unhandled` before
    /// the generic status rules.
    fn http_revisit_ending(
        &self,
        facts: &PageFacts,
        tier: FetchTier,
        how: Chosen,
    ) -> Option<Answer> {
        if !self.revisit.continuous || matches!(how, Chosen::Sample(_)) {
            return None;
        }
        self.record_page(
            tier,
            facts.response.as_ref(),
            facts.signature.map(hex_signature),
        )
        .then_some(Answer::Unchanged)
    }

    /// The browser always uses the Page signature. Other tiers follow
    /// the Label's change check, even when they received a fresh body.
    fn record_page(
        &self,
        tier: FetchTier,
        response: Option<&PageResponse>,
        signature: Option<String>,
    ) -> bool {
        let matches = self.leased.is_revisit_attempt()
            && (tier == FetchTier::Browser || self.revisit.change_check.uses_signature())
            && signature.is_some()
            && signature == self.revisit.previous_signature;
        let headers = RevisitHeaders::read(response.into_iter().flat_map(|r| {
            r.headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
        }));
        let read = if matches {
            PageRead::SameSignature
        } else {
            PageRead::Document(signature)
        };
        *self.revisit_meta.lock() = Some(RevisitMeta {
            headers,
            tier,
            read,
        });
        matches && self.revisit.on_unchanged == RevisitOnUnchanged::Skip
    }

    /// Runs Continuous crawl gone/unchanged checks and status rules on a
    /// browser page or hands the page to the handler (ADRs 0093, 0118, 0139).
    async fn browser_revisit_or_handle(
        &self,
        tiers: &FetchTiers,
        page_id: &PageId,
        response: Option<PageResponse>,
        forwarded: bool,
        how: Chosen,
    ) -> Answer {
        if let Some(ended) =
            self.revisit_gone(response.as_ref().map(|r| r.status), FetchTier::Browser, how)
        {
            return ended;
        }
        if let Some(ended) = self.status_rejected(response.as_ref(), forwarded).await {
            return ended;
        }
        match self
            .browser_revisit_unchanged(tiers, page_id, response.as_ref(), how)
            .await
        {
            Ok(true) => return Answer::Unchanged,
            Ok(false) => {}
            Err(ended) => return ended,
        }
        self.in_flight.lock().await.went_on(
            self.run,
            &self.leased.crawl_request.id,
            InFlightPhase::Handling,
        );
        let params = self.params(FetchTier::Browser, page_id.clone(), response);
        self.page_ready(&params).await
    }

    /// Checks whether a Continuous crawl revisit answered 404 or 410 (ADR 0139).
    /// Returns [`Answer::Gone`] once `revisit.gone_after` consecutive 404/410
    /// revisits have been observed, or a non-retryable `response_not_ok`
    /// failure (which `planned_revisit` reschedules after `revisit.on_error`
    /// with the incremented `consecutive_gone` count) when below the threshold.
    fn revisit_gone(&self, status: Option<u16>, tier: FetchTier, how: Chosen) -> Option<Answer> {
        if !self.revisit.continuous
            || !self.leased.is_revisit_attempt()
            || matches!(how, Chosen::Sample(_))
        {
            return None;
        }
        let status = status.filter(|&code| code == 404 || code == 410)?;
        let next_gone = self.revisit.previous_consecutive_gone.saturating_add(1);
        *self.revisit_meta.lock() = Some(RevisitMeta {
            headers: RevisitHeaders::default(),
            tier,
            read: PageRead::Gone(next_gone),
        });
        let threshold = self.revisit.gone_after.max(1);
        if next_gone >= threshold {
            Some(Answer::Gone)
        } else {
            let mut details = serde_json::Map::new();
            details.insert(
                "url".to_owned(),
                serde_json::Value::from(self.leased.crawl_request.url.as_str()),
            );
            details.insert("status".to_owned(), serde_json::Value::from(status));
            Some(Answer::failed(AttemptFailure::entered(
                RESPONSE_NOT_OK.name.to_owned(),
                false,
                format!(
                    "{} answered {status} on revisit ({next_gone} of {threshold} before `gone`).",
                    self.leased.crawl_request.url
                ),
                details,
            )))
        }
    }

    /// Computes and records a browser-tier Page signature for Continuous crawl
    /// revisits, returning `true` when the revisit is unchanged and should skip
    /// its handler (ADR 0139).
    async fn browser_revisit_unchanged(
        &self,
        tiers: &FetchTiers,
        page_id: &PageId,
        response: Option<&PageResponse>,
        how: Chosen,
    ) -> Result<bool, Answer> {
        if !self.revisit.continuous || matches!(how, Chosen::Sample(_)) {
            return Ok(false);
        }
        let page_url = response.map_or(self.leased.crawl_request.url.as_str(), |r| r.url.as_str());
        let signature = tiers
            .browser_signature(
                self.run.identity(),
                page_id,
                page_url,
                self.hand_over.extractor,
            )
            .await
            .map_err(|error| failed(&error))?
            .map(hex_signature);
        Ok(self.record_page(FetchTier::Browser, response, signature))
    }
}

/// Builds `crawl_request.handle` parameters for an attempt on `tier` and
/// `page_id` with its document `response`.
fn build_handle_params(
    run: &CrawlRun,
    leased: &Leased,
    session: &ServingSession,
    tier: FetchTier,
    page_id: PageId,
    response: Option<PageResponse>,
) -> CrawlRequestHandleParams {
    CrawlRequestHandleParams {
        run_id: run.identity().id().clone(),
        crawl_request: leased.crawl_request.clone(),
        attempt: leased.attempt,
        lease_epoch: leased.lease_epoch,
        session: session.clone(),
        tier,
        page_id,
        response,
    }
}

/// Checks whether a redirected browser or `light_browser` navigation reached an
/// already-visited final URL via [`HopChecks::reached`] (ADR 0120); closes
/// `page_id` and returns the followed redirects when duplicate.
async fn check_browser_reached_page(
    tiers: &FetchTiers,
    hand_over: &Arc<HandOver>,
    page_id: &PageId,
    navigated: &goodfetch_protocol::page::Navigated,
) -> Option<Arc<[Redirected]>> {
    let redirects = hand_over.browser_chain.redirects();
    if redirects.is_empty() {
        return None;
    }
    if let Some(response) = &navigated.response
        && let Some(hop) = hand_over
            .browser_chain
            .final_hop(&hand_over.crawl_request, &response.url)
        && let Ok(goodfetch_frontier::Hop::Duplicate) = hand_over.of_run.hops.reached(hop).await
    {
        tiers.close_browser(page_id).await;
        return Some(redirects);
    }
    None
}

/// The skip of the attempt whose browser page `page_id` the interception
/// stopped at its crawl request's own document, of a type its Label's
/// `crawl.content_types` does not take, before anything read its body
/// (ADR 0119): the page is closed and the request ends `skipped` with
/// `content_type`, as on the document tiers. `None` for any other page.
pub(super) async fn refused_type(
    tiers: &FetchTiers,
    page_id: &PageId,
    run: &RunIdentity,
    leased: &Leased,
) -> Option<Answer> {
    let refused = tiers.browser_refused(page_id)?;
    tracing::debug!(run_id = %run.id(), work_item = %leased.crawl_request.id, content_type = refused, "the browser's interception stopped a document of a type its Label does not take");
    tiers.close_browser(page_id).await;
    Some(Answer::Refused(SkipReason::ContentType))
}

/// The encoding the browser read the request's own document of its page
/// `page_id` in, as its navigation's `response` names it,
/// `document.characterSet`, and where ADR 0119's order found it at the
/// interception; with no source where only the browser's guess read it,
/// which the escalation's call then names `detected` (ADR 0119).
pub(super) fn read_by_browser(
    tiers: &FetchTiers,
    page_id: &PageId,
    response: Option<&PageResponse>,
) -> Option<EncodingProvenance> {
    tiers.browser_encoding(
        page_id,
        response.and_then(|response| response.encoding.as_deref()),
    )
}

/// The request stages before a fetch, the navigation's too when it
/// `navigates` (ADR 0104).
fn before_fetch(navigates: bool) -> &'static [CrawlHookStage] {
    if navigates {
        &[
            CrawlHookStage::BeforeRequest,
            CrawlHookStage::BeforeNavigation,
        ]
    } else {
        &[CrawlHookStage::BeforeRequest]
    }
}

/// The stages after a fetch: after response when it `responded`, after
/// navigation when it `navigated` (ADR 0104).
fn after_fetch(responded: bool, navigated: bool) -> &'static [CrawlHookStage] {
    match (responded, navigated) {
        (true, true) => &[
            CrawlHookStage::AfterResponse,
            CrawlHookStage::AfterNavigation,
        ],
        (true, false) => &[CrawlHookStage::AfterResponse],
        (false, true) => &[CrawlHookStage::AfterNavigation],
        (false, false) => &[],
    }
}

/// The fields excluded from weighing: `not_compared` plus any fields ADR
/// 0047's extraction-side removal took elements out of (issue 1637), borrowing
/// `not_compared` with zero allocation when removal took nothing out.
fn removed_set(
    not_compared: &BTreeSet<String>,
    removed_fields: RemovedFields,
) -> Cow<'_, BTreeSet<String>> {
    if removed_fields.is_empty() {
        return Cow::Borrowed(not_compared);
    }
    let mut combined = not_compared.clone();
    for name in removed_fields.names() {
        combined.insert(name.to_owned());
    }
    Cow::Owned(combined)
}

/// Whether `answer` failed with `blocked` for `consent_required` (ADR 0048).
fn is_consent_wall(answer: &Answer) -> bool {
    matches!(
        answer,
        Answer::Failed(failure) if failure.block_cause() == Some(&BlockCause::ConsentRequired)
    )
}

/// Whether `answer` failed with a non-consent Block cause (such as a Challenge
/// or captcha) during the forced-tier consent wall probe: the probe only checks
/// for a consent wall, so non-consent blocks fall through to the forced tier,
/// which applies `fetch.block_classification` and records its own Provenance
/// (ADRs 0048 and 0138).
fn is_non_consent_block(answer: &Answer) -> bool {
    matches!(
        answer,
        Answer::Failed(failure)
            if matches!(failure.block_cause(), Some(cause) if *cause != BlockCause::ConsentRequired)
    )
}

/// Whether `answer` failed because no browser could be started for the forced
/// wall probe (ADR 0048; issue 1638).
fn browser_could_not_start(answer: &Answer) -> bool {
    matches!(
        answer,
        Answer::Failed(failure)
            if matches!(
                failure.code.as_str(),
                "browser_not_installed"
                    | "artifact_unavailable_offline"
                    | "artifact_download_failed"
                    | "browser_launch_failed"
                    | "capability_unavailable"
            )
    )
}

/// Whether `answer` failed with a Wall Block cause (`consent_required` or
/// `payment_required`).
fn is_wall_block(answer: &Answer) -> bool {
    matches!(
        answer,
        Answer::Failed(failure)
            if matches!(
                failure.block_cause(),
                Some(BlockCause::ConsentRequired | BlockCause::PaymentRequired)
            )
    )
}

#[derive(Clone, Copy)]
struct HttpFetch<'a> {
    choice: &'a TierChoice,
    plan: Option<&'a ReplayPlan>,
    no_wall_test: bool,
}

impl<'a> HttpFetch<'a> {
    const fn plain(choice: &'a TierChoice) -> Self {
        Self {
            choice,
            plan: None,
            no_wall_test: false,
        }
    }

    const fn no_wall_test(choice: &'a TierChoice) -> Self {
        Self {
            choice,
            plan: None,
            no_wall_test: true,
        }
    }

    const fn replayed(choice: &'a TierChoice, plan: Option<&'a ReplayPlan>) -> Self {
        Self {
            choice,
            plan,
            no_wall_test: false,
        }
    }
}

struct ReplayArgs<'a> {
    tiering: &'a Tiering,
    sender: &'a On<'a>,
    sent_on: &'a HttpTier,
    http: &'a HttpTier,
    browser_fetch: bool,
    capture: &'a Capture,
    browser: &'a StagedRun<'a>,
}

struct EndedUnhandledArgs<'a> {
    tiering: &'a Tiering,
    page_id: &'a PageId,
    facts: &'a PageFacts,
    choice: &'a TierChoice,
    how: Chosen,
    recorded: &'a TierProvenance,
    no_wall_test: bool,
}

#[derive(Clone, Copy)]
struct BrowserSample<'a> {
    run: &'a BrowserRun,
    staged: Option<&'a crate::staging::SetAside>,
}

/// Whether the blocking-off browser sample differs from the blocking-on
/// browser sample beyond what ADR 0047's extraction-side removal took out,
/// ignoring Wall-only differences on `wall_domains` (ADRs 0047 and 0052;
/// issue 1637).
fn blocking_differs(
    on: BrowserSample<'_>,
    off: BrowserSample<'_>,
    not_compared: &BTreeSet<String>,
    wall_allowed: bool,
) -> bool {
    let BrowserSample {
        run: on,
        staged: on_staged,
    } = on;
    let BrowserSample {
        run: off,
        staged: off_staged,
    } = off;
    if wall_allowed && matches!(on.answer, Answer::Handled(_)) && is_wall_block(&off.answer) {
        return false;
    }
    match (&on.answer, &off.answer) {
        (
            Answer::Handled(CrawlRequestHandled { skipped: None, .. }),
            Answer::Handled(CrawlRequestHandled { skipped: None, .. }),
        ) => {
            let on_enqueues = on_staged
                .map(crate::staging::SetAside::enqueues)
                .unwrap_or_default();
            let off_enqueues = off_staged
                .map(crate::staging::SetAside::enqueues)
                .unwrap_or_default();
            let removed = removed_set(not_compared, on.sample_facts.removed_fields);
            !weighing::weigh(
                &StagedRun {
                    pushed: on_staged.map_or(&[][..], crate::staging::SetAside::records),
                    enqueues: &on_enqueues,
                    ended_at: on.ended_at.as_deref(),
                    encoding: on.encoding.as_deref(),
                },
                &StagedRun {
                    pushed: off_staged.map_or(&[][..], crate::staging::SetAside::records),
                    enqueues: &off_enqueues,
                    ended_at: off.ended_at.as_deref(),
                    encoding: off.encoding.as_deref(),
                },
                &removed,
            )
        }
        (
            Answer::Handled(CrawlRequestHandled {
                skipped: Some(_), ..
            }),
            Answer::Handled(CrawlRequestHandled { skipped: None, .. }),
        )
        | (Answer::Failed(_), Answer::Handled(_)) => true,
        (Answer::Handled(_), Answer::Failed(_)) if !wall_allowed && is_wall_block(&off.answer) => {
            true
        }
        _ => false,
    }
}

/// Whether the cheaper run `run`, which staged `staged`, staged what the
/// browser's run `browser` did: it answered and skipped nothing, never
/// escalated, and the weighing matched what each staged, the Records it
/// pushed and the requests it enqueued, before any Hook (ADR 0103), the
/// URL each ended on and the encoding each read in (ADRs 0118 and 0119),
/// the fields `not_compared` and the extraction's removal report name
/// left out of every Record without cloning Records.
fn matches_browser(
    run: &HttpRun,
    staged: &SoFar,
    browser: &StagedRun<'_>,
    not_compared: &BTreeSet<String>,
) -> bool {
    let HttpRun {
        answer: Answer::Handled(CrawlRequestHandled { skipped: None, .. }),
        escalated: None,
        removed_fields,
        ..
    } = run
    else {
        return false;
    };
    let removed = removed_set(not_compared, *removed_fields);
    weighing::weigh(
        &StagedRun {
            pushed: staged.records.records(),
            enqueues: &staged.enqueues,
            ended_at: run.url.as_deref(),
            encoding: run.encoding.as_deref(),
        },
        browser,
        &removed,
    )
}

/// A run on the `http` tier that escalated at `call` before its handler
/// ran, its answer failing with `code` and `message`, which the browser's
/// run replaces.
/// Under `auto`, escalates (or skips a light sample for) a request that
/// Lightpanda cannot send (non-GET method, body, or custom/secret headers).
fn light_browser_unsent_auto(
    request: &goodfetch_protocol::foxhound::crawl::CrawlRequest,
    hand_over: &HandOver,
    how: Chosen,
) -> Option<Result<HttpRun, Answer>> {
    let call = light_browser_unsent(request)
        .or_else(|| (!hand_over.secret_headers.is_empty()).then_some("crawl_request.headers"))?;
    let message = "Lightpanda cannot send headers added by before_request Hooks.";
    if matches!(how, Chosen::Sample(_)) {
        return Some(Err(Answer::failed(AttemptFailure::named(
            goodfetch_protocol::foxhound::fetch::BROWSER_REQUIRED.name,
            false,
            message.to_owned(),
        ))));
    }
    Some(Ok(escalated_unhandled(
        goodfetch_protocol::foxhound::fetch::BROWSER_REQUIRED.name,
        message,
        call,
    )))
}

fn escalated_unhandled(code: &str, message: &str, call: &'static str) -> HttpRun {
    HttpRun {
        answer: Answer::failed(AttemptFailure::named(code, false, message.to_owned())),
        escalated: Some(call),
        document: true,
        encoding: None,
        url: None,
        removed_fields: RemovedFields::EMPTY,
        lesson: None,
    }
}

/// How the served page `page_id` fares against the Page check of its
/// request's Label, else the Run's (ADR 0093).
async fn judged(run: &RunIdentity, tiering: &Tiering, page_id: &PageId) -> Option<Judged> {
    let check = tiering.page_check.clone().or_else(|| run_page_check(run));
    judged_with(tiering, page_id, check.as_ref()).await
}

/// How the served page `page_id` fares against the already-resolved Page check
/// `check` of its request's Label, else the Run's (ADR 0093).
async fn judged_with(
    tiering: &Tiering,
    page_id: &PageId,
    check: Option<&PageCheck>,
) -> Option<Judged> {
    match check {
        Some(check) if !check.off => tiering.tiers.judge(page_id, check).await,
        _ => Some(Judged::Passed),
    }
}

/// The Run's own `session.page_check`, which judges the pages of a Label
/// that declares none (ADR 0093).
pub(super) fn run_page_check(run: &RunIdentity) -> Option<PageCheck> {
    let settings = run.settings()?;
    let value = settings
        .resolved()
        .effective(&SESSION_PAGE_CHECK)?
        .value
        .clone();
    // The setting's shape was checked where it was set.
    serde_json::from_value::<Option<PageCheck>>(value).ok()?
}

/// Judges `leased`'s URL by the address check of `http`'s connections
/// before anything is sent for it, its robots.txt included (ADR 0017): a
/// host that stands for an address the Run's egress policy refuses ends
/// the request `skipped` with `domain_policy`, the policy's refusal and no
/// failure (spec #565).
async fn address_check(
    run: &RunIdentity,
    http: &HttpTier,
    leased: &Leased,
    url: &url::Url,
) -> Result<(), Answer> {
    if http.replaying() {
        return Ok(());
    }
    http.address_check().check(url).await.map_err(|refused| {
        tracing::debug!(run_id = %run.id(), work_item = %leased.crawl_request.id, %refused, "the address check refused a crawl request before anything was sent");
        Answer::Refused(SkipReason::DomainPolicy)
    })
}

/// An attempt that ended with `error` before its handler was asked; a
/// page marked `noindex` that failed its Page check is a decoy instead
/// (ADR 0035).
fn failed(error: &CallError) -> Answer {
    ended(AttemptFailure::entered(
        error.code().to_owned(),
        error.retryable(),
        error.message().to_owned(),
        error.details().cloned().unwrap_or_default(),
    ))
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

/// An attempt whose fetch ended with `failure` before its handler was
/// asked; a decoy as [`failed`] says.
fn fetch_failed(failure: &FetchFailure) -> Answer {
    let mut attempt = AttemptFailure::of_fetch(failure);
    // A redirect chain's 3xx `Retry-After` past `politeness.retry_after.max`
    // stays chain-local rather than holding the domain in
    // `politeness::held_past_bound` (ADR 0118; Spec #4754), so mark it
    // non-retryable here to end the request `failed` at once instead of
    // retrying it.
    if matches!(attempt.why(), Why::Unavailable(Some(300..=399))) && attempt.retry_after().is_some()
    {
        attempt.retryable = false;
    }
    ended(attempt)
}

/// The answer of an attempt that failed with `failure`: a page marked
/// `noindex` that failed its Page check is a decoy instead (ADR 0035).
fn ended(failure: AttemptFailure) -> Answer {
    match failure.why() {
        Why::PageCheckFailed {
            noindex: Some((url, status)),
        } => decoy::noindexed(url, *status),
        _ => Answer::failed(failure),
    }
}

/// The ending of `leased`'s request on a browser tier when it was added
/// through a link its served document's markup hides (ADR 0035): a
/// browser tier never follows a link a person cannot see, so its page,
/// never fetched, is a decoy.
fn reached_through_trap(leased: &Leased) -> Option<Answer> {
    leased
        .trap_link_suspected
        .then(|| decoy::reached_through_trap(&leased.crawl_request.url))
}

/// Records a Block cause classified on a crawl request in the Run's
/// Provenance log, including blocks that trigger Session retirement and
/// proxy-tier escalation before the request succeeds on its replacement
/// Session (ADRs 0021, 0023 and 0035; spec #600).
async fn record_block(
    trace: &RunTrace,
    leased: &Leased,
    session: &ServingSession,
    cause: &BlockCause,
) {
    if !trace.logs_provenance() {
        return;
    }
    let entry = serde_json::json!({
        "action": "block",
        "crawl_request_id": leased.crawl_request.id,
        "url": leased.crawl_request.url,
        "cause": cause.as_str(),
        "session": session.id.0,
        "proxy_tier": session.proxy_tier.as_str(),
    });
    if let Err(error) = trace.provenance(entry).await {
        tracing::warn!(%error, "a block entry of the Run trace cannot be written");
    }
}

struct RecordTierArgs<'a> {
    trace: &'a RunTrace,
    leased: &'a Leased,
    lease: &'a WorkItemLease,
    tier: TierProvenance,
    no_wall_test: bool,
    encoding: Option<EncodingProvenance>,
    certificate_exception: Option<CertificateExceptionMark>,
    origin: Option<goodfetch_protocol::foxhound::provenance::ResponseOrigin>,
}

/// Records in the Run's Provenance the `tier` of `leased`'s attempt and
/// how it came there ([`tier_provenance`]; ADR 0023), and the
/// `encoding` its document was read in (ADR 0119), and notes both on
/// `lease`, with the `certificate_exception` its document's host was
/// reached through (ADR 0042), for the Provenance of each Record the
/// attempt commits.
async fn record_tier(args: RecordTierArgs<'_>) {
    let RecordTierArgs {
        trace,
        leased,
        lease,
        tier,
        no_wall_test,
        encoding,
        certificate_exception,
        origin,
    } = args;
    let encoding = goodfetch_fetch_tier::record_tier(
        trace,
        &leased.crawl_request.id,
        &leased.crawl_request.label,
        (&tier, no_wall_test),
        encoding,
        origin.as_ref(),
    )
    .await;
    lease.fetched(Fetched {
        tier: Some(tier),
        encoding,
        certificate_exception,
        origin,
        robots_txt: None,
        final_url: None,
    });
}

/// The handler request of one attempt, bounded by its lease: sent to the
/// program's handler through `context`'s Client, or, for a code-free crawl,
/// handled by the engine itself with `code_free` (ADR 0103). The moment it
/// goes out is kept in `sent_at`.
async fn handled(
    run: &Arc<CrawlRun>,
    context: &CallContext,
    code_free: Option<&CodeFree>,
    params: &CrawlRequestHandleParams,
    sent_at: &Mutex<Option<SystemTime>>,
    lease: &WorkItemLease,
) -> Answer {
    *sent_at.lock().await = Some(run.identity().clock().wall());
    if let Some(code_free) = code_free {
        return tokio::select! {
            biased;
            handled = code_free.handled(params, run.identity().point_in_time()) => match handled {
                Ok(handled) => Answer::Handled(handled),
                Err(error) => failed(&error),
            },
            _ = lease.ended() => Answer::LeaseEnded,
        };
    }
    match context
        .client()
        .send_noted::<CrawlRequestHandled>(&CRAWL_REQUEST_HANDLE, params, |id| {
            lease.handler_sent(id.clone());
        })
        .await
    {
        Err(_) => Answer::ClientGone,
        Ok(mut sent) => tokio::select! {
            biased;
            answer = sent.answer() => match answer {
                Ok(handled) => Answer::Handled(handled),
                Err(ClientRequestError::Failed { code, details, .. }) if given_back(&code, &details) => {
                    Answer::Released
                }
                Err(ClientRequestError::Failed { code, retryable, message, details }) => {
                    match escaped_refusal(&code, &details) {
                        Some(reason) => Answer::Refused(reason),
                        None => Answer::failed(AttemptFailure::entered(
                            code, retryable, message, details,
                        )),
                    }
                }
                Err(ClientRequestError::Malformed(message)) => {
                    Answer::failed(AttemptFailure::named(HANDLER_FAILED.name, false, message))
                }
                Err(_) => Answer::ClientGone,
            },
            _ = lease.ended() => {
                sent.cancel().await;
                let after = watch::after(
                    run.identity().metrics(),
                    late(Arc::clone(run), lease.clone(), sent),
                );
                run.identity().spawn(after);
                Answer::LeaseEnded
            }
        },
    }
}

/// Whether a handler's failure `code` with `details` gives its request
/// back: a `call_cancelled` the program raised by stopping the call itself,
/// nothing closed under it, as dropping `serve` or one `CrawlCall` answers
/// (ADR 0102). A `call_cancelled` the browser raised, or one that closed
/// the page under the handler, is the handler's failure.
fn given_back(code: &str, details: &Map<String, Value>) -> bool {
    code == CALL_CANCELLED.name
        && serde_json::from_value::<CallCancelledDetails>(Value::Object(details.clone())).is_ok_and(
            |details| {
                matches!(
                    details,
                    CallCancelledDetails {
                        by: CancelledBy::Program,
                        closed: None,
                        ..
                    }
                )
            },
        )
}

/// One more attempt in `goodfetch.work_item.leased`, until the answer
/// drops.
pub(super) fn leased_count(run: &RunIdentity) -> Counted {
    let counter = run
        .metrics()
        .meter()
        .i64_up_down_counter(WORK_ITEM_LEASED.name)
        .with_description(WORK_ITEM_LEASED.description)
        .with_unit(WORK_ITEM_LEASED.unit)
        .build();
    Counted::new(counter, Vec::new())
}

/// The answer of an attempt whose lease ended first: a result is a late
/// commit, refused with `lease_lost` and its Records discarded; a failure,
/// such as the cancel the Client honoured, changes nothing.
async fn late(run: Arc<CrawlRun>, lease: WorkItemLease, mut sent: Sent<CrawlRequestHandled>) {
    tokio::select! {
        biased;
        () = run.identity().owner().cancelled() => {}
        answer = sent.answer() => {
            if answer.is_ok() {
                match lease.commit(run.state(), run.keys().secrets().mask().masks(), run.identity().point_in_time()).await {
                    Err(CommitError::LeaseLost) => record_outcome(run.identity(), LEASE_LOST.name),
                    Err(CommitError::RunState(error)) => {
                        tracing::debug!(%error, run_id = %run.identity().id(), "a late answer was not written");
                    }
                    Ok(_) => {}
                }
            }
        }
    }
}

/// What an attempt's answer says of the Session that served it: a
/// committed answer is a success, a block or a failed Page check scores it
/// down, and any other ending, a skip or the handler's own failure, says
/// nothing of it.
pub(super) fn effect(answer: &Answer) -> Effect {
    match answer {
        Answer::Handled(CrawlRequestHandled { skipped: None, .. })
        | Answer::Unchanged
        | Answer::Gone => Effect::Success,
        Answer::Failed(failure) => match failure.why() {
            Why::Blocked(cause) => Effect::Blocked(cause.clone()),
            Why::PageCheckFailed { .. } => Effect::PageCheckFailed,
            Why::LoggedOut => Effect::LoggedOut,
            _ => Effect::Neutral,
        },
        Answer::Handled(CrawlRequestHandled {
            skipped: Some(_), ..
        })
        | Answer::Refused(_)
        | Answer::HookSkipped(_)
        | Answer::RobotsTxtUnreachable(_)
        | Answer::HopsRobotsTxtUnreachable(_)
        | Answer::SourceRead(_)
        | Answer::LeaseEnded
        | Answer::ClientGone
        | Answer::Released => Effect::Neutral,
    }
}

#[cfg(test)]
mod blocking_sample_tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use goodfetch_counted_work::CountedWork;
    use goodfetch_dataset::Datasets;
    use goodfetch_fetch_tier::{BrowserSampleFacts, RemovedFields};
    use goodfetch_protocol::foxhound::crawl::CrawlRequestHandled;
    use goodfetch_protocol::foxhound::dataset::{DatasetDeclaration, RecordData};
    use goodfetch_protocol::page::FormatsRequest;
    use goodfetch_protocol::run::CrawlRequestRef;
    use serde_json::{Map, Value, json};

    use super::{Answer, AttemptFailure, BrowserRun, BrowserSample, blocking_differs};
    use crate::staging::{SetAside, Staging};
    use crate::work_items::AttemptKey;

    fn handled() -> Answer {
        Answer::Handled(CrawlRequestHandled::default())
    }

    fn staged(records: &[Value]) -> SetAside {
        let datasets = Datasets::declare(&[DatasetDeclaration {
            name: "pages".to_owned(),
            schema: None,
            key: Vec::new(),
        }])
        .unwrap();
        let checked = datasets
            .check_pushed(
                "pages",
                records
                    .iter()
                    .map(|value| RecordData::of(value).unwrap())
                    .collect(),
                &CountedWork::default(),
            )
            .unwrap();
        let staging = Staging::default();
        let request = Arc::new(CrawlRequestRef {
            id: "1".to_owned(),
            url: "http://clean-up.test/needs-script".to_owned(),
            label: "page".to_owned(),
        });
        staging.open(request, 1);
        staging
            .push_with_fields("1", 1, checked, None)
            .unwrap()
            .unwrap();
        staging.set_aside(AttemptKey::new("1", 1)).unwrap()
    }

    fn run(answer: Answer, removed_fields: RemovedFields) -> BrowserRun {
        BrowserRun {
            answer,
            encoding: Some("UTF-8".to_owned()),
            ended_at: Some("http://clean-up.test/needs-script".to_owned()),
            sample_facts: BrowserSampleFacts {
                lists_blocked: 1,
                lists_blocked_wall: 0,
                removed_fields,
            },
            document: None,
        }
    }

    fn wall_failure(cause: &str) -> Answer {
        let mut details = Map::new();
        details.insert("cause".to_owned(), json!(cause));
        Answer::failed(AttemptFailure::entered(
            "blocked".to_owned(),
            false,
            "wall".to_owned(),
            details,
        ))
    }

    #[test]
    fn differs_when_blocking_off_adds_content_and_ignores_removed_fields() {
        let none = BTreeSet::new();
        let on = run(handled(), RemovedFields::EMPTY);
        let on_staged = staged(&[json!({ "title": "Article", "text": "" })]);
        let off = run(handled(), RemovedFields::EMPTY);
        let off_staged = staged(&[json!({ "title": "Article", "text": "Rendered by script" })]);
        assert!(blocking_differs(
            BrowserSample {
                run: &on,
                staged: Some(&on_staged),
            },
            BrowserSample {
                run: &off,
                staged: Some(&off_staged),
            },
            &none,
            false
        ));

        // When extraction's removal report lists `text`, a difference confined
        // to `text` is ignored by weighing (issue 1637).
        let text_request: FormatsRequest = serde_json::from_value(json!({ "text": true })).unwrap();
        let on_removed = run(handled(), RemovedFields::of_request(&text_request));
        let on_removed_staged = staged(&[json!({ "title": "Article", "text": "Clean" })]);
        let off_removed = run(handled(), RemovedFields::EMPTY);
        let off_removed_staged = staged(&[json!({ "title": "Article", "text": "Clean + ad" })]);
        assert!(!blocking_differs(
            BrowserSample {
                run: &on_removed,
                staged: Some(&on_removed_staged),
            },
            BrowserSample {
                run: &off_removed,
                staged: Some(&off_removed_staged),
            },
            &none,
            false
        ));
    }

    #[test]
    fn wall_domains_ignores_wall_only_difference_while_outside_keeps_blocking_off() {
        let none = BTreeSet::new();
        let on = run(handled(), RemovedFields::EMPTY);
        let on_staged = staged(&[json!({ "title": "Article" })]);
        let off_wall = run(wall_failure("consent_required"), RemovedFields::EMPTY);
        assert!(!blocking_differs(
            BrowserSample {
                run: &on,
                staged: Some(&on_staged),
            },
            BrowserSample {
                run: &off_wall,
                staged: None,
            },
            &none,
            true
        ));
        assert!(blocking_differs(
            BrowserSample {
                run: &on,
                staged: Some(&on_staged),
            },
            BrowserSample {
                run: &off_wall,
                staged: None,
            },
            &none,
            false
        ));
    }

    #[test]
    fn sample_fallback_continues_to_browser_on_ip_block_and_response_not_ok_only() {
        let mut not_ok_details = Map::new();
        not_ok_details.insert("status".to_owned(), json!(403));
        let not_ok = Answer::failed(AttemptFailure::entered(
            super::RESPONSE_NOT_OK.name.to_owned(),
            false,
            "http://rungs.localhost/identity/1 answered 403.".to_owned(),
            not_ok_details,
        ));
        assert!(super::On::sample_http_failure_fallback(not_ok, false).is_ok());

        let ip_block = wall_failure("ip_block");
        assert!(super::On::sample_http_failure_fallback(ip_block, false).is_ok());

        let mut unavailable_details = Map::new();
        unavailable_details.insert("status".to_owned(), json!(503));
        let unavailable = Answer::failed(AttemptFailure::entered(
            goodfetch_protocol::foxhound::crawl::RESPONSE_UNAVAILABLE
                .name
                .to_owned(),
            true,
            "http://rungs.localhost/busy answered 503.".to_owned(),
            unavailable_details,
        ));
        assert!(super::On::sample_http_failure_fallback(unavailable, false).is_err());

        let rate_limited = wall_failure("rate_limit");
        assert!(super::On::sample_http_failure_fallback(rate_limited, false).is_err());
        assert!(super::On::sample_http_failure_fallback(Answer::LeaseEnded, false).is_err());
    }

    /// On an exempt Session (ADR 0056), `sample_http_failure_fallback` falls
    /// through to the browser on every retiring Block cause (including `429`
    /// `rate_limit`, `challenge`, `captcha`, and `ip_block`), while non-retiring
    /// causes (`payment_required`, `consent_required`) and non-block failures
    /// still return `Err`.
    #[test]
    fn exempt_sample_fallback_continues_to_browser_on_retiring_blocks() {
        assert!(
            super::On::sample_http_failure_fallback(wall_failure("rate_limit"), true).is_ok(),
            "exempt sample must fall through to browser on rate_limit"
        );
        assert!(
            super::On::sample_http_failure_fallback(wall_failure("challenge"), true).is_ok(),
            "exempt sample must fall through to browser on challenge"
        );
        assert!(
            super::On::sample_http_failure_fallback(wall_failure("captcha"), true).is_ok(),
            "exempt sample must fall through to browser on captcha"
        );
        assert!(
            super::On::sample_http_failure_fallback(wall_failure("ip_block"), true).is_ok(),
            "exempt sample must fall through to browser on ip_block"
        );
        assert!(
            super::On::sample_http_failure_fallback(wall_failure("payment_required"), true)
                .is_err(),
            "exempt sample must not fall through on non-retiring payment_required"
        );
        assert!(
            super::On::sample_http_failure_fallback(wall_failure("consent_required"), true)
                .is_err(),
            "exempt sample must not fall through on non-retiring consent_required"
        );
        assert!(super::On::sample_http_failure_fallback(Answer::LeaseEnded, true).is_err());
    }
}
