//! Per-tier attempt execution primitives: immutable [`AttemptCtx`], active
//! [`RunSession`], panic-safe [`EscalatedSlot`], explicit [`TierOutcome`]
//! values with committing-run-wins and sticky-OR merge rules, and shared
//! hook, handler, status, Revisit, and Provenance helpers.

mod document;
mod hooks;
mod navigated;

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

use goodfetch_engine::CallContext;
use goodfetch_engine::CallError;
use goodfetch_engine::response_cache::WallAllowance;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_fetch_tier::{
    AttemptPages, BrowserSampleFacts, Chosen, FetchTiers, HandOver, HttpTier, Judged, PageFacts,
    PooledSession, Redirected, RemovedFields, ReplayPlan, TierChoice, light_browser_unsent,
};
use goodfetch_frontier::revisit::RevisitHeaders;
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::continuous::RevisitOnUnchanged;
use goodfetch_protocol::foxhound::crawl::{CrawlRequestHandleParams, RESPONSE_NOT_OK};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::hook::CrawlHookStage;
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::foxhound::provenance::{
    CertificateExceptionMark, EncodingProvenance, ResponseOrigin, TierProvenance,
};
use goodfetch_protocol::foxhound::session_pool::ServingSession;
use goodfetch_protocol::page::{NAVIGATION_FAILED, PageId, PageResponse};
use goodfetch_protocol::settings::page_check::PageCheck;
use goodfetch_session_pool::SendsFrom;
use goodfetch_session_pool::escalation::{self, Action, Met};

use super::super::document_answer::Document;
use super::super::failure::AttemptFailure;
use super::super::watch::Watch;
use super::decoy;
use super::hook_call;
use super::learning::Lessons;
use super::permit::PermitTarget;
use super::site_preferences::SitePrefTarget;
use super::{
    Answer, AttemptFeedStaging, BLOCKED, PageRead, RevisitMeta, RevisitPlan, Tiering, failed,
    hex_signature, run_page_check, status_failure,
};
use crate::code_free::CodeFree;
use crate::crawl_run::CrawlRun;
use crate::hooks::Hooks;
use crate::lease::WorkItemLease;
use crate::progress::SharedInFlight;
use crate::work_items::{Fetched, Leased};

pub(super) use document::{document, found, on_http};
pub(super) use navigated::{
    BrowserRunArgs, LightRunArgs, browser, browser_run, check_browser_start, on_light,
    open_browser_page,
};

/// The tier a sample's cheaper run takes: `http`, chosen by no one.
pub(super) const SAMPLED: TierChoice = TierChoice {
    tier: FetchTier::Http,
    forced: None,
};

/// The tier a sample's light run takes: `light_browser`, chosen by no one.
pub(super) const LIGHT_SAMPLED: TierChoice = TierChoice {
    tier: FetchTier::LightBrowser,
    forced: None,
};

/// The tier a sample's run replaying its browser's calls takes, and a
/// learned one's: `discovered_api`, chosen by no one.
pub(super) const REPLAYED: TierChoice = TierChoice {
    tier: FetchTier::DiscoveredApi,
    forced: None,
};

/// The tier a browser-fetch the engine chose serves its page on, a
/// race's, a sample's under `fetch.http_from: learned` and a Label's
/// learned onto `browser_fetch`: `http`, sent from inside the Session's
/// browser, chosen by no one. Provenance names `browser_fetch`, the tier
/// that sent it; its handler is told `http`, the tier its page serves as.
pub(super) const FETCHED: TierChoice = SAMPLED;

/// The browser's tier, chosen by no one.
pub(super) const BROWSER: TierChoice = TierChoice {
    tier: FetchTier::Browser,
    forced: None,
};

/// Panic-safe out-of-future slot retaining a browser Session drawn during
/// escalation from a transport-only Session (#2416), so a panic inside
/// [`Watch::ended`] still returns that Session during settlement.
#[derive(Default)]
pub(super) struct EscalatedSlot {
    drawn: OnceLock<(ServingSession, PooledSession)>,
}

