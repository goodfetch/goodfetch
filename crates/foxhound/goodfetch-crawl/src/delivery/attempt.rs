//! One attempt of a crawl's delivery (ADRs 0004, 0006, 0020, 0024, 0040,
//! 0086, 0093, 0104, 0118, 0129, and 0139): its `crawl_request.handle`
//! request to a serving Connection bounded by its lease, executed across
//! Fetch tiers via [`plan`] and [`tier_driver`] and settled with explicit
//! [`Attempt`] outputs. When the lease ends first, the request is cancelled
//! with `$/cancel` and a late answer is refused with `lease_lost`. A panic
//! inside the attempt or a spawned task ends failed with `engine_panicked`
//! through [`Watch`] while preserving any drawn escalated Session via
//! [`tier_driver::EscalatedSlot`].

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_engine::CallContext;
use goodfetch_engine::CallError;
use goodfetch_engine::admission::SecondCopies;
use goodfetch_engine::client::{ClientRequestError, Sent};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::metrics::Counted;
use goodfetch_engine::retry_after::RetryAfter;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::runs::outcome::record_outcome;
use goodfetch_engine::settings::Resolved;
use goodfetch_fetch_tier::{
    FetchFailure, FetchTiers, HandOver, HopChecks, HttpTier, PooledSession, Redirected, Request,
    RobotsTxtCopies, RunHandOver, SitePreferences,
};
use goodfetch_frontier::revisit::RevisitHeaders;
use goodfetch_protocol::connection::{CALL_CANCELLED, CallCancelledDetails, CancelledBy};
use goodfetch_protocol::foxhound::continuous::{RevisitChangeCheck, RevisitOnUnchanged};
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_REQUEST_HANDLE, CrawlRequestHandleParams, CrawlRequestHandled, HANDLER_FAILED,
    LEASE_LOST, RESPONSE_NOT_OK, WORK_ITEM_LEASED,
};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::foxhound::session_pool::ServingSession;
use goodfetch_protocol::page::PageResponse;
use goodfetch_protocol::settings::SESSION_PAGE_CHECK;
use goodfetch_protocol::settings::page_check::PageCheck;
use goodfetch_session_pool::{Effect, PoolKey, PoolSettings, SendsFrom};
use serde_json::{Map, Value};

use super::document_answer::{self, Document};
use super::failure::{AttemptFailure, Why};
use super::watch::{self, Watch};
use crate::code_free::CodeFree;
use crate::crawl_run::CrawlRun;
use crate::hooks::Hooks;
use crate::lease::{CommitError, WorkItemLease};
use crate::progress::SharedInFlight;
use crate::run_state::{Asking, PoolStatus};
use crate::tier_choice::{AttemptPlan, ForcedOutcome, ForcedSample, Sampled, Weighed};
use crate::tier_race::Raced;
use crate::work_items::Leased;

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
mod plan;
mod race;
mod record_stage;
mod site_preferences;
mod source_fetch;
mod tier_driver;

pub(super) use learning::{Lessons, learns};
pub(super) use lease::handler_lease;
use site_preferences::{escaped_refusal, share_robots_txt};
use tier_driver::{AttemptCtx, EscalatedSlot, RunSession, TierOutcome};

/// The Error code of a page the site refused, which Collie's page raises
/// with the Block cause in its details (ADRs 0035 and 0079), and the call
/// that moves a request to the browser when a Challenge escalates it.
const BLOCKED: &str = goodfetch_protocol::page::BLOCKED.name;

/// The Error code of a page that failed its Page check (ADR 0006), which
/// scores its Session down.
const PAGE_CHECK_FAILED: &str = goodfetch_protocol::page::PAGE_CHECK_FAILED.name;

/// How an attempt's document ended unserved: its answer, the redirect hops
/// its chain followed before a hop ended it `skipped` (ADR 0120), plus any
/// `sent_at` (cut response head) or `revisit_meta` (304 Not Modified)
/// observed before returning.
pub(super) struct Unserved {
    pub(super) answer: Answer,
    pub(super) redirects: Arc<[Redirected]>,
    pub(super) sent_at: Option<SystemTime>,
    pub(super) revisit_meta: Option<Box<RevisitMeta>>,
}

