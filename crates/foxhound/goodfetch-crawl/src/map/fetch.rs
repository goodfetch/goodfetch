//! Read-only discovery fetching for `crawl.map`: robots.txt, sitemaps, seed
//! HTTP HTML, redirect hop gating, and candidate evaluation without visiting
//! discovered candidates.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::egress::{Judgment, Policy, Request as EgressRequest, RequestKind, judge};
use goodfetch_engine::response_limits::Limits as ResponseLimits;
use goodfetch_engine::robots_txt::{
    self, Answer, Copies, Fetched as RobotsFetched, MAX_REDIRECTS, MAX_SIZE,
};
use goodfetch_engine::{CallContext, CallError};
use goodfetch_extractor::{Context as ExtractorContext, Document, Serialization, formats};
use goodfetch_fetch_tier::{
    FetchBounds, FollowRuntime, Following, Gating, Hop, HopGate, NotAllowed, Permit, RefusedBy,
    Request as SiteRequest, SitePreferences, Skip, Stop, Transport, fetch, follow,
};
use goodfetch_frontier::map::{
    CompiledPriority, EffectiveMapLimits, EvaluatedCandidate, MapCandidateInput, MapCollector,
    SitemapQueueDecision, SitemapReadOutcome, evaluate_candidate, evaluate_redirect_hop,
};
use goodfetch_frontier::{
    BOUNDS_TABLES, Invariants, RULES_TABLES, SCOPE_TABLES, Scope, SharedRobotsTxt, Url,
    VISITED_TABLES,
};
use goodfetch_protocol::foxhound::map::{
    AdmissionDecision, CandidateSourceOccurrence, CrawlMapResult, MapSourceKind, MapSources,
};
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::{Asked, FormatsRequest};
use rusqlite::Connection;

use crate::sync::Mutex;

pub(super) struct DiscoveryContext<'a> {
    pub(super) seed_url: Url,
    pub(super) sources: MapSources,
    pub(super) limits: EffectiveMapLimits,
    pub(super) priority: Option<&'a CompiledPriority>,
    pub(super) policy: Policy,
    pub(super) invariants: Arc<Invariants>,
    pub(super) site_preferences: Arc<SitePreferences>,
    pub(super) response_limits: ResponseLimits,
    pub(super) fetch_bounds: FetchBounds,
    pub(super) following: Following,
    pub(super) transport: Arc<dyn Transport>,
    pub(super) robots: Option<SharedRobotsTxt>,
    pub(super) context: &'a CallContext,
}

fn open_readonly_frontier_db(
    invariants: &Invariants,
    seed_url: &Url,
) -> Result<Connection, CallError> {
    #[expect(
        clippy::disallowed_methods,
        reason = "crawl.map evaluates Frontier rules in an ephemeral in-memory SQLite DB with no disk file or WAL"
    )]
    let conn = Connection::open_in_memory().map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("Failed to initialize in-memory Frontier state for `crawl.map`: {error}"),
        )
    })?;
    for tables in [
        &VISITED_TABLES,
        &SCOPE_TABLES,
        &BOUNDS_TABLES,
        &RULES_TABLES,
    ] {
        for statement in tables.statements {
            conn.execute_batch(statement).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("Failed to create Frontier schema for `crawl.map`: {error}"),
                )
            })?;
        }
    }
    invariants.record(&conn).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("Failed to record Frontier invariants for `crawl.map`: {error}"),
        )
    })?;
    Scope::widen(&conn, seed_url).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("Failed to record Scope seed for `crawl.map`: {error}"),
        )
    })?;
    Ok(conn)
}

/// Shared read-only state used across robots.txt reads, redirect hops, and
/// candidate evaluation within a single `crawl.map` call.
struct MapSession {
    conn: Arc<Mutex<Connection>>,
    invariants: Arc<Invariants>,
    policy: Policy,
    site_preferences: Arc<SitePreferences>,
    fetch_bounds: FetchBounds,
    transport: Arc<dyn Transport>,
    robots: Option<SharedRobotsTxt>,
    robots_cache: Arc<Mutex<BTreeMap<String, Arc<RobotsFetched>>>>,
    clock: Clock,
}

