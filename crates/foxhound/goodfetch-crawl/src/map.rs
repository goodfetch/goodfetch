//! Discovery map (`crawl.map`, spec #4753, #4822): maps allowed `robots.txt`
//! sitemaps, nested sitemaps, and seed HTTP HTML without visiting any
//! discovered candidate, enforcing independent depth, request, byte, and
//! candidate limits, evaluating every candidate and redirect hop read-only
//! against live Frontier Scope/Policy/Bounds/robots.txt, and serving
//! deterministic count- and byte-bounded pages.

mod fetch;

use std::collections::VecDeque;
use std::sync::Arc;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::dns::{HostMapping, ResolverSource};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::happy_eyeballs::Delays;
use goodfetch_engine::response_limits::Limits as ResponseLimits;
use goodfetch_engine::run::open_run_settings;
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::tls::{CertificateExceptions, Trust};
use goodfetch_engine::{CallContext, CallError, Handler};
use goodfetch_fetch_tier::{
    FetchBounds, FetchTiers, Following, HyperTransport, SitePreferences, Transport, TransportConfig,
};
use goodfetch_frontier::map::{CompiledPriority, EffectiveMapLimits, paginate_result};
use goodfetch_frontier::{Bounds, Invariants, Scope, SharedRobotsTxt, Url};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::foxhound::map::{CRAWL_MAP, CrawlMapParams, CrawlMapResult};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::settings::{TIMEOUT_FIRST_BYTE, TIMEOUT_NAVIGATION, TIMEOUT_RUN};

use self::fetch::{DiscoveryContext, execute_discovery};
use crate::policy::crawl_domain_policy;
use crate::sync::{AtomicU64, Mutex, Ordering};

/// Maximum completed multi-page map results held in memory per engine instance
/// for `after` cursor pagination (bounded memory, STYLE.md).
const MAX_CACHED_MAPS: usize = 64;

type CachedMapEntry = (String, Arc<CrawlMapResult>);

#[derive(Clone, Default)]
struct MapCache {
    inner: Arc<Mutex<VecDeque<CachedMapEntry>>>,
    next_id: Arc<AtomicU64>,
}

impl MapCache {
    fn next_key(&self) -> String {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        format!("m{id:x}")
    }

    fn insert(&self, key: String, result: Arc<CrawlMapResult>) {
        let mut entries = self.inner.lock();
        if entries.len() >= MAX_CACHED_MAPS {
            entries.pop_front();
        }
        entries.push_back((key, result));
    }

    fn get(&self, key: &str) -> Option<Arc<CrawlMapResult>> {
        let entries = self.inner.lock();
        entries
            .iter()
            .rev()
            .find(|(stored, _)| stored == key)
            .map(|(_, result)| Arc::clone(result))
    }
}

fn encode_cursor(cache_key: &str, offset: usize) -> String {
    format!("{cache_key}:{offset}")
}

fn decode_cursor(token: &str) -> Option<(&str, usize)> {
    let (key, offset) = token.rsplit_once(':')?;
    if key.is_empty() {
        return None;
    }
    let offset = offset.parse::<usize>().ok()?;
    Some((key, offset))
}

/// Builds the `crawl.map` RPC handler sharing `tiers`'s optional transport
/// override and a bounded pagination cache.
pub(crate) fn handler(tiers: &FetchTiers) -> Handler {
    let tiers = tiers.clone();
    let cache = MapCache::default();
    Handler::new(&CRAWL_MAP, move |params, context| {
        run_map(params, context, tiers.clone(), cache.clone())
    })
}

async fn run_map(
    params: CrawlMapParams,
    context: CallContext,
    tiers: FetchTiers,
    cache: MapCache,
) -> Result<CrawlMapResult, CallError> {
    if params.limit == Some(0) {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "`limit` must be at least 1.",
        ));
    }
    if params.max_bytes == Some(0) {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "`max_bytes` must be at least 1.",
        ));
    }

    if let Some(after) = params.after.as_deref() {
        return serve_page(&cache, after, &params.url, params.limit, params.max_bytes);
    }

    let seed_url = parse_seed_url(&params.url)?;
    let given_timeout = parse_timeout(&params)?;
    let priority = CompiledPriority::compile(params.priority.as_ref())?;

    let settings = open_run_settings(
        Product::Foxhound,
        &params.settings,
        params.project,
        &context,
    )
    .await?;
    let resolved = settings.resolved();
    let policy = crawl_domain_policy(resolved, false)?;
    let scope = Scope::of_settings(resolved)?;
    let bounds = Bounds::of_settings(resolved);
    let effective_limits = EffectiveMapLimits::resolve(params.map_limits, &bounds);
    let invariants = Arc::new(Invariants::new(scope, bounds)?);
    let site_preferences = Arc::new(SitePreferences::of(resolved));
    let response_limits = ResponseLimits::of(resolved);
    let fetch_bounds = fetch_bounds_of(resolved);
    let following = Following::of(resolved);
    let deadline = resolve_deadline(given_timeout, resolved);

    let clock = context.engine().clock();
    let transport = build_transport(&tiers, resolved, &policy, &context, clock).await?;
    let robots = open_robots_copies(&context, resolved, clock).await;

    let discover = execute_discovery(DiscoveryContext {
        seed_url,
        sources: params.sources,
        limits: effective_limits,
        priority: priority.as_ref(),
        policy,
        invariants,
        site_preferences,
        response_limits,
        fetch_bounds,
        following,
        transport,
        robots,
        context: &context,
    });

    let full = match deadline {
        Some(limit) => Box::pin(limit.within(&clock, WaitedFor::ANSWER, discover)).await??,
        None => Box::pin(discover).await?,
    };

    let (mut page, next_index) = paginate_result(&full, 0, params.limit, params.max_bytes);
    if let Some(offset) = next_index {
        let cache_key = cache.next_key();
        cache.insert(cache_key.clone(), Arc::new(full));
        page.next = Some(encode_cursor(&cache_key, offset));
    }
    Ok(page)
}