impl EscalatedSlot {
    /// Stores the drawn escalated Session once and borrows it for the
    /// remainder of the attempt.
    pub(super) fn store(
        &self,
        session: ServingSession,
        in_browser: PooledSession,
    ) -> &(ServingSession, PooledSession) {
        self.drawn.get_or_init(|| (session, in_browser))
    }

    /// Consumes the slot after [`Watch::ended`] returns, returning the drawn
    /// Session even if the attempt panicked.
    pub(super) fn into_session(self) -> Option<ServingSession> {
        self.drawn.into_inner().map(|(session, _)| session)
    }
}

/// Immutable attempt-lifetime borrowed context shared across every tier run
/// in an attempt.
#[derive(Clone, Copy)]
pub(super) struct AttemptCtx<'a> {
    pub(super) run: &'a Arc<CrawlRun>,
    pub(super) context: &'a CallContext,
    pub(super) leased: &'a Leased,
    pub(super) lease: &'a WorkItemLease,
    pub(super) hand_over: &'a Arc<HandOver>,
    pub(super) attempt_pages: &'a AttemptPages,
    pub(super) code_free: Option<&'a CodeFree>,
    pub(super) hooks: &'a Hooks,
    pub(super) feed_staging: Option<&'a AttemptFeedStaging>,
    pub(super) in_flight: &'a SharedInFlight,
    pub(super) lessons: &'a Lessons,
    pub(super) watch: &'a Watch,
    pub(super) revisit: &'a RevisitPlan,
    pub(super) http: Option<&'a HttpTier>,
    pub(super) escalated_to: &'a EscalatedSlot,
}

/// Active Session state for one tier execution, replacing struct-update
/// copies in escalation and transport-session runs.
#[derive(Clone, Copy)]
pub(super) struct RunSession<'a> {
    pub(super) session: &'a ServingSession,
    pub(super) in_browser: &'a PooledSession,
    pub(super) http: Option<&'a HttpTier>,
    pub(super) sends_from: SendsFrom,
    pub(super) exempt: bool,
    pub(super) holds_login: bool,
}

/// Attempt-sticky boolean flags that OR across every run in a multi-run plan.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) struct StickyFlags {
    pub(super) handler_ran: bool,
    pub(super) moved: bool,
    pub(super) refused: bool,
}

impl StickyFlags {
    pub(super) fn absorb(&mut self, other: Self) {
        self.handler_ran |= other.handler_ran;
        self.moved |= other.moved;
        self.refused |= other.refused;
    }
}

/// Explicit value returned by every tier execution, carrying settled state,
/// sticky attempt flags, and per-tier sample/escalation metadata.
pub(super) struct TierOutcome {
    pub(super) answer: Answer,
    pub(super) document: Option<Box<Document>>,
    pub(super) response_origin: Option<ResponseOrigin>,
    pub(super) sent_at: Option<SystemTime>,
    pub(super) revisit_meta: Option<Box<RevisitMeta>>,
    pub(super) discovered_feeds: Vec<String>,
    pub(super) rewritten_url: Option<goodfetch_frontier::ParsedUrl>,
    pub(super) sticky: StickyFlags,
    pub(super) escalated: Option<&'static str>,
    pub(super) has_document: bool,
    pub(super) encoding: Option<String>,
    pub(super) url: Option<String>,
    pub(super) removed_fields: RemovedFields,
    pub(super) sample_facts: BrowserSampleFacts,
    pub(super) lesson: Option<Box<goodfetch_frontier::Lesson>>,
}

impl TierOutcome {
    pub(super) fn from_answer(answer: Answer) -> Self {
        Self {
            answer,
            document: None,
            response_origin: None,
            sent_at: None,
            revisit_meta: None,
            discovered_feeds: Vec::new(),
            rewritten_url: None,
            sticky: StickyFlags::default(),
            escalated: None,
            has_document: false,
            encoding: None,
            url: None,
            removed_fields: RemovedFields::EMPTY,
            sample_facts: BrowserSampleFacts::default(),
            lesson: None,
        }
    }