impl MapSession {
    fn egress_allowed(&self, url: &Url) -> bool {
        let req = EgressRequest {
            url: url.as_str(),
            kind: RequestKind::Fetch,
        };
        matches!(judge(&req, &self.policy), Judgment::Allowed(_))
    }

    async fn read_robots_for(&self, url: &Url) -> Option<(Url, Arc<RobotsFetched>)> {
        let location = robots_txt::location(url)?;
        let key = location.as_str().to_owned();
        if let Some(cached) = self.robots_cache.lock().get(&key).cloned() {
            return Some((location, cached));
        }
        if !self.egress_allowed(&location) {
            return None;
        }
        let fetched = if let Some(shared) = &self.robots {
            let loc = location.clone();
            let transport = Arc::clone(&self.transport);
            let bounds = self.fetch_bounds.clone();
            let clock = self.clock;
            let policy = self.policy.clone();
            let future = Box::pin(async move {
                fetch_robots_answer(&transport, &policy, &bounds, &clock, &loc).await
            });
            shared.copy(&location, future).await
        } else {
            let answer = fetch_robots_answer(
                &self.transport,
                &self.policy,
                &self.fetch_bounds,
                &self.clock,
                &location,
            )
            .await;
            Arc::new(answer.fetched())
        };
        self.robots_cache.lock().insert(key, Arc::clone(&fetched));
        Some((location, fetched))
    }

    async fn evaluate_with_robots(
        &self,
        input: MapCandidateInput<'_>,
    ) -> Result<EvaluatedCandidate, CallError> {
        let mut evaluated = {
            let conn = self.conn.lock();
            evaluate_candidate(&conn, &self.invariants, &self.policy, input).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!(
                        "Failed to evaluate map candidate `{}`: {error}",
                        input.raw_url
                    ),
                )
            })?
        };
        if evaluated.decision != AdmissionDecision::Eligible
            || !self.site_preferences.respects_robots_txt()
        {
            return Ok(evaluated);
        }
        let Ok(parsed) = Url::parse(&evaluated.url) else {
            return Ok(evaluated);
        };
        if let Some((_, copy)) = self.read_robots_for(&parsed).await
            && let Err(not_allowed) =
                self.site_preferences
                    .judge_fetched(SiteRequest::CrawlRequest, &parsed, &copy)
        {
            match not_allowed {
                NotAllowed::Refused(refusal) => match refusal.by {
                    RefusedBy::UnreachableRobotsTxt => {
                        evaluated.decision = AdmissionDecision::Unknown;
                        evaluated.detail =
                            Some(format!("robots_txt_unreachable: {}", refusal.message));
                    }
                    RefusedBy::RobotsTxt => {
                        evaluated.decision = AdmissionDecision::Denied;
                        evaluated.detail = Some("robots_txt".to_owned());
                    }
                    RefusedBy::CrawlDelay => {
                        evaluated.decision = AdmissionDecision::Denied;
                        evaluated.detail = Some("crawl_delay".to_owned());
                    }
                    RefusedBy::UseSignals => {
                        evaluated.decision = AdmissionDecision::Denied;
                        evaluated.detail = Some("use_signals".to_owned());
                    }
                },
                NotAllowed::PastALimit(limit) => {
                    evaluated.decision = AdmissionDecision::Unknown;
                    evaluated.detail = Some(limit.error().message().to_owned());
                }
                NotAllowed::Withheld(error) => {
                    evaluated.decision = AdmissionDecision::Unknown;
                    evaluated.detail = Some(format!("{}: {}", error.0.code(), error.0.message()));
                }
                NotAllowed::NotRecorded(missing) => {
                    evaluated.decision = AdmissionDecision::Unknown;
                    evaluated.detail = Some(format!(
                        "{}: {}",
                        goodfetch_protocol::run::RESPONSE_NOT_RECORDED.name,
                        missing.message
                    ));
                }
            }
        }
        Ok(evaluated)
    }
}