impl From<Answer> for Unserved {
    fn from(answer: Answer) -> Self {
        Self {
            answer,
            redirects: Arc::new([]),
            sent_at: None,
            revisit_meta: None,
        }
    }
}

/// How an attempt ended, before its outcome is committed.
pub(super) enum Answer {
    /// The handler answered.
    Handled(CrawlRequestHandled),
    /// The handler failed, or answered no result.
    Failed(Box<AttemptFailure>),
    /// The request ended `skipped` before its handler ran.
    Refused(SkipReason),
    /// A `before_request` Hook ended the request with `skip(message)` (ADR 0104).
    HookSkipped(String),
    /// Its origin's robots.txt answered 429 or 5xx, or no answer, with no
    /// earlier copy to apply (ADR 0086).
    RobotsTxtUnreachable(String),
    /// The same of a redirect hop on another domain key than the request's.
    HopsRobotsTxtUnreachable(String),
    /// A sitemap or syndication feed's fetch read its entries (ADRs 0093 and 0139).
    SourceRead(crate::attempt_outcome::SourceDocument),
    /// A Continuous crawl revisit found the page unchanged under
    /// `revisit.on_unchanged: skip` (ADR 0139).
    Unchanged,
    /// A Continuous crawl revisit answered 404 or 410 on `revisit.gone_after`
    /// revisits in a row (ADR 0139).
    Gone,
    /// The lease ended with no answer.
    LeaseEnded,
    /// The program's Connection ended.
    ClientGone,
    /// The program gave the request back unhandled (ADRs 0093 and 0102).
    Released,
}

impl Answer {
    /// The answer of an attempt that failed with `failure`.
    pub(super) fn failed(failure: AttemptFailure) -> Self {
        Self::Failed(Box::new(failure))
    }

    /// Whether the attempt ended with no answer of its handler to run
    /// again on another tier.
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

/// What an attempt is handled with beside its tier.
pub(super) struct Handling {
    pub(super) hand_over: Arc<HandOver>,
    pub(super) code_free: Option<Arc<CodeFree>>,
    pub(super) hooks: Arc<Hooks>,
    pub(super) feed_staging: Option<AttemptFeedStaging>,
}

#[derive(Clone, Copy, Default)]
struct SessionFlags {
    status: PoolStatus,
    holds_login: bool,
}

/// The tier an attempt's request takes and what it is fetched with.
pub(super) struct Tiering {
    tiers: FetchTiers,
    http: Option<HttpTier>,
    plan: AttemptPlan,
    light: bool,
    blocking_off: bool,
    page_check: Option<PageCheck>,
    second_copies: SecondCopies,
    sends_from: SendsFrom,
    session_flags: SessionFlags,
    transport: Option<TransportSession>,
    site_files: Option<ServingSession>,
    escalating: Option<Escalating>,
    permit: Option<Asking>,
    revisit: RevisitPlan,
    warc: Option<goodfetch_fetch_tier::WarcCapture>,
}

/// What an attempt whose Session sends from its own transport asks the
/// crawl's Run state through, as it escalates to the browser (#2416).
pub(super) struct Escalating {
    pub(super) asking: Asking,
    pub(super) labels: Arc<crate::labels::Declared>,
    pub(super) pool: PoolKey,
    pub(super) settings: PoolSettings,
}

/// The Session a sample's `http` run, or a race's first request, is sent
/// from, from its own transport.
pub(super) struct TransportSession {
    pub(super) session: ServingSession,
    pub(super) in_browser: PooledSession,
    pub(super) http: Option<HttpTier>,
}

impl Tiering {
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

    pub(super) fn blocking_off(mut self, blocking_off: bool) -> Self {
        self.blocking_off = blocking_off;
        self
    }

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

    pub(super) fn warc(&self) -> Option<&goodfetch_fetch_tier::WarcCapture> {
        self.warc.as_ref()
    }

    pub(super) fn revisiting(mut self, revisit: RevisitPlan) -> Self {
        self.revisit = revisit;
        self
    }

    pub(super) fn permitting(mut self, permit: Option<Asking>) -> Self {
        self.permit = permit;
        self
    }

    pub(super) fn sending(
        mut self,
        sends_from: SendsFrom,
        transport: Option<TransportSession>,
    ) -> Self {
        self.sends_from = sends_from;
        self.transport = transport;
        self
    }