fn serve_page(
    cache: &MapCache,
    after: &str,
    seed_url: &str,
    limit: Option<u32>,
    max_bytes: Option<u64>,
) -> Result<CrawlMapResult, CallError> {
    let (key, offset) = decode_cursor(after).ok_or_else(|| {
        CallError::protocol(
            ProtocolFailure::InvalidParams,
            "Invalid `crawl.map` pagination cursor.",
        )
    })?;
    let full = cache.get(key).ok_or_else(|| {
        CallError::protocol(
            ProtocolFailure::InvalidParams,
            "Expired or unknown `crawl.map` pagination cursor; start a new map.",
        )
    })?;
    if !seed_url.is_empty() {
        let normalized = parse_seed_url(seed_url)?;
        if full.seed_url != normalized.as_str() {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                "`after` pagination cursor does not match the requested seed `url`.",
            ));
        }
    }
    let (mut page, next_index) = paginate_result(&full, offset, limit, max_bytes);
    if let Some(next_offset) = next_index {
        page.next = Some(encode_cursor(key, next_offset));
    }
    Ok(page)
}

fn parse_seed_url(raw: &str) -> Result<Url, CallError> {
    let parsed = Url::parse(raw).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("Invalid seed URL `{raw}`: {error}"),
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host().is_none() {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("Seed URL `{raw}` must use `http` or `https` with a host."),
        ));
    }
    Ok(parsed)
}

enum GivenTimeout {
    Inherit,
    None,
    Explicit(Deadline),
}

fn parse_timeout(params: &CrawlMapParams) -> Result<GivenTimeout, CallError> {
    match params.timeout {
        None => Ok(GivenTimeout::Inherit),
        Some(None) => Ok(GivenTimeout::None),
        Some(Some(millis)) => Ok(GivenTimeout::Explicit(Deadline::argument(
            &TIMEOUT_RUN,
            millis,
        )?)),
    }
}

fn resolve_deadline(given: GivenTimeout, resolved: &Resolved) -> Option<Deadline> {
    match given {
        GivenTimeout::Explicit(deadline) => Some(deadline),
        GivenTimeout::None => None,
        GivenTimeout::Inherit => Deadline::of(resolved, &TIMEOUT_RUN),
    }
}

fn fetch_bounds_of(resolved: &Resolved) -> FetchBounds {
    FetchBounds {
        first_byte: Deadline::of_resolved(Some(resolved), &TIMEOUT_FIRST_BYTE),
        navigation: Deadline::of_resolved(Some(resolved), &TIMEOUT_NAVIGATION),
        limits: ResponseLimits::of(resolved),
    }
}

async fn build_transport(
    tiers: &FetchTiers,
    resolved: &Resolved,
    policy: &Policy,
    context: &CallContext,
    clock: Clock,
) -> Result<Arc<dyn Transport>, CallError> {
    if let Some(override_transport) = tiers.transport_override() {
        return Ok(override_transport);
    }
    let trust = Trust::of(resolved, context.engine().owner()).await;
    let config = TransportConfig {
        trust,
        exceptions: CertificateExceptions::default(),
        client_certificates: None,
        proxy: None,
        resolve: HostMapping::of(resolved),
        egress: policy.clone(),
        clock,
        resolver: ResolverSource::system(),
        local: None,
        delays: Delays::of(resolved),
    };
    let direct = HyperTransport::new(config).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("Failed to build HTTP transport for `crawl.map`: {error}"),
        )
    })?;
    Ok(Arc::new(direct))
}

async fn open_robots_copies(
    context: &CallContext,
    resolved: &Resolved,
    clock: Clock,
) -> Option<SharedRobotsTxt> {
    match context
        .runs()
        .shared_politeness()
        .open_shared(resolved)
        .await
    {
        Ok(politeness) => Some(SharedRobotsTxt::new(politeness, clock)),
        Err(error) => {
            tracing::warn!(%error, "shared Politeness unavailable for crawl.map; reading robots.txt without shared cache");
            None
        }
    }
}