    pub(super) fn empty() -> Self {
        Self::from_answer(Answer::LeaseEnded)
    }

    /// Merges sticky flags (`handler_ran`, `moved`, `refused`) from a prior
    /// or discarded run into this committing run while keeping every
    /// committing-run field (`answer`, `document`, `response_origin`,
    /// `sent_at`, `revisit_meta`, `discovered_feeds`, `rewritten_url`).
    pub(super) fn with_sticky(mut self, sticky: StickyFlags) -> Self {
        self.sticky.absorb(sticky);
        self
    }

    /// Committing-run-wins merge against `prior`: keeps `self`'s committing
    /// fields and ORs attempt-sticky flags from `prior`.
    pub(super) fn merge_prior(self, prior: &Self) -> Self {
        self.with_sticky(prior.sticky)
    }
}

/// Whether a document/light tier execution reached the handler/escalation
/// stage or ended before handling.
pub(super) enum TierStep {
    Completed(TierOutcome),
    Ended(TierOutcome),
}

#[derive(Clone, Copy)]
pub(super) struct HttpFetch<'a> {
    pub(super) choice: &'a TierChoice,
    pub(super) plan: Option<&'a ReplayPlan>,
    pub(super) no_wall_test: bool,
}

impl<'a> HttpFetch<'a> {
    pub(super) const fn plain(choice: &'a TierChoice) -> Self {
        Self {
            choice,
            plan: None,
            no_wall_test: false,
        }
    }

    pub(super) const fn no_wall_test(choice: &'a TierChoice) -> Self {
        Self {
            choice,
            plan: None,
            no_wall_test: true,
        }
    }

    pub(super) const fn replayed(choice: &'a TierChoice, plan: Option<&'a ReplayPlan>) -> Self {
        Self {
            choice,
            plan,
            no_wall_test: false,
        }
    }
}

/// What a run on a document tier finds of its served page before the
/// Frontier learns from it or its handler runs, in the one order every
/// run checks it: a document only a guess could read first (ADR 0119), then
/// a block the Block classification finds that the run stops at; each
/// caller then runs the Page check on a page that is neither ([`judged`]).
pub(super) enum Found {
    /// The document declares no encoding and is not UTF-8: the call that
    /// escalates it to the browser, which reads it, under `auto`.
    Unreadable(&'static str),
    /// A block of this cause the run stops at, with the `blocked` it ends
    /// with where it is not moved (`escalation`).
    Blocked(BlockCause, CallError),
    /// Neither: the Page check comes next.
    Readable,
}

/// A page a tier served for an attempt, held until its attempt closes it
/// ([`Served::close`]): dropped before, as the future that holds it is when
/// a race's navigation wins or its attempt is abandoned, it closes on its
/// tiers, so no served page outlives its attempt, nor holds its Run's
/// handles past the Run's end.
pub(super) struct Served<'t> {
    pub(super) tiers: &'t FetchTiers,
    /// The page, until it is closed.
    pub(super) page_id: Option<PageId>,
}