async fn fetch_robots_answer(
    transport: &Arc<dyn Transport>,
    policy: &Policy,
    bounds: &FetchBounds,
    clock: &Clock,
    location: &Url,
) -> Answer {
    let mut url = location.clone();
    let mut redirects = 0;
    loop {
        let req = EgressRequest {
            url: url.as_str(),
            kind: RequestKind::Fetch,
        };
        if let Judgment::Refused(_) = judge(&req, policy) {
            return Answer::Unreachable("domain_policy".to_owned());
        }
        let fetched = match fetch(transport.as_ref(), &Hop::get(url.clone()), bounds, clock).await {
            Ok(fetched) => fetched,
            Err(failure) => return Answer::from_fetch_error(failure.into_error()),
        };
        let next = (300..400)
            .contains(&fetched.status)
            .then(|| {
                fetched
                    .headers
                    .get("location")
                    .and_then(|to| url.join(to).ok())
            })
            .flatten();
        match next {
            Some(next) if redirects < MAX_REDIRECTS => {
                redirects += 1;
                url = next;
            }
            Some(_) => {
                return Answer::Response {
                    status: fetched.status,
                    body: Vec::new(),
                };
            }
            None if (300..400).contains(&fetched.status) => {
                return Answer::Unreachable(format!("answered {}", fetched.status));
            }
            None => {
                let mut body = fetched.body.to_vec();
                body.truncate(MAX_SIZE);
                return Answer::Response {
                    status: fetched.status,
                    body,
                };
            }
        }
    }
}

struct MapHopGate {
    session: Arc<MapSession>,
    request_kind: SiteRequest,
    check_scope: bool,
}

impl HopGate for MapHopGate {
    fn admit<'a>(&'a self, hop: &'a Hop) -> Gating<'a, Result<Permit, Stop>> {
        Box::pin(async move {
            let evaluated = {
                let conn = self.session.conn.lock();
                evaluate_redirect_hop(
                    &conn,
                    &self.session.invariants,
                    &self.session.policy,
                    &hop.url,
                    self.check_scope,
                )
            };
            match evaluated {
                Ok(result) if result.decision == AdmissionDecision::Eligible => {}
                Ok(result) => {
                    let skip_reason = match result.reason {
                        Some(
                            goodfetch_protocol::foxhound::frontier::NotAddedReason::OutOfScope,
                        ) => SkipReason::OutOfScope,
                        _ => SkipReason::DomainPolicy,
                    };
                    return Err(Stop::Skipped(Skip {
                        reason: skip_reason,
                        message: format!(
                            "Redirect hop `{}` refused ({:?}).",
                            hop.url, result.reason
                        ),
                    }));
                }
                Err(error) => {
                    return Err(Stop::Skipped(Skip {
                        reason: SkipReason::DomainPolicy,
                        message: format!("Redirect hop `{}` evaluation error: {error}", hop.url),
                    }));
                }
            }
            if self.session.site_preferences.respects_robots_txt()
                && let Some((_, copy)) = self.session.read_robots_for(&hop.url).await
                && let Err(not_allowed) =
                    self.session
                        .site_preferences
                        .judge_fetched(self.request_kind, &hop.url, &copy)
            {
                return match not_allowed {
                    NotAllowed::Refused(refusal) => match refusal.by {
                        RefusedBy::UnreachableRobotsTxt => Err(Stop::RobotsTxtUnreachable {
                            message: refusal.message,
                            on_own_domain: false,
                        }),
                        by => Err(Stop::Skipped(Skip {
                            reason: by.skip_reason(),
                            message: refusal.message,
                        })),
                    },
                    NotAllowed::PastALimit(limit) => Err(Stop::failed(limit.error())),
                    NotAllowed::Withheld(error) => Err(Stop::failed(error.0)),
                    NotAllowed::NotRecorded(missing) => Err(Stop::failed(missing.to_call_error())),
                };
            }
            Ok(Permit::unlimited())
        })
    }