    pub(super) fn session_flags(mut self, status: PoolStatus, holds_login: bool) -> Self {
        self.session_flags = SessionFlags {
            status,
            holds_login,
        };
        self
    }

    pub(super) fn reading_site_files(mut self, site_files: Option<ServingSession>) -> Self {
        self.site_files = site_files;
        self
    }

    pub(super) fn escalating(mut self, escalating: Option<Escalating>) -> Self {
        self.escalating = escalating;
        self
    }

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

/// What every attempt of `run` hands over alike with its pages, built once
/// as its delivery opens, never per attempt (ADR 0138).
pub(crate) async fn run_hand_over(
    run: &CrawlRun,
    settings: &Resolved,
    http: Option<&HttpTier>,
    egress: &Arc<Policy>,
    hops: Arc<dyn HopChecks>,
) -> Arc<RunHandOver> {
    let site_preferences = SitePreferences::of(settings);
    let replaying = run.is_replaying();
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
    pub(super) handler_ran: bool,
    pub(super) handles_429: bool,
    pub(super) from_backend: bool,
}

impl RateLimitEligibility {
    pub(super) const fn permits_rate_limit_retry(self) -> bool {
        !self.handler_ran && !self.handles_429 && !self.from_backend
    }
}

pub(super) struct Attempt {
    pub(super) server: usize,
    pub(super) leased: Leased,
    _counted: Counted,
    pub(super) session: ServingSession,
    pub(super) transport: Option<ServingSession>,
    pub(super) transport_answered: bool,
    pub(super) site_files: Option<ServingSession>,
    pub(super) escalated: Option<ServingSession>,
    pub(super) lease: WorkItemLease,
    pub(super) answer: Answer,
    pub(super) sampled: Option<(Sampled, Weighed, bool)>,
    pub(super) forced: Option<(ForcedSample, ForcedOutcome)>,
    pub(super) raced: Option<(Raced, Duration)>,
    pub(super) warc_exchanges: Vec<goodfetch_engine::response_recording::SanitizedExchange>,
    pub(super) document: Option<Document>,
    pub(super) handed_at: Option<SystemTime>,
    pub(super) moved: bool,
    pub(super) refused: bool,
    pub(super) domain_key: Option<String>,
    pub(super) response_origin: Option<goodfetch_protocol::foxhound::provenance::ResponseOrigin>,
    pub(super) rate_limit: RateLimitEligibility,
    pub(super) revisit_meta: Option<RevisitMeta>,
    pub(super) discovered_feeds: Vec<String>,
    pub(super) waiting_for_admission: Option<goodfetch_protocol::governor::WorkKind>,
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

/// Runs one attempt bounded by its lease and [`Watch`], returning its
/// settled [`Attempt`] record.
pub(super) async fn attempt(mut args: AttemptArgs<'_>) -> Attempt {
    let handles_429 = args.handling.hand_over.handle_statuses.contains(&429);
    let from_backend = args
        .tiering
        .http
        .as_ref()
        .is_some_and(goodfetch_fetch_tier::HttpTier::has_backend);
    let attempt_pages = args
        .tiering
        .tiers
        .attempt_pages(Arc::clone(&args.handling.hand_over));
    let mut permit = args.tiering.permit.take();
    let escalated_slot = EscalatedSlot::default();
    let ran = {
        let ctx = AttemptCtx {
            run: &args.run,
            context: &args.context,
            leased: &args.leased,
            lease: &args.lease,
            hand_over: &args.handling.hand_over,
            attempt_pages: &attempt_pages,
            code_free: args.handling.code_free.as_deref(),
            hooks: &args.handling.hooks,
            feed_staging: args.handling.feed_staging.as_ref(),
            in_flight: &args.in_flight,
            lessons: args.lessons,
            watch: &args.watch,
            revisit: &args.tiering.revisit,
            http: args.tiering.http.as_ref(),
            escalated_to: &escalated_slot,
        };
        let session = RunSession {
            session: &args.session,
            in_browser: &args.in_browser,
            http: args.tiering.http.as_ref(),
            sends_from: args.tiering.sends_from,
            exempt: args.tiering.session_flags.status == PoolStatus::Exempt,
            holds_login: args.tiering.session_flags.holds_login,
        };
        // Boxed: the attempt's future is large, and the watch holds it only
        // while it runs.
        args.watch
            .ended(Box::pin(plan::run_plan(
                &ctx,
                session,
                &args.tiering,
                &mut permit,
            )))
            .await
    };
    drop(attempt_pages);
    let escalated = escalated_slot.into_session();
    let (ran_ok, plan_outcome) = unpack_plan_outcome(ran);
    let hand_over = &args.handling.hand_over;
    let cut_head = match &plan_outcome.outcome.answer {
        Answer::Failed(failure) if ran_ok => failure.cut_head(),
        _ => None,
    };
    note_unparsable_retry_after(
        args.run.identity(),
        hand_over,
        plan_outcome.outcome.document.as_deref(),
        cut_head,
    )
    .await;
    let waiting_for_admission = args
        .in_flight
        .lock()
        .await
        .take_admission_wait_loss(&args.leased.crawl_request.id);
    let domain_key = answering_domain_key(
        &hand_over.of_run.keys,
        &args.leased.waiting.key,
        plan_outcome.outcome.document.as_deref(),
        cut_head,
        plan_outcome.outcome.rewritten_url.as_ref(),
    );
    let handler_ran = ran_ok && plan_outcome.outcome.sticky.handler_ran;
    finish_attempt(
        args,
        ran_ok,
        plan_outcome,
        escalated,
        domain_key,
        RateLimitEligibility {
            handler_ran,
            handles_429,
            from_backend,
        },
        waiting_for_admission,
    )
}

fn unpack_plan_outcome(ran: Result<plan::PlanOutcome, CallError>) -> (bool, plan::PlanOutcome) {
    match ran {
        Ok(plan_outcome) => (true, plan_outcome),
        Err(panicked) => (
            false,
            plan::PlanOutcome {
                outcome: TierOutcome::from_answer(Answer::failed(AttemptFailure::panicked(
                    &panicked,
                ))),
                sampled: None,
                forced: None,
                raced: None,
                transport_answered: false,
            },
        ),
    }
}

fn finish_attempt(
    args: AttemptArgs<'_>,
    ran: bool,
    plan_outcome: plan::PlanOutcome,
    escalated: Option<ServingSession>,
    domain_key: Option<String>,
    rate_limit: RateLimitEligibility,
    waiting_for_admission: Option<goodfetch_protocol::governor::WorkKind>,
) -> Attempt {
    let plan::PlanOutcome {
        outcome,
        sampled,
        forced,
        raced,
        transport_answered,
    } = plan_outcome;
    Attempt {
        document: outcome.document.filter(|_| ran).map(|d| *d),
        handed_at: outcome.sent_at.filter(|_| ran),
        moved: ran && outcome.sticky.moved,
        refused: ran && outcome.sticky.refused,
        domain_key,
        response_origin: outcome.response_origin.filter(|_| ran),
        rate_limit,
        revisit_meta: outcome.revisit_meta.filter(|_| ran).map(|m| *m),
        discovered_feeds: if ran {
            outcome.discovered_feeds
        } else {
            Vec::new()
        },
        server: args.server,
        leased: args.leased,
        _counted: args.counted,
        session: args.session,
        transport: args.tiering.transport.map(|drawn| drawn.session),
        transport_answered: ran && transport_answered,
        site_files: args.tiering.site_files,
        escalated,
        lease: args.lease,
        answer: outcome.answer,
        sampled,
        forced,
        raced,
        warc_exchanges: take_warc_exchanges(ran, args.tiering.warc.as_ref()),
        waiting_for_admission,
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

/// Notes in `run`'s Run trace, through the attempt's `hand_over`, any
/// unparsable `Retry-After` on a 429, 502, 503 or 504 response (ADR 0118).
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

const NOT_OK_FIX: &str =
    "List the status in `crawl.handle_statuses` for the handler to be given the response as it is.";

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
                Value::from(goodfetch_engine::retry_after::detail(until))
            }
            _ => Value::Null,
        };
        let mut details = Map::new();
        details.insert("url".to_owned(), Value::from(response.url.as_str()));
        details.insert("status".to_owned(), Value::from(status));
        details.insert(super::failure::RETRY_AFTER.to_owned(), retry_after);
        details.insert("fix".to_owned(), Value::from(UNAVAILABLE_FIX));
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
    let mut details = Map::new();
    details.insert("url".to_owned(), Value::from(response.url.as_str()));
    details.insert("status".to_owned(), Value::from(status));
    details.insert("fix".to_owned(), Value::from(NOT_OK_FIX));
    Some(AttemptFailure::entered(
        RESPONSE_NOT_OK.name.to_owned(),
        RESPONSE_NOT_OK.retryable,
        format!("{} answered {status}.", response.url),
        details,
    ))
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
    serde_json::from_value::<Option<PageCheck>>(value).ok()?
}

fn failed(error: &CallError) -> Answer {
    ended(AttemptFailure::entered(
        error.code().to_owned(),
        error.retryable(),
        error.message().to_owned(),
        error.details().cloned().unwrap_or_default(),
    ))
}

fn fetch_failed(failure: &FetchFailure) -> Answer {
    let mut attempt = AttemptFailure::of_fetch(failure);
    if matches!(attempt.why(), Why::Unavailable(Some(300..=399))) && attempt.retry_after().is_some()
    {
        attempt.retryable = false;
    }
    ended(attempt)
}

fn ended(failure: AttemptFailure) -> Answer {
    match failure.why() {
        Why::PageCheckFailed {
            noindex: Some((url, status)),
        } => decoy::noindexed(url, *status),
        _ => Answer::failed(failure),
    }
}

/// The handler request of one attempt, bounded by its lease, returning both
/// the handler's [`Answer`] and the wall-clock timestamp when it went out.
async fn handled(
    run: &Arc<CrawlRun>,
    context: &CallContext,
    code_free: Option<&CodeFree>,
    params: &CrawlRequestHandleParams,
    lease: &WorkItemLease,
) -> (Answer, SystemTime) {
    let sent_at = run.identity().clock().wall();
    if let Some(code_free) = code_free {
        let answer = tokio::select! {
            biased;
            handled = code_free.handled(params, run.identity().point_in_time()) => match handled {
                Ok(handled) => Answer::Handled(handled),
                Err(error) => failed(&error),
            },
            _ = lease.ended() => Answer::LeaseEnded,
        };
        return (answer, sent_at);
    }
    let answer = match context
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
                    if let Some(reason) = escaped_refusal(&code, &details) {
                        Answer::Refused(reason)
                    } else {
                        record_handler_failure_timeline(
                            run,
                            params,
                            &code,
                            &message,
                            Some(&details),
                        )
                        .await;
                        Answer::failed(AttemptFailure::entered(
                            code, retryable, message, details,
                        ))
                    }
                }
                Err(ClientRequestError::Malformed(message)) => {
                    record_handler_failure_timeline(
                        run,
                        params,
                        HANDLER_FAILED.name,
                        &message,
                        None,
                    )
                    .await;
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
    };
    (answer, sent_at)
}

async fn record_handler_failure_timeline(
    run: &CrawlRun,
    params: &CrawlRequestHandleParams,
    code: &str,
    message: &str,
    details: Option<&Map<String, Value>>,
) {
    if !run.trace().is_timeline_active() {
        return;
    }
    let exception = details
        .and_then(|map| goodfetch_engine::run_trace::extract_exception_from_details(map, message))
        .unwrap_or_else(|| goodfetch_protocol::run_trace::TimelineException {
            exception_type: match details {
                None => "MalformedAnswer".to_owned(),
                Some(_) if code == HANDLER_FAILED.name => "Error".to_owned(),
                Some(_) => code.to_owned(),
            },
            message: message.to_owned(),
        });
    let _ = run
        .trace()
        .record_handler_failure(goodfetch_engine::run_trace::HandlerFailureEntry {
            name: Some(params.crawl_request.label.clone()),
            operation: Some(CRAWL_REQUEST_HANDLE.name.to_owned()),
            page_id: Some(params.page_id.0.clone()),
            url: Some(params.crawl_request.url.clone()),
            outcome: code.to_owned(),
            exception,
            message: None,
        })
        .await;
}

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

/// One more attempt in `goodfetch.work_item.leased`, until the answer drops.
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

/// What an attempt's answer says of the Session that served it.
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