impl Served<'_> {
    /// The page's ID.
    pub(super) fn page_id(&self) -> &PageId {
        self.page_id
            .as_ref()
            .expect("invariant: a served page is held until it is closed")
    }

    /// Closes the page once its handler answered, as [`FetchTiers::close`]
    /// does, and answers what it held as it closed.
    pub(super) fn close(mut self) -> Option<PageFacts> {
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

impl RunSession<'_> {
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
    /// `choice`, whose Session met a block of `cause`, recording `moved` or
    /// `refused` directly on `sticky`.
    pub(super) fn on_block(
        &self,
        sticky: &mut StickyFlags,
        cause: &BlockCause,
        choice: &TierChoice,
        how: Chosen,
    ) -> Action {
        let action = escalation::on_block(cause, &self.met(choice, how));
        match action {
            Action::MoveToBrowser => sticky.moved = true,
            Action::Sample => sticky.refused = true,
            Action::Blocked => {}
        }
        action
    }

    /// Whether `answer`, a handler's on a run as `how` names on `choice`,
    /// names a block that moves the request to the browser; updates
    /// `outcome`'s sticky flags accordingly.
    pub(super) fn moves(
        &self,
        outcome: &mut TierOutcome,
        choice: &TierChoice,
        how: Chosen,
    ) -> bool {
        match &outcome.answer {
            Answer::Failed(failure) => failure.block_cause().is_some_and(|cause| {
                self.on_block(&mut outcome.sticky, cause, choice, how) == Action::MoveToBrowser
            }),
            _ => false,
        }
    }

    /// The client the Session was drawn for (`AttemptPlan::sends_from`)
    /// on the Run's HTTP tier `http`: the hop page of its browser, or its
    /// own transport, keeping its cookies.
    pub(super) fn client(
        &self,
        ctx: &AttemptCtx<'_>,
        tiers: &FetchTiers,
        http: &HttpTier,
    ) -> HttpTier {
        match self.sends_from {
            SendsFrom::Browser => tiers.in_browser(
                http,
                ctx.run.identity(),
                self.in_browser,
                ctx.hand_over,
                ctx.context,
            ),
            SendsFrom::Transport => http.keeping_cookies_of(&self.session.id),
        }
    }
}

/// Where a sample's `http` run, or a race's first request, is sent from, on
/// the Run's HTTP tier as it sends there: the Session drawn for it from the
/// transport when there is one, else the attempt's own on `http`; a failed
/// answer when that Session's tier could not be built.
pub(super) fn sent_from<'a>(
    session: RunSession<'a>,
    tiering: &'a Tiering,
    http: &'a HttpTier,
) -> Result<(RunSession<'a>, &'a HttpTier), Answer> {
    let Some(sample) = &tiering.transport else {
        return Ok((session, http));
    };
    let Some(transport_http) = &sample.http else {
        return Err(Answer::failed(AttemptFailure::named(
            NAVIGATION_FAILED.name,
            true,
            "The crawl's HTTP tier could not be built for the Session drawn to send the request from its own transport, so the request was not fetched."
                .to_owned(),
        )));
    };
    Ok((
        RunSession {
            session: &sample.session,
            in_browser: &sample.in_browser,
            http: Some(transport_http),
            sends_from: SendsFrom::Transport,
            exempt: false,
            holds_login: session.holds_login,
        },
        transport_http,
    ))
}

/// The call that escalated a served page, as it closed once its handler
/// answered (`closed`), setting `outcome.moved` when `blocked` moved the
/// request to the browser (spec #600).
pub(super) fn escalated_call(
    outcome: &mut TierOutcome,
    closed: Option<PageFacts>,
) -> Option<&'static str> {
    let escalated = closed.and_then(|facts| facts.escalated);
    if escalated == Some(BLOCKED) {
        outcome.sticky.moved = true;
    }
    escalated
}