    fn wait_until<'a>(&'a self, _hop: &'a Hop, until: std::time::SystemTime) -> Gating<'a, ()> {
        Box::pin(async move {
            if let Ok(wait) = until.duration_since(self.session.clock.wall()) {
                self.session.clock.sleep(wait).await;
            }
        })
    }

    fn unparsable_retry_after<'a>(
        &'a self,
        _hop: &'a Hop,
        _status: u16,
        _value: &'a str,
    ) -> Gating<'a, ()> {
        Box::pin(std::future::ready(()))
    }

    fn sending<'a>(&'a self, _hop: &'a Hop, _lead: bool) -> Gating<'a, Result<(), Stop>> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn answered<'a>(&'a self, _hop: &'a Hop, _latency: Duration) -> Gating<'a, ()> {
        Box::pin(std::future::ready(()))
    }

    fn reached<'a>(&'a self, _hop: &'a Hop) -> Gating<'a, Result<(), Stop>> {
        // Strictly read-only: never mark destinations visited during discovery.
        Box::pin(std::future::ready(Ok(())))
    }
}

pub(super) async fn execute_discovery(
    ctx: DiscoveryContext<'_>,
) -> Result<CrawlMapResult, CallError> {
    let conn = open_readonly_frontier_db(&ctx.invariants, &ctx.seed_url)?;
    let clock = ctx.context.engine().clock();
    let session = Arc::new(MapSession {
        conn: Arc::new(Mutex::new(conn)),
        invariants: ctx.invariants,
        policy: ctx.policy,
        site_preferences: ctx.site_preferences,
        fetch_bounds: ctx.fetch_bounds,
        transport: ctx.transport,
        robots: ctx.robots,
        robots_cache: Arc::new(Mutex::new(BTreeMap::new())),
        clock,
    });
    let mut collector = MapCollector::new(ctx.limits);
    let mut sitemap_queue = seed_sitemap_queue(&ctx.seed_url, &session, &mut collector).await;
    drain_sitemap_queue(
        &mut sitemap_queue,
        &session,
        &ctx.following,
        ctx.response_limits,
        ctx.context,
        &mut collector,
    )
    .await?;

    let final_seed_url = if ctx.sources == MapSources::SitemapsAndSeed {
        read_seed_html(
            &ctx.seed_url,
            &session,
            &ctx.following,
            ctx.context,
            &mut collector,
        )
        .await?
    } else {
        None
    };

    Ok(collector.finish(ctx.seed_url.to_string(), final_seed_url, ctx.priority))
}