impl AttemptCtx<'_> {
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

    pub(super) fn permit_target(&self) -> PermitTarget<'_> {
        PermitTarget {
            run: self.run,
            leased: self.leased,
            lease: self.lease,
            hand_over: self.hand_over,
        }
    }

    pub(super) fn site_pref_target(&self) -> SitePrefTarget<'_> {
        SitePrefTarget {
            run: self.run,
            leased: self.leased,
            lease: self.lease,
            hand_over: self.hand_over,
        }
    }

    /// The handler request of the attempt on `tier`, its page `page_id`,
    /// its request's own document answered `response`.
    pub(super) fn params(
        &self,
        session: &ServingSession,
        tier: FetchTier,
        page_id: PageId,
        response: Option<PageResponse>,
    ) -> CrawlRequestHandleParams {
        build_handle_params(self.run, self.leased, session, tier, page_id, response)
    }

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

    /// Ends the attempt when `response`'s HTTP status fails the crawl's
    /// status rules (ADRs 0093 and 0118), recording `sent_at` on `outcome`.
    pub(super) fn status_rejected(
        &self,
        response: Option<&PageResponse>,
        forwarded: bool,
        outcome: &mut TierOutcome,
    ) -> Option<Answer> {
        let response = response?;
        let wall = self.run.identity().clock().wall();
        let failure = status_failure(response, forwarded, &self.hand_over.handle_statuses, wall)?;
        outcome.sent_at = Some(wall);
        Some(Answer::failed(failure))
    }

    /// Records Continuous crawl revisit metadata on a document tier and
    /// returns an early [`Answer`] when the revisit skips an unchanged page
    /// (ADR 0139).
    pub(super) fn http_revisit_ending(
        &self,
        facts: &PageFacts,
        tier: FetchTier,
        how: Chosen,
        outcome: &mut TierOutcome,
    ) -> Option<Answer> {
        if !self.revisit.continuous || matches!(how, Chosen::Sample(_)) {
            return None;
        }
        self.record_page(
            tier,
            facts.response.as_ref(),
            facts.signature.map(hex_signature),
            outcome,
        )
        .then_some(Answer::Unchanged)
    }

    /// The browser always uses the Page signature. Other tiers follow
    /// the Label's change check, even when they received a fresh body.
    pub(super) fn record_page(
        &self,
        tier: FetchTier,
        response: Option<&PageResponse>,
        signature: Option<String>,
        outcome: &mut TierOutcome,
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
        outcome.revisit_meta = Some(Box::new(RevisitMeta {
            headers,
            tier,
            read,
        }));
        matches && self.revisit.on_unchanged == RevisitOnUnchanged::Skip
    }

    /// Checks whether a Continuous crawl revisit answered 404 or 410 (ADR 0139).
    pub(super) fn revisit_gone(
        &self,
        status: Option<u16>,
        tier: FetchTier,
        how: Chosen,
        outcome: &mut TierOutcome,
    ) -> Option<Answer> {
        if !self.revisit.continuous
            || !self.leased.is_revisit_attempt()
            || matches!(how, Chosen::Sample(_))
        {
            return None;
        }
        let status = status.filter(|&code| code == 404 || code == 410)?;
        let next_gone = self.revisit.previous_consecutive_gone.saturating_add(1);
        outcome.revisit_meta = Some(Box::new(RevisitMeta {
            headers: RevisitHeaders::default(),
            tier,
            read: PageRead::Gone(next_gone),
        }));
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
    pub(super) async fn browser_revisit_unchanged(
        &self,
        tiers: &FetchTiers,
        page_id: &PageId,
        response: Option<&PageResponse>,
        how: Chosen,
        outcome: &mut TierOutcome,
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
        Ok(self.record_page(FetchTier::Browser, response, signature, outcome))
    }

    /// Whether this request's host is covered by the Run's `wall_domains`
    /// allowance (and not in `wall_denied_domains`; ADR 0052).
    pub(super) fn wall_allowed(&self) -> bool {
        let Some(settings) = self.run.identity().settings() else {
            return false;
        };
        let host = goodfetch_frontier::host_of(&self.leased.crawl_request.url);
        WallAllowance::of(settings.resolved()).allows(host, false)
    }

    /// The fields of a Record that two runs of one attempt never hold
    /// alike, which a sample's comparison leaves out: a code-free crawl's
    /// ([`crate::code_free::NOT_COMPARED`]), none of a handler's.
    pub(super) fn not_compared(&self) -> &'static BTreeSet<String> {
        static NONE: BTreeSet<String> = BTreeSet::new();
        if self.code_free.is_some() {
            &crate::code_free::NOT_COMPARED
        } else {
            &NONE
        }
    }
}