async fn seed_sitemap_queue(
    seed_url: &Url,
    session: &Arc<MapSession>,
    collector: &mut MapCollector,
) -> VecDeque<(Url, u32, bool)> {
    let mut sitemap_queue = VecDeque::new();
    let mut advertised_sitemaps = Vec::new();
    if let Some(robots_loc) = robots_txt::location(seed_url) {
        if !session.egress_allowed(&robots_loc) {
            collector.record_source_policy_excluded(
                MapSourceKind::RobotsTxt,
                robots_loc.as_str(),
                0,
                "domain_policy".to_owned(),
            );
        } else if let Some((loc, copy)) = session.read_robots_for(seed_url).await {
            match copy.as_ref() {
                RobotsFetched::File(file) => {
                    advertised_sitemaps.extend(file.sitemaps().iter().cloned());
                    let count = u64::try_from(advertised_sitemaps.len()).unwrap_or(u64::MAX);
                    collector.record_source_read(
                        MapSourceKind::RobotsTxt,
                        loc.as_str(),
                        0,
                        count,
                        0,
                    );
                }
                RobotsFetched::NotFound(_) => {
                    collector.record_source_read(MapSourceKind::RobotsTxt, loc.as_str(), 0, 0, 0);
                }
                RobotsFetched::Unavailable(reason) | RobotsFetched::Unreachable(reason) => {
                    collector.record_source_failed(
                        MapSourceKind::RobotsTxt,
                        loc.as_str(),
                        0,
                        reason.clone(),
                    );
                }
                RobotsFetched::Withheld(error) => {
                    collector.record_source_failed(
                        MapSourceKind::RobotsTxt,
                        loc.as_str(),
                        0,
                        error.0.message().to_owned(),
                    );
                }
                RobotsFetched::NotRecorded(missing) => {
                    collector.record_source_failed(
                        MapSourceKind::RobotsTxt,
                        loc.as_str(),
                        0,
                        missing.message.clone(),
                    );
                }
            }
        }
    }

    if !advertised_sitemaps.is_empty() {
        for raw_sitemap in advertised_sitemaps {
            let resolved_sitemap = seed_url
                .join(&raw_sitemap)
                .map_or(raw_sitemap, |url| url.to_string());
            try_enqueue_sitemap(
                &resolved_sitemap,
                0,
                true,
                session,
                collector,
                &mut sitemap_queue,
            )
            .await;
        }
    } else if let Ok(default_sitemap) = seed_url.join("/sitemap.xml")
        && session.egress_allowed(&default_sitemap)
    {
        try_enqueue_sitemap(
            default_sitemap.as_str(),
            0,
            false,
            session,
            collector,
            &mut sitemap_queue,
        )
        .await;
    }
    sitemap_queue
}

async fn try_enqueue_sitemap(
    raw_url: &str,
    depth: u32,
    advertised: bool,
    session: &Arc<MapSession>,
    collector: &mut MapCollector,
    sitemap_queue: &mut VecDeque<(Url, u32, bool)>,
) {
    let Ok(sitemap_url) = Url::parse(raw_url) else {
        if collector.mark_sitemap_seen(raw_url) {
            collector.record_source_malformed(
                MapSourceKind::Sitemap,
                raw_url,
                depth,
                0,
                "invalid sitemap URL".to_owned(),
            );
        }
        return;
    };
    if collector.has_seen_sitemap(sitemap_url.as_str()) {
        return;
    }
    if depth > collector.limits().max_sitemap_depth {
        let _ = collector.try_queue_sitemap(sitemap_url.as_str(), depth);
        return;
    }
    if !sitemap_source_allowed(&sitemap_url, depth, session, collector).await {
        collector.mark_sitemap_seen(sitemap_url.as_str());
        return;
    }
    if collector.try_queue_sitemap(sitemap_url.as_str(), depth) == SitemapQueueDecision::Queue {
        sitemap_queue.push_back((sitemap_url, depth, advertised));
    }
}

async fn drain_sitemap_queue(
    sitemap_queue: &mut VecDeque<(Url, u32, bool)>,
    session: &Arc<MapSession>,
    following: &Following,
    response_limits: ResponseLimits,
    context: &CallContext,
    collector: &mut MapCollector,
) -> Result<(), CallError> {
    let mut sitemap_following = following.clone();
    sitemap_following.refresh = false;
    while let Some((sitemap_url, depth, advertised)) = sitemap_queue.pop_front() {
        process_one_sitemap(
            &sitemap_url,
            depth,
            advertised,
            session,
            &sitemap_following,
            response_limits,
            context,
            collector,
            sitemap_queue,
        )
        .await?;
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal sitemap step shares caller references without cloning"
)]
async fn process_one_sitemap(
    sitemap_url: &Url,
    depth: u32,
    advertised: bool,
    session: &Arc<MapSession>,
    sitemap_following: &Following,
    response_limits: ResponseLimits,
    context: &CallContext,
    collector: &mut MapCollector,
    sitemap_queue: &mut VecDeque<(Url, u32, bool)>,
) -> Result<(), CallError> {
    let clock = session.clock;
    let gate = MapHopGate {
        session: Arc::clone(session),
        request_kind: SiteRequest::Sitemap,
        check_scope: false,
    };
    let runtime = FollowRuntime {
        clock: &clock,
        owner: context.engine().owner(),
        work: &context.runs().counted_work(),
    };
    let transport = Arc::clone(&session.transport);
    let bounds = session.fetch_bounds.clone();
    let fetched = follow(
        Hop::get(sitemap_url.clone()),
        sitemap_following,
        &gate,
        runtime,
        |hop| {
            let transport = Arc::clone(&transport);
            let bounds = bounds.clone();
            async move { fetch(transport.as_ref(), &hop, &bounds, &clock).await }
        },
    )
    .await;

    match fetched {
        Ok(doc) if (200..300).contains(&doc.status) => {
            consume_sitemap_doc(
                &doc,
                depth,
                response_limits,
                session,
                collector,
                sitemap_queue,
            )
            .await?;
        }
        Ok(doc) if !advertised && doc.status == 404 => {}
        Ok(doc) => {
            collector.record_source_failed(
                MapSourceKind::Sitemap,
                sitemap_url.as_str(),
                depth,
                format!("HTTP {}", doc.status),
            );
        }
        Err(stop) => record_fetch_stop(
            MapSourceKind::Sitemap,
            sitemap_url.as_str(),
            depth,
            stop,
            collector,
        ),
    }
    Ok(())
}

async fn sitemap_source_allowed(
    sitemap_url: &Url,
    depth: u32,
    session: &Arc<MapSession>,
    collector: &mut MapCollector,
) -> bool {
    if !session.egress_allowed(sitemap_url) {
        collector.record_source_policy_excluded(
            MapSourceKind::Sitemap,
            sitemap_url.as_str(),
            depth,
            "domain_policy".to_owned(),
        );
        return false;
    }
    if session.site_preferences.respects_robots_txt()
        && let Some((_, copy)) = session.read_robots_for(sitemap_url).await
        && let Err(not_allowed) =
            session
                .site_preferences
                .judge_fetched(SiteRequest::Sitemap, sitemap_url, &copy)
    {
        match not_allowed {
            NotAllowed::Refused(refusal) => match refusal.by {
                RefusedBy::UnreachableRobotsTxt => {
                    collector.record_source_failed(
                        MapSourceKind::Sitemap,
                        sitemap_url.as_str(),
                        depth,
                        refusal.message,
                    );
                }
                _ => {
                    collector.record_source_policy_excluded(
                        MapSourceKind::Sitemap,
                        sitemap_url.as_str(),
                        depth,
                        refusal.message,
                    );
                }
            },
            NotAllowed::PastALimit(limit) => {
                collector.record_source_failed(
                    MapSourceKind::Sitemap,
                    sitemap_url.as_str(),
                    depth,
                    limit.error().message().to_owned(),
                );
            }
            NotAllowed::Withheld(error) => {
                collector.record_source_failed(
                    MapSourceKind::Sitemap,
                    sitemap_url.as_str(),
                    depth,
                    error.0.message().to_owned(),
                );
            }
            NotAllowed::NotRecorded(missing) => {
                collector.record_source_failed(
                    MapSourceKind::Sitemap,
                    sitemap_url.as_str(),
                    depth,
                    missing.message,
                );
            }
        }
        return false;
    }
    true
}