/// Builds `crawl_request.handle` parameters for an attempt on `tier` and
/// `page_id` with its document `response`.
pub(super) fn build_handle_params(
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
pub(super) async fn check_browser_reached_page(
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
/// interception.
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
pub(super) fn before_fetch(navigates: bool) -> &'static [CrawlHookStage] {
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
pub(super) fn after_fetch(responded: bool, navigated: bool) -> &'static [CrawlHookStage] {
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

/// Under `auto`, escalates (or skips a light sample for) a request that
/// Lightpanda cannot send (non-GET method, body, or custom/secret headers).
pub(super) fn light_browser_unsent_auto(
    request: &goodfetch_protocol::foxhound::crawl::CrawlRequest,
    hand_over: &HandOver,
    how: Chosen,
    outcome: &mut TierOutcome,
) -> Option<TierStep> {
    let call = light_browser_unsent(request)
        .or_else(|| (!hand_over.secret_headers.is_empty()).then_some("crawl_request.headers"))?;
    let message = "Lightpanda cannot send headers added by before_request Hooks.";
    if matches!(how, Chosen::Sample(_)) {
        outcome.answer = Answer::failed(AttemptFailure::named(
            goodfetch_protocol::foxhound::fetch::BROWSER_REQUIRED.name,
            false,
            message.to_owned(),
        ));
        return Some(TierStep::Ended(std::mem::replace(
            outcome,
            TierOutcome::empty(),
        )));
    }
    Some(TierStep::Completed(escalated_unhandled(
        std::mem::replace(outcome, TierOutcome::empty()),
        goodfetch_protocol::foxhound::fetch::BROWSER_REQUIRED.name,
        message,
        call,
    )))
}

pub(super) fn escalated_unhandled(
    mut outcome: TierOutcome,
    code: &str,
    message: &str,
    call: &'static str,
) -> TierOutcome {
    outcome.answer = Answer::failed(AttemptFailure::named(code, false, message.to_owned()));
    outcome.escalated = Some(call);
    outcome.has_document = true;
    outcome.encoding = None;
    outcome.url = None;
    outcome.removed_fields = RemovedFields::EMPTY;
    outcome.lesson = None;
    outcome
}

/// How the served page `page_id` fares against the Page check of its
/// request's Label, else the Run's (ADR 0093).
pub(super) async fn judged(
    run: &RunIdentity,
    tiering: &Tiering,
    page_id: &PageId,
) -> Option<Judged> {
    let check = tiering.page_check.clone().or_else(|| run_page_check(run));
    judged_with(tiering, page_id, check.as_ref()).await
}

/// How the served page `page_id` fares against the already-resolved Page check
/// `check` of its request's Label, else the Run's (ADR 0093).
pub(super) async fn judged_with(
    tiering: &Tiering,
    page_id: &PageId,
    check: Option<&PageCheck>,
) -> Option<Judged> {
    match check {
        Some(check) if !check.off => tiering.tiers.judge(page_id, check).await,
        _ => Some(Judged::Passed),
    }
}

/// Judges `leased`'s URL by the address check of `http`'s connections
/// before anything is sent for it, its robots.txt included (ADR 0017).
pub(super) async fn address_check(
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

/// The ending of `leased`'s request on a browser tier when it was added
/// through a link its served document's markup hides (ADR 0035).
pub(super) fn reached_through_trap(leased: &Leased) -> Option<Answer> {
    leased
        .trap_link_suspected
        .then(|| decoy::reached_through_trap(&leased.crawl_request.url))
}

/// Records a Block cause classified on a crawl request in the Run's
/// Provenance log (ADRs 0021, 0023 and 0035; spec #600).
pub(super) async fn record_block(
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

pub(super) struct RecordTierArgs<'a> {
    pub(super) trace: &'a RunTrace,
    pub(super) leased: &'a Leased,
    pub(super) lease: &'a WorkItemLease,
    pub(super) tier: TierProvenance,
    pub(super) no_wall_test: bool,
    pub(super) encoding: Option<EncodingProvenance>,
    pub(super) certificate_exception: Option<CertificateExceptionMark>,
    pub(super) origin: Option<ResponseOrigin>,
}

/// Records in the Run's Provenance the `tier` of `leased`'s attempt and
/// how it came there, and notes it on `lease` for Record Provenance.
pub(super) async fn record_tier(args: RecordTierArgs<'_>) {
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::{Duration, UNIX_EPOCH};

    use goodfetch_engine::metrics::Metrics;
    use goodfetch_fetch_tier::{HeldPlace, PooledSession};
    use goodfetch_frontier::ParsedUrl;
    use goodfetch_frontier::revisit::RevisitHeaders;
    use goodfetch_protocol::foxhound::crawl::CrawlRequestHandled;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::foxhound::provenance::ResponseOrigin;
    use goodfetch_protocol::foxhound::session_pool::{ProxyTier, ServingSession};
    use goodfetch_protocol::page::{PageResponse, SessionId};
    use goodfetch_test_support::runtime;

    use super::{Answer, Document, EscalatedSlot, PageRead, RevisitMeta, TierOutcome, Watch};

    fn page_doc(url: &str, status: u16) -> Document {
        Document {
            response: PageResponse {
                request_id: "req".to_owned(),
                url: url.to_owned(),
                status,
                status_text: "OK".to_owned(),
                headers: BTreeMap::new(),
                encoding: None,
                from_service_worker: false,
                redirect_chain: Vec::new(),
            },
            forwarded: false,
        }
    }

    fn revisit_meta(tier: FetchTier) -> RevisitMeta {
        RevisitMeta {
            headers: RevisitHeaders::default(),
            tier,
            read: PageRead::Document(Some("sig".to_owned())),
        }
    }

    #[test]
    fn sample_merge_keeps_committing_browser_state_and_drops_cheaper_feeds_while_preserving_sticky_flags()
     {
        let mut http = TierOutcome::from_answer(Answer::Handled(CrawlRequestHandled::default()));
        http.document = Some(Box::new(page_doc("https://example.test/http", 200)));
        http.response_origin = Some(ResponseOrigin::ResponseCache {
            fetched_at: UNIX_EPOCH + Duration::from_secs(1),
            run_id: None,
        });
        http.sent_at = Some(UNIX_EPOCH + Duration::from_secs(1));
        http.revisit_meta = Some(Box::new(revisit_meta(FetchTier::Http)));
        http.discovered_feeds = vec!["https://example.test/feed.xml".to_owned()];
        http.rewritten_url = Some(ParsedUrl::parse("https://example.test/rewritten").unwrap());
        http.sticky.handler_ran = true;
        http.sticky.moved = true;
        http.sticky.refused = false;

        let mut browser = TierOutcome::from_answer(Answer::Handled(CrawlRequestHandled::default()));
        browser.document = Some(Box::new(page_doc("https://example.test/browser", 200)));
        browser.response_origin = None;
        browser.sent_at = Some(UNIX_EPOCH + Duration::from_secs(2));
        browser.revisit_meta = Some(Box::new(revisit_meta(FetchTier::Browser)));
        browser.discovered_feeds = Vec::new();
        browser.rewritten_url = None;
        browser.sticky.handler_ran = true;
        browser.sticky.moved = false;
        browser.sticky.refused = false;

        let merged = browser.merge_prior(&http);
        assert_eq!(
            merged.document.as_ref().map(|d| d.response.url.as_str()),
            Some("https://example.test/browser")
        );
        assert!(merged.response_origin.is_none());
        assert_eq!(merged.sent_at, Some(UNIX_EPOCH + Duration::from_secs(2)));
        assert_eq!(
            merged.revisit_meta.as_ref().map(|m| &m.tier),
            Some(&FetchTier::Browser)
        );
        assert!(
            merged.discovered_feeds.is_empty(),
            "discarded http sample run must not leak discovered_feeds"
        );
        assert!(merged.rewritten_url.is_none());
        assert!(merged.sticky.handler_ran);
        assert!(merged.sticky.moved);
        assert!(!merged.sticky.refused);
    }

    #[test]
    fn browser_sample_merge_preserves_committing_blocking_on_document_without_mutex_restore() {
        let mut browser_on =
            TierOutcome::from_answer(Answer::Handled(CrawlRequestHandled::default()));
        browser_on.document = Some(Box::new(page_doc("https://example.test/on", 200)));
        browser_on.sent_at = Some(UNIX_EPOCH + Duration::from_secs(10));
        browser_on.sticky.handler_ran = true;

        let mut browser_off =
            TierOutcome::from_answer(Answer::Handled(CrawlRequestHandled::default()));
        browser_off.document = Some(Box::new(page_doc("https://example.test/off", 200)));
        browser_off.sent_at = Some(UNIX_EPOCH + Duration::from_secs(11));
        browser_off.discovered_feeds = vec!["https://example.test/off-feed.xml".to_owned()];
        browser_off.sticky.refused = true;

        // When blocking-on matches blocking-off, browser_on is committing.
        let kept_on = browser_on.merge_prior(&browser_off);
        assert_eq!(
            kept_on.document.as_ref().map(|d| d.response.url.as_str()),
            Some("https://example.test/on")
        );
        assert_eq!(kept_on.sent_at, Some(UNIX_EPOCH + Duration::from_secs(10)));
        assert_eq!(kept_on.discovered_feeds, Vec::<String>::new());
        assert!(kept_on.sticky.handler_ran);
        assert!(kept_on.sticky.refused);
    }

    #[test]
    fn escalate_and_discarded_merges_preserve_sticky_handler_ran_moved_and_refused() {
        let mut first = TierOutcome::from_answer(Answer::Handled(CrawlRequestHandled::default()));
        first.document = Some(Box::new(page_doc("https://example.test/http", 200)));
        first.discovered_feeds = vec!["https://example.test/leaked.xml".to_owned()];
        first.sticky.handler_ran = true;
        first.sticky.moved = true;

        let mut escalated = TierOutcome::from_answer(Answer::LeaseEnded);
        escalated.document = Some(Box::new(page_doc("https://example.test/browser", 503)));
        escalated.sticky.handler_ran = false;
        escalated.sticky.moved = false;

        let merged = escalated.merge_prior(&first);
        assert!(
            merged.sticky.handler_ran,
            "handler_ran must remain sticky across escalation for RateLimitEligibility"
        );
        assert!(merged.sticky.moved);
        assert!(!merged.sticky.refused);
        assert_eq!(
            merged.document.as_ref().map(|d| d.response.url.as_str()),
            Some("https://example.test/browser")
        );
        assert_eq!(merged.discovered_feeds, Vec::<String>::new());

        let mut aside = TierOutcome::from_answer(Answer::Handled(CrawlRequestHandled::default()));
        aside.document = Some(Box::new(page_doc("https://example.test/aside", 200)));
        aside.discovered_feeds = vec!["https://example.test/aside.xml".to_owned()];
        aside.sticky.refused = true;

        let merged = merged.with_sticky(aside.sticky);
        assert!(merged.sticky.refused);
        assert_eq!(
            merged.document.as_ref().map(|d| d.response.url.as_str()),
            Some("https://example.test/browser")
        );
        assert_eq!(merged.discovered_feeds, Vec::<String>::new());
    }

    #[test]
    fn escalated_slot_returns_drawn_session_when_attempt_panics_inside_watch_ended() {
        let escalated = EscalatedSlot::default();
        let watch = Watch::new(&Metrics::none());
        let expected_id = SessionId("esc-session-1".to_owned());

        let result = runtime().block_on(async {
            let slot_ref = &escalated;
            let session_id = expected_id.clone();
            watch
                .ended(async move {
                    let serving = ServingSession {
                        id: session_id.clone(),
                        proxy_tier: ProxyTier::None,
                        revalidate: false,
                    };
                    let pooled = PooledSession {
                        id: session_id,
                        source: None,
                        source_origin: None,
                        address_ordinal: None,
                        proxy_kind: None,
                        place: HeldPlace::default(),
                        local_cdp: None,
                    };
                    let _ = slot_ref.store(serving, pooled);
                    panic!("attempt panicked after drawing escalated browser session");
                })
                .await
        });

        assert!(result.is_err(), "Watch::ended must catch the attempt panic");
        let returned = escalated.into_session();
        assert_eq!(
            returned.as_ref().map(|s| &s.id),
            Some(&expected_id),
            "EscalatedSlot must preserve the drawn Session across a panic inside Watch::ended"
        );
    }
}