async fn consume_sitemap_doc(
    doc: &goodfetch_fetch_tier::Fetched,
    depth: u32,
    response_limits: ResponseLimits,
    session: &Arc<MapSession>,
    collector: &mut MapCollector,
    sitemap_queue: &mut VecDeque<(Url, u32, bool)>,
) -> Result<(), CallError> {
    let source_url = doc.url.as_str().to_owned();
    match collector.read_sitemap_body(&source_url, depth, &doc.body, response_limits) {
        SitemapReadOutcome::Entries(entries) => {
            for (idx, entry_url) in entries.into_iter().enumerate() {
                let evaluated = session
                    .evaluate_with_robots(MapCandidateInput {
                        raw_url: &entry_url,
                        base: Some(&doc.url),
                        is_seed: false,
                        depth: 0,
                    })
                    .await?;
                collector.record_candidate(
                    evaluated,
                    CandidateSourceOccurrence {
                        kind: MapSourceKind::Sitemap,
                        source_url: source_url.clone(),
                        document_order: u64::try_from(idx).unwrap_or(u64::MAX),
                    },
                );
            }
        }
        SitemapReadOutcome::Sitemaps(nested) => {
            let next_depth = depth.saturating_add(1);
            for child_raw in nested {
                let child_url = doc
                    .url
                    .join(&child_raw)
                    .map_or(child_raw, |url| url.to_string());
                try_enqueue_sitemap(
                    &child_url,
                    next_depth,
                    true,
                    session,
                    collector,
                    sitemap_queue,
                )
                .await;
            }
        }
        SitemapReadOutcome::Malformed(_) | SitemapReadOutcome::BytesExceeded => {}
    }
    Ok(())
}

fn record_fetch_stop(
    kind: MapSourceKind,
    url: &str,
    depth: u32,
    stop: Stop,
    collector: &mut MapCollector,
) {
    match stop {
        Stop::Skipped(skip) => {
            collector.record_source_policy_excluded(kind, url, depth, skip.message);
        }
        Stop::Failed(failure) => {
            collector.record_source_failed(kind, url, depth, failure.error().message().to_owned());
        }
        Stop::RobotsTxtUnreachable { message, .. } => {
            collector.record_source_failed(kind, url, depth, message);
        }
        Stop::NotModified { .. } => {}
    }
}

async fn read_seed_html(
    seed_url: &Url,
    session: &Arc<MapSession>,
    following: &Following,
    context: &CallContext,
    collector: &mut MapCollector,
) -> Result<Option<String>, CallError> {
    if !seed_source_allowed(seed_url, session, collector).await {
        return Ok(None);
    }
    let clock = session.clock;
    let gate = MapHopGate {
        session: Arc::clone(session),
        request_kind: SiteRequest::Navigation,
        check_scope: true,
    };
    let work = context.runs().counted_work();
    let runtime = FollowRuntime {
        clock: &clock,
        owner: context.engine().owner(),
        work: &work,
    };
    let transport = Arc::clone(&session.transport);
    let bounds = session.fetch_bounds.clone();
    let fetched = follow(
        Hop::get(seed_url.clone()),
        following,
        &gate,
        runtime,
        |hop| {
            let transport = Arc::clone(&transport);
            let bounds = bounds.clone();
            async move { fetch(transport.as_ref(), &hop, &bounds, &clock).await }
        },
    )
    .await;

    match fetched {
        Ok(doc) if (200..300).contains(&doc.status) => {
            consume_seed_doc(seed_url, &doc, session, context, work, collector)
                .await
                .map(Some)
        }
        Ok(doc) => {
            collector.record_source_failed(
                MapSourceKind::SeedHtml,
                seed_url.as_str(),
                0,
                format!("HTTP {}", doc.status),
            );
            Ok(None)
        }
        Err(stop) => {
            record_fetch_stop(
                MapSourceKind::SeedHtml,
                seed_url.as_str(),
                0,
                stop,
                collector,
            );
            Ok(None)
        }
    }
}

async fn seed_source_allowed(
    seed_url: &Url,
    session: &Arc<MapSession>,
    collector: &mut MapCollector,
) -> bool {
    if !session.egress_allowed(seed_url) {
        collector.record_source_policy_excluded(
            MapSourceKind::SeedHtml,
            seed_url.as_str(),
            0,
            "domain_policy".to_owned(),
        );
        return false;
    }
    if session.site_preferences.respects_robots_txt()
        && let Some((_, copy)) = session.read_robots_for(seed_url).await
        && let Err(not_allowed) =
            session
                .site_preferences
                .judge_fetched(SiteRequest::CrawlRequest, seed_url, &copy)
    {
        match not_allowed {
            NotAllowed::Refused(refusal) => match refusal.by {
                RefusedBy::UnreachableRobotsTxt => {
                    collector.record_source_failed(
                        MapSourceKind::SeedHtml,
                        seed_url.as_str(),
                        0,
                        refusal.message,
                    );
                }
                _ => {
                    collector.record_source_policy_excluded(
                        MapSourceKind::SeedHtml,
                        seed_url.as_str(),
                        0,
                        refusal.message,
                    );
                }
            },
            NotAllowed::PastALimit(limit) => {
                collector.record_source_failed(
                    MapSourceKind::SeedHtml,
                    seed_url.as_str(),
                    0,
                    limit.error().message().to_owned(),
                );
            }
            NotAllowed::Withheld(error) => {
                collector.record_source_failed(
                    MapSourceKind::SeedHtml,
                    seed_url.as_str(),
                    0,
                    error.0.message().to_owned(),
                );
            }
            NotAllowed::NotRecorded(missing) => {
                collector.record_source_failed(
                    MapSourceKind::SeedHtml,
                    seed_url.as_str(),
                    0,
                    missing.message,
                );
            }
        }
        return false;
    }
    true
}

async fn consume_seed_doc(
    seed_url: &Url,
    doc: &goodfetch_fetch_tier::Fetched,
    session: &Arc<MapSession>,
    context: &CallContext,
    work: goodfetch_counted_work::CountedWork,
    collector: &mut MapCollector,
) -> Result<String, CallError> {
    if doc.url != *seed_url {
        let conn = session.conn.lock();
        let _ = Scope::widen(&conn, &doc.url);
    }
    let final_url = doc.url.as_str().to_owned();
    let seed_eval = session
        .evaluate_with_robots(MapCandidateInput {
            raw_url: doc.url.as_str(),
            base: None,
            is_seed: true,
            depth: 0,
        })
        .await?;
    collector.record_candidate(
        seed_eval,
        CandidateSourceOccurrence {
            kind: MapSourceKind::Seed,
            source_url: seed_url.as_str().to_owned(),
            document_order: 0,
        },
    );

    let body = doc.body.clone();
    let page_url = final_url.clone();
    let analysis_work = work.clone();
    let links = context
        .engine()
        .owner()
        .analysis(&work, move || {
            let html = String::from_utf8_lossy(&body);
            let request = FormatsRequest {
                links: Some(Asked),
                ..FormatsRequest::default()
            };
            formats(
                &Document {
                    html: &html,
                    url: &page_url,
                    base_url: &page_url,
                    serialization: Serialization::Served,
                },
                &request,
                &ExtractorContext {
                    work: analysis_work,
                    ..ExtractorContext::default()
                },
            )
            .links
            .unwrap_or_default()
        })
        .await;
    let links_count = u64::try_from(links.len()).unwrap_or(u64::MAX);
    let bytes_read = u64::try_from(doc.body.len()).unwrap_or(u64::MAX);
    collector.record_source_read(
        MapSourceKind::SeedHtml,
        &final_url,
        0,
        links_count,
        bytes_read,
    );

    for (idx, link) in links.into_iter().enumerate() {
        let raw_link = link.url.as_deref().unwrap_or(&link.href);
        if raw_link.is_empty() {
            continue;
        }
        let evaluated = session
            .evaluate_with_robots(MapCandidateInput {
                raw_url: raw_link,
                base: Some(&doc.url),
                is_seed: false,
                depth: 1,
            })
            .await?;
        collector.record_candidate(
            evaluated,
            CandidateSourceOccurrence {
                kind: MapSourceKind::SeedHtml,
                source_url: final_url.clone(),
                document_order: u64::try_from(idx).unwrap_or(u64::MAX),
            },
        );
    }
    Ok(final_url)
}
