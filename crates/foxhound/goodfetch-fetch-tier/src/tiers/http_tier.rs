//! A Run's HTTP tier and per-Session transport management (spec #579; ADRs
//! 0020, 0021, 0044, 0046, 0087, 0093, 0105 and 0122): builds [`HttpTier`],
//! manages per-Session local-source reqwest pools ([`SessionTransports`]),
//! proxy/locale/cookie/cache/WARC transport decoration, and `robots.txt` /
//! AI-use signal-file fetches.
//!
//! Size: one concern — [`HttpTier`], its transport-decoration pipeline, and
//! [`SessionTransports`], which share `HttpTier`'s private transport fields
//! and keep every decorator order (`WithLocale`, `Caching`, `WithJar`,
//! `WarcCapture`, `FetchBackendTransport`) inside one owner.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::dns::{HostMapping, ResolverSource};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::happy_eyeballs::Delays;
use goodfetch_engine::response_cache::Caching;
use goodfetch_engine::robots_txt::{Answer, MAX_SIZE};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::runs::{ReportWarnings, RunKeys};
use goodfetch_engine::settings::{Effective, Resolved};
use goodfetch_engine::tls::{CertificateExceptions, ClientCertificates, PinBook, Trust};
use goodfetch_engine::{CALLER, CallContext, CallError, EngineContext};
use goodfetch_page::BrowserRun;
use goodfetch_page::document_request::{DocumentRequest, Unread};
use goodfetch_page::page_value::{BrowserPages, PageValue, PooledSession, ReleaseOptions};
use goodfetch_protocol::catalog::{Product, Setting};
use goodfetch_protocol::foxhound::fetch::{FETCH_BACKEND, FetchTier, IDENTIFIED_CONTACT};
use goodfetch_protocol::foxhound::report::BROWSER_VERSION_UNREAD;
use goodfetch_protocol::page::emulation::BROWSER_LOCALE;
use goodfetch_protocol::page::proxy::{PROXY_COUNTRY, PROXY_KIND, PROXY_PROVIDER, PROXY_SERVER};
use goodfetch_protocol::page::{BROWSER_HEADLESS_SHELL, SessionId};
use goodfetch_protocol::run::RunWarning;
use goodfetch_protocol::settings::SESSION_SOURCE;
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::tls::{TLS_ACCEPT_INVALID_CERTS, TLS_CLIENT_CERTIFICATES};
use url::Url;

use crate::backend::FetchBackendTransport;
use crate::cached;
use crate::chain::Following;
use crate::cookies::{Jars, WithJar};
use crate::driver::{
    FetchBounds, FetchFailure, FetchOptions, Fetched, Hop, OwnDocument, Transport, fetch,
    fetch_with,
};
use crate::gate::{Admitted, HandOver, Lease, RobotsTxtFetch};
use crate::proxied::{Proxied, SessionProxies};
use crate::redundant::{OfRun, Redundant, Requester};
use crate::sync::{AtomicU64, Mutex, Ordering};
use crate::transports::{
    AddressCheck, BridgeUpstream, BrowserFetch, LocalSource, Reqwest, TransportConfig,
    TransportIdentity,
};

/// The `proxy.*` keys that send a Run's Sessions through a proxy.
const PROXY_KEYS: [&Setting; 3] = [&PROXY_SERVER, &PROXY_PROVIDER, &PROXY_KIND];

/// The first `proxy.*` key `settings` send the Run's Sessions through a
/// proxy with, and how it is set.
pub(super) fn proxied(settings: &Resolved) -> Option<(&'static str, &Effective)> {
    PROXY_KEYS.iter().find_map(|setting| {
        settings
            .effective(setting)
            .filter(|effective| !effective.value.is_null())
            .map(|effective| (setting.name, effective))
    })
}

/// Hands the Run's report the warning that the installed browser's version
/// was not read, so its Sessions' own transport presents no browser
/// identity (ADR 0021).
async fn warn_version_unread((run, warnings): (&RunIdentity, &ReportWarnings), unread: &Unread) {
    let warning = RunWarning {
        code: BROWSER_VERSION_UNREAD.to_owned(),
        message: unread.to_string(),
        sessions: Vec::new(),
        folder: None,
        path: None,
        details: None,
    };
    if let Err(error) = warnings.warn(warning).await {
        tracing::warn!(%error, run_id = %run.id(), "the warning that the installed browser's version was not read was not kept");
    }
}

/// The invalid-certificate exceptions of `settings`' `tls.accept_invalid_certs`
/// for the Run of `run`, whose Secrets `keys` hold, pinning in the person's
/// known-certificates store of `engine`; none, logged, when an entry names
/// no host.
fn exceptions_of(
    (run, keys): (&RunIdentity, &RunKeys),
    engine: &EngineContext,
    settings: &Resolved,
) -> CertificateExceptions {
    let book = PinBook {
        store: engine.known_certificates().clone(),
        person: CALLER.to_owned(),
        run_id: Some(run.id().clone()),
        audit: Arc::new(engine.audit().clone()),
        clock: run.clock(),
    };
    CertificateExceptions::listed(
        settings.value(&TLS_ACCEPT_INVALID_CERTS),
        book,
        keys.secrets().exception_hosts(),
    )
    .unwrap_or_else(|error| {
        tracing::warn!(%error, "`tls.accept_invalid_certs` names no host, so it makes no exception");
        CertificateExceptions::default()
    })
}

/// Builds the Run's configured Fetch backend transport when `fetch.backend`
/// is set and no test seam overrides the transport (spec #597).
fn configured_backend(
    has_transport_override: bool,
    run: &Arc<BrowserRun>,
    settings: &Resolved,
    addresses: &AddressCheck,
    bounds: &FetchBounds,
    fallback: Arc<dyn Transport>,
    run_proxy: Option<Arc<Proxied>>,
) -> Option<Arc<FetchBackendTransport>> {
    if has_transport_override {
        return None;
    }
    let name = settings.value(&FETCH_BACKEND).as_str()?;
    if name.is_empty() {
        return None;
    }
    let timeout = if bounds.first_byte.duration() < bounds.navigation.duration() {
        bounds.first_byte.clone()
    } else {
        bounds.navigation.clone()
    };
    Some(Arc::new(FetchBackendTransport::new(
        name.to_owned(),
        Arc::clone(run),
        settings.clone(),
        addresses.clone(),
        timeout,
        fallback,
        run_proxy,
    )))
}

/// Immutable run-level configuration and shared Run registries owned by
/// [`HttpTier`] behind an [`Arc`] so cloning a tier per attempt or per page
/// increments a single reference count instead of deep-cloning `egress`,
/// `following`, `bridge_upstream`, `bounds`, and `addresses` (issue #5016).
struct HttpTierConfig {
    /// The Run's egress policy, which every transport judges each URL by.
    egress: Arc<Policy>,
    /// The address check of the Run's default reqwest connections, run ahead
    /// of a request whatever transport then sends it.
    addresses: AddressCheck,
    /// The upstream connection policy the light-browser bridge uses for the
    /// Run's default local source (issue 1657).
    bridge_upstream: BridgeUpstream,
    /// The timeouts its fetches wait under and the limits they read under.
    bounds: FetchBounds,
    /// Its Run's hedges and requests in flight, which no other Run shares.
    redundant: Redundant,
    /// What its requests' redirect chains follow.
    following: Following,
    /// The reqwest transports of the Run's Sessions that hold their own
    /// local addresses, which every clone shares.
    sessions: SessionTransports,
    /// The cookie jars and value-keyed cached per-Session [`WithJar`] wrappers
    /// of the Run's Sessions that send their HTTP themselves, which every
    /// clone shares.
    jars: Jars<SessionTransportKey>,
    /// The proxies of the Run's Sessions, when it sets one, which every
    /// clone shares (#1640).
    proxies: Option<SessionProxies>,
    /// What its transports answer from before they send, unless the Run
    /// only sends (ADR 0046).
    caching: Option<Arc<Caching>>,
    /// Monotonic identifier for attempt-level Fetch backend bindings
    /// ([`HttpTier::with_attempt`]) and test transport overrides so distinct
    /// bindings never share a stale cached wrapper across [`Jars`].
    next_binding_id: AtomicU64,
    /// The Run's trace handle attached to non-browser fetch-tier transports
    /// (ADRs 0031 and 0093).
    run_trace: Option<goodfetch_engine::run_trace::RunTrace>,
}

/// Session-specific upstream connection policy when [`HttpTier::of_session`]
/// binds a Session-owned [`LocalSource`] that differs from the Run's default.
pub(super) struct SessionUpstream {
    addresses: AddressCheck,
    bridge_upstream: BridgeUpstream,
}

/// Explicit value-typed descriptor key identifying one Session's resolved
/// inner transport stack inside [`Jars`] with zero raw pointer-identity checks
/// (spec #5181 / #5183).
#[derive(Clone, Debug, PartialEq, Eq)]
struct SessionTransportKey {
    site_id: u64,
    own_local: Option<Arc<LocalSource>>,
    proxy_session: Option<(Arc<str>, Option<goodfetch_protocol::page::proxy::ProxyKind>)>,
    use_backend: bool,
    backend_attempt_id: Option<u64>,
    accept_language: Option<Arc<str>>,
    caching_enabled: bool,
}

/// Value-typed key memoizing a `WarcContent::All` tap on [`WarcBinding`] so
/// repeated non-chain resolutions share one tap without double-wrapping.
#[derive(Clone, PartialEq, Eq)]
struct ResolvedTapKey {
    in_browser: bool,
    cookie_session: Option<SessionId>,
    transport: SessionTransportKey,
}

/// Run-level base site transport and optional configured Fetch backend.
#[derive(Clone)]
struct BaseDescriptor {
    site_id: u64,
    /// The engine's own fallback HTTP transport (reqwest, Run `Proxied`, or
    /// the test seam).
    site_transport: Arc<dyn Transport>,
    /// The Run's configured Fetch backend (`fetch.backend`), `None` when
    /// unconfigured or disabled via [`HttpTier::without_backend`].
    backend: Option<Arc<FetchBackendTransport>>,
}

/// Session-specific network, proxy, and locale binding established by
/// [`HttpTier::of_session`].
#[derive(Clone)]
struct SessionNetwork {
    session_key: Arc<str>,
    own_local: Option<Arc<LocalSource>>,
    direct: Option<Arc<dyn Transport>>,
    upstream: Option<Arc<SessionUpstream>>,
    proxy_kind: Option<goodfetch_protocol::page::proxy::ProxyKind>,
    proxy: Option<Arc<Proxied>>,
    accept_language: Option<Arc<str>>,
}

/// Orthogonal Session binding on [`HttpTier`]: network/locale binding
/// ([`HttpTier::of_session`]), cookie-jar and Response-cache partition binding
/// ([`HttpTier::keeping_cookies_of`]), and Borrowed-browser exposure flag
/// (`other_code_may_read`, ADR 0092).
#[derive(Clone, Default)]
struct SessionDescriptor {
    network: Option<SessionNetwork>,
    cookie_session: Option<SessionId>,
    other_code_may_read: bool,
}

/// Browser-fetch mode binding from [`HttpTier::in_browser`] (ADR 0020).
#[derive(Clone)]
struct BrowserFetchDescriptor {
    transport: Arc<dyn Transport>,
}

/// Per-attempt Fetch backend lease and Label-settings binding from
/// [`HttpTier::with_attempt`] (ADRs 0033 and 0080).
#[derive(Clone)]
struct AttemptBackendBinding {
    id: u64,
    lease: Arc<dyn goodfetch_engine::lease::LeaseCheck>,
    label_settings: goodfetch_engine::settings::Values,
}

/// Memoized `WarcContent::All` tap paired with its resolved inner transport key.
type MemoizedWarcTap = OnceLock<(ResolvedTapKey, Arc<dyn Transport>)>;

/// Per-attempt WARC capture binding from [`HttpTier::with_warc_capture`]
/// (ADRs 0105 and 0122; spec #582).
#[derive(Clone)]
struct WarcBinding {
    capture: crate::warc::WarcCapture,
    all_tap: Option<Arc<MemoizedWarcTap>>,
}

impl WarcBinding {
    fn new(capture: crate::warc::WarcCapture) -> Self {
        let all_tap = (capture.content == goodfetch_protocol::foxhound::warc::WarcContent::All)
            .then(|| Arc::new(OnceLock::new()));
        Self { capture, all_tap }
    }

    fn reset_tap_cache(&mut self) {
        if self.all_tap.is_some() {
            self.all_tap = Some(Arc::new(OnceLock::new()));
        }
    }
}

/// Per-attempt Fetch backend and WARC capture bindings on [`HttpTier`].
#[derive(Clone, Default)]
struct AttemptDescriptor {
    backend: Option<AttemptBackendBinding>,
    warc: Option<WarcBinding>,
}

/// The HTTP tier of one Run: orthogonal run-level, Session, browser-fetch,
/// and per-attempt descriptors resolved through one canonical hop-purpose
/// resolver (spec #5181 / #5183).
#[derive(Clone)]
pub struct HttpTier {
    /// Immutable run-level configuration and shared Run registries.
    config: Arc<HttpTierConfig>,
    /// Run-level base site transport and optional Fetch backend.
    base: BaseDescriptor,
    /// Optional Session network/locale, cookie-jar, and Borrowed-browser bindings.
    session: SessionDescriptor,
    /// Optional browser-fetch mode binding (`in_browser`).
    browser_fetch: Option<BrowserFetchDescriptor>,
    /// Optional per-attempt Fetch backend and WARC capture bindings.
    attempt: AttemptDescriptor,
}

/// Access guards evaluated before resolving or sending any Secret placeholder
/// on a served-tier or crawl-seed hop (ADRs 0042 and 0092).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::tiers) struct SecretHopAccess {
    /// True when the tier sends inside a Borrowed browser other code may read.
    pub(in crate::tiers) other_code_may_read: bool,
    /// True when the hop is `https:` or `wss:` to a host covered by
    /// `tls.accept_invalid_certs` (`null` or `"any"`).
    pub(in crate::tiers) tls_exception: bool,
}

/// Whether `pooled` (falling back to `run`'s `session.source`) opens a
/// Borrowed browser that other code may read (ADR 0092).
fn session_other_code_may_read(run: &RunIdentity, pooled: &PooledSession) -> bool {
    let source = match &pooled.source {
        Some(own) => own.clone(),
        None => run
            .settings()
            .and_then(|settings| settings.resolved().effective(&SESSION_SOURCE))
            .and_then(|effective| {
                serde_json::from_value::<SessionSource>(effective.value.clone()).ok()
            }),
    };
    matches!(
        source,
        Some(
            SessionSource::RunningBrowser { .. }
                | SessionSource::CdpUrl {
                    exclusive: None | Some(false),
                    ..
                }
        )
    )
}

/// The reqwest transport of each local source an open Session of the Run sends
/// from (ADR 0044), built on its first use, so the hops of Sessions that share
/// one share its connections. Each source stays kept only while at least one
/// open Session holds it: when the last Session holding a source closes
/// ([`SessionTransports::forget`]), the source's transport is dropped so a
/// closed source keeps neither its connection pool nor its resolver
/// (STYLE.md, bounded memory; #2369).
pub(super) struct SessionTransports {
    /// The Run's transport configuration, its `local` replaced for each.
    config: TransportConfig,
    /// The identity each presents: its Sessions' browser document request or
    /// `identified` user agent and signer.
    presents: Option<TransportIdentity>,
    /// The host's `LANG` captured at engine start (ADR 0059), for Sessions
    /// whose `browser.locale` is unset.
    host_lang: Option<String>,
    /// The Run's request log for transport-level resend entries (ADR 0118).
    resend_trace: Option<goodfetch_engine::run_trace::RequestLog>,
    /// The Run's trace handle for fetch-tier Timeline entries (ADR 0093).
    run_trace: Option<goodfetch_engine::run_trace::RunTrace>,
    built: Mutex<Built>,
}

/// One kept local source: its shared transport and the open Sessions that
/// currently hold it.
struct KeptSource {
    transport: (Arc<Reqwest>, Arc<SessionUpstream>),
    holders: BTreeSet<SessionId>,
}

/// The transports a Run's open Sessions hold, indexed by local source and by
/// open Session so closing a Session drops its source once no open Session
/// holds it.
#[derive(Default)]
struct Built {
    transports: BTreeMap<LocalSource, KeptSource>,
    sessions: BTreeMap<SessionId, LocalSource>,
}

/// A Session's own local source with its built transport and upstream policy.
type OwnSessionTransport<'a> = (&'a LocalSource, Arc<Reqwest>, Arc<SessionUpstream>);

impl SessionTransports {
    pub(super) fn owned(
        config: TransportConfig,
        presents: Option<TransportIdentity>,
        host_lang: Option<String>,
        resend_trace: Option<goodfetch_engine::run_trace::RequestLog>,
        run_trace: Option<goodfetch_engine::run_trace::RunTrace>,
        owner: goodfetch_engine::sync::StateOwner,
    ) -> Self {
        Self {
            config,
            presents,
            host_lang,
            resend_trace,
            run_trace,
            built: Mutex::owned(Built::default(), owner),
        }
    }

    /// The local source, transport and address check of `session` when
    /// `local` differs from the Run's own local source; `None` when the
    /// Run's own transport already sends from `local`.
    ///
    /// # Errors
    ///
    /// A message when its transport cannot be built.
    fn for_session<'a>(
        &self,
        session: &SessionId,
        local: Option<&'a LocalSource>,
    ) -> Result<Option<OwnSessionTransport<'a>>, String> {
        let Some(local) = local.filter(|local| self.config.local.as_ref() != Some(*local)) else {
            return Ok(None);
        };
        let (transport, upstream) = self.of(session, local)?;
        Ok(Some((local, transport, upstream)))
    }

    /// The transport of `local` held for `session`, built when no open Session
    /// holds `local` yet.
    ///
    /// # Errors
    ///
    /// A message when its transport cannot be built.
    pub(super) fn of(
        &self,
        session: &SessionId,
        local: &LocalSource,
    ) -> Result<(Arc<Reqwest>, Arc<SessionUpstream>), String> {
        let mut built = self.built.lock();
        if built.sessions.get(session) == Some(local)
            && let Some(kept) = built.transports.get(local)
        {
            return Ok(kept.transport.clone());
        }
        if let Some(previous) = built.sessions.remove(session) {
            Self::detach(&mut built.transports, &previous, session);
        }
        if let Some(kept) = built.transports.get_mut(local) {
            kept.holders.insert(session.clone());
            let transport = kept.transport.clone();
            built.sessions.insert(session.clone(), local.clone());
            tracing::trace!(
                target: "goodfetch::session_transports",
                action = "attached",
                kept = built.transports.len(),
                open_sessions = built.sessions.len(),
                "a Session shared a kept local source transport"
            );
            return Ok(transport);
        }
        let mut transport = Reqwest::new(TransportConfig {
            local: Some(local.clone()),
            ..self.config.clone()
        })
        .map_err(|error| error.to_string())?
        .presenting(self.presents.clone());
        if let Some(log) = &self.resend_trace {
            transport = transport.with_resend_trace(log.clone());
        }
        if let Some(trace) = &self.run_trace {
            transport = transport.with_run_trace(trace.clone());
        }
        let upstream = Arc::new(SessionUpstream {
            addresses: transport.address_check(),
            bridge_upstream: transport.bridge_upstream(),
        });
        let transport = (Arc::new(transport), upstream);
        built.transports.insert(
            local.clone(),
            KeptSource {
                transport: transport.clone(),
                holders: BTreeSet::from([session.clone()]),
            },
        );
        built.sessions.insert(session.clone(), local.clone());
        tracing::trace!(
            target: "goodfetch::session_transports",
            action = "built",
            kept = built.transports.len(),
            open_sessions = built.sessions.len(),
            "built a local source transport for a Session"
        );
        Ok(transport)
    }

    /// Detaches `session` from its local source, dropping that source's
    /// transport once no open Session holds it.
    pub(super) fn forget(&self, session: &SessionId) {
        let mut built = self.built.lock();
        let Some(local) = built.sessions.remove(session) else {
            return;
        };
        let dropped = Self::detach(&mut built.transports, &local, session);
        tracing::trace!(
            target: "goodfetch::session_transports",
            action = if dropped { "dropped" } else { "detached" },
            kept = built.transports.len(),
            open_sessions = built.sessions.len(),
            "forgot a closed Session's local source"
        );
    }

    /// Removes `session` from `local`'s holders, removing `local` from
    /// `transports` and answering `true` when it was the last holder.
    fn detach(
        transports: &mut BTreeMap<LocalSource, KeptSource>,
        local: &LocalSource,
        session: &SessionId,
    ) -> bool {
        let remove = transports.get_mut(local).is_some_and(|kept| {
            kept.holders.remove(session);
            kept.holders.is_empty()
        });
        if remove {
            transports.remove(local);
        }
        remove
    }
}

/// Why a Run's [`HttpTier`] could not be built (issue 2497).
#[derive(Debug)]
pub enum BuiltError {
    /// A typed protocol error (such as `setting_invalid` or a Secret
    /// provider error) whose own code and details end the Run.
    Call(CallError),
    /// A transport or environment fault whose message ends the Run as
    /// `run_state_unavailable`.
    Unavailable(String),
}

/// The identity `run`'s HTTP transport presents on each hop (ADRs 0021, 0045
/// and 0090; issues 2315 and 2497).
async fn transport_identity(
    browser: Option<&Arc<dyn BrowserPages>>,
    run: &Arc<BrowserRun>,
    context: &CallContext,
    host_lang: Option<&str>,
    settings: &Resolved,
) -> Result<Option<TransportIdentity>, CallError> {
    let pool_sources = super::run_pool_sources(settings);
    if let Some(plan) =
        goodfetch_page::run_signing_plan_for_sources(settings, &pool_sources, context)?
    {
        let signer = goodfetch_page::open_signing_plan(run, &plan, context).await?;
        let product = Product::Foxhound.executable_name();
        let version = &context.identity().product_version;
        let user_agent = match settings.value(&IDENTIFIED_CONTACT).as_str() {
            Some(contact) => format!("{product}/{version} (+{contact})"),
            None => format!("{product}/{version}"),
        };
        return Ok(Some(TransportIdentity::Identified { user_agent, signer }));
    }
    // Strict HTTP prohibits every browser executable discovery, `--version`
    // call, download and probe (Spec #4754 / #4850).
    if settings.is_strict_http() {
        return Ok(None);
    }
    let request = match browser {
        Some(pages) => match pages.document_request(&run.identity).await {
            Ok(request) => request,
            Err(unread) => {
                warn_version_unread((&run.identity, &run.warnings), &unread).await;
                None
            }
        },
        None => None,
    };
    let locale = settings
        .value(&BROWSER_LOCALE)
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let headless_shell = settings
        .value(&BROWSER_HEADLESS_SHELL)
        .as_bool()
        .unwrap_or(false);
    // `chrome-headless-shell` emits its `--accept-lang` BCP-47 tag list
    // verbatim on HTTP without adding `;q=` weights (so `navigator.languages`
    // stays valid BCP-47 without header reordering; #3297); mirror that list
    // when no explicit `browser.locale` override is active.
    Ok(request.map(|doc| {
        let doc = if locale.is_none() && headless_shell {
            doc.with_accept_language(&DocumentRequest::accept_language_list_for_host(host_lang))
        } else {
            doc.with_locale(locale, host_lang)
        };
        TransportIdentity::Browser(doc)
    }))
}

/// A transport wrapper that overrides the presented `accept-language` header
/// for a `standard` Session whose `browser.locale` differs from the Run's
/// default (ADR 0021; issue 2533).
struct WithLocale {
    transport: Arc<dyn Transport>,
    accept_language: Arc<str>,
}

impl Transport for WithLocale {
    fn send<'a>(
        &'a self,
        hop: &'a Hop,
        reuse: crate::driver::Reuse,
    ) -> crate::driver::Sending<'a, crate::driver::Sent> {
        self.transport.send(hop, reuse)
    }

    fn presents(&self, url: &Url) -> crate::headers::Headers {
        let mut headers = self.transport.presents(url);
        headers.replace_in_place("accept-language", &self.accept_language);
        headers
    }

    fn sign(&self, url: &Url) -> Option<goodfetch_engine::request_signing::SignedHeaders> {
        self.transport.sign(url)
    }

    fn proxy(&self) -> Option<Url> {
        self.transport.proxy()
    }

    fn tier(&self) -> FetchTier {
        self.transport.tier()
    }

    fn resend_trace(&self) -> Option<&goodfetch_engine::run_trace::RequestLog> {
        self.transport.resend_trace()
    }

    fn run_trace(&self) -> Option<&goodfetch_engine::run_trace::RunTrace> {
        self.transport.run_trace()
    }

    fn resend_charging(
        &self,
        url: &Url,
    ) -> Option<(&goodfetch_engine::ledger::RunCharging, Option<&str>)> {
        self.transport.resend_charging(url)
    }
}

/// Builds the Run's Response-cache wrapper, carrying its Secret masks and
/// optional proxy country.
fn build_caching(
    run: &BrowserRun,
    context: &CallContext,
    settings: &Resolved,
) -> Option<Arc<Caching>> {
    Caching::of(
        context
            .engine()
            .response_source_for(run.identity.id(), settings)
            .active_effects(run.send_window.active_bodies()),
        CALLER,
        run.identity.id().clone(),
        run.identity.clock(),
    )
    .map(|caching| {
        let caching = caching.with_masks(run.keys.secrets().mask().masks().clone());
        match settings.value(&PROXY_COUNTRY).as_str() {
            Some(country) if !country.is_empty() => caching.with_country(country),
            _ => caching,
        }
    })
}

/// `transport` answering from `caching` first, when the Run does not only
/// send.
fn answering(caching: Option<&Arc<Caching>>, transport: &Arc<dyn Transport>) -> Arc<dyn Transport> {
    match caching {
        Some(caching) => cached::over(caching, Arc::clone(transport)),
        None => Arc::clone(transport),
    }
}

/// The semantic purpose of an HTTP-tier hop, governing which transport stages
/// (`FetchBackendTransport`, `WithLocale`, `Caching` / deferred stores,
/// `WithJar`, `WarcCapture`, `BrowserFetch`) compose for it (spec #5181 / #5183).
#[derive(Clone, Copy)]
pub(in crate::tiers) enum HopPurpose<'a> {
    /// Served document hop with deferred Response-cache stores and
    /// document-scope WARC capture (ADRs 0006, 0046, 0105 and 0122).
    DeferredDocument {
        following: &'a Following,
        deferred: &'a cached::DeferredStores,
    },
    /// Ordinary HTTP hop on this tier.
    Ordinary,
    /// Source read hop that may bypass cache revalidation under
    /// `conditional_revisit` (ADR 0139).
    Source { following: &'a Following },
    /// Secret-bearing crawl document hop (ADRs 0021, 0033 and 0092).
    SecretCrawlDocument {
        serve_transport: &'a Arc<dyn Transport>,
    },
    /// `page.request` hop on a served page (ADRs 0033, 0092, 0104 and 0106).
    PageRequest(PageRequestTransport),
    /// Engine-owned site-level file hop (`robots.txt`, AI-use signal files;
    /// ADRs 0086, 0105 and 0122).
    SiteFile,
}

#[derive(Clone, Copy)]
enum CacheMode<'a> {
    Standard,
    Chain {
        run_caching: &'a Arc<Caching>,
        deferred: Option<&'a cached::DeferredStores>,
        conditional_revisit: bool,
    },
    Bypass,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WarcScope {
    AllOnly,
    DocumentsAndAll,
}

#[derive(Clone, Copy)]
struct HopPolicy<'a> {
    use_backend: bool,
    cache: CacheMode<'a>,
    warc: WarcScope,
}

/// The Run's base site transport and optional proxy registries selected during
/// [`HttpTier::build`].
struct RunSiteTransport {
    site_transport: Arc<dyn Transport>,
    proxies: Option<SessionProxies>,
    run_proxy: Option<Arc<Proxied>>,
}

fn select_run_site_transport(
    transport_override: Option<&Arc<dyn Transport>>,
    run: &Arc<BrowserRun>,
    settings: &Resolved,
    config: &TransportConfig,
    presents: Option<&TransportIdentity>,
    reqwest: Reqwest,
) -> RunSiteTransport {
    match transport_override {
        Some(transport) => RunSiteTransport {
            site_transport: Arc::clone(transport),
            proxies: None,
            run_proxy: None,
        },
        None if proxied(settings).is_some() => {
            let proxies = SessionProxies::new(
                run,
                settings,
                config.clone(),
                presents.cloned(),
                Arc::new(reqwest),
            );
            let run_proxy = proxies.of_run();
            RunSiteTransport {
                site_transport: Arc::clone(&run_proxy) as Arc<dyn Transport>,
                proxies: Some(proxies),
                run_proxy: Some(run_proxy),
            }
        }
        None => RunSiteTransport {
            site_transport: Arc::new(reqwest),
            proxies: None,
            run_proxy: None,
        },
    }
}

/// How many redirects a robots.txt fetch follows: RFC 9309 §2.3.1.2's
/// least.
const ROBOTS_TXT_REDIRECTS: usize = goodfetch_engine::robots_txt::MAX_REDIRECTS;

/// Which transport a served page's `page.request` hop uses (ADRs 0033,
/// 0092, 0104 and 0106).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tiers) enum PageRequestTransport {
    /// The tier's normal transport (may use a Fetch backend or Response cache).
    Standard,
    /// The engine's own transport, bypassing any Fetch backend (Effects).
    BypassBackend,
    /// Uncached engine transport (no Fetch backend, no Response cache unless
    /// replaying) with Session cookies and optional `warc.content: all`
    /// capture (Secret-bearing requests).
    Secret,
}

impl HttpTier {
    /// Builds a Run's [`HttpTier`], using `transport_override` in place of
    /// reqwest when the fetch tiers serve from an in-memory test/benchmark
    /// transport.
    pub(super) async fn build(
        browser: Option<&Arc<dyn BrowserPages>>,
        transport_override: Option<&Arc<dyn Transport>>,
        run: &Arc<BrowserRun>,
        context: &CallContext,
        settings: &Resolved,
        local: Option<LocalSource>,
    ) -> Result<Self, BuiltError> {
        let engine = context.engine();
        let identity = &run.identity;
        let egress =
            Policy::of(settings).map_err(|error| BuiltError::Unavailable(error.to_string()))?;
        let trust = Trust::of(settings, identity.owner()).await;
        let client_certificates = ClientCertificates::listed(
            settings.value(&TLS_CLIENT_CERTIFICATES),
            run.keys.secrets().clone(),
            settings
                .effective(&TLS_CLIENT_CERTIFICATES)
                .map(|effective| effective.layer),
            Some(identity.id().clone()),
        )
        .map_err(|error| BuiltError::Unavailable(error.to_string()))?;
        let config = TransportConfig {
            trust,
            exceptions: exceptions_of((identity, &run.keys), engine, settings),
            client_certificates: Some(client_certificates),
            proxy: None,
            resolve: HostMapping::of(settings),
            egress: egress.clone(),
            clock: identity.clock(),
            resolver: ResolverSource::system(),
            local,
            delays: Delays::of(settings),
        };
        // Every Session of the Run shares one transport identity: for an
        // `identified` Run its product User-Agent and Web Bot Auth signer
        // (ADRs 0021, 0045 and 0090; issue 2497), otherwise the document
        // request of the browser build its Sessions would launch.
        let presents = transport_identity(browser, run, context, engine.host_lang(), settings)
            .await
            .map_err(BuiltError::Call)?;
        let resend_trace = goodfetch_engine::run_trace::RequestLog::new(&run.trace);
        let reqwest = Reqwest::new(config.clone())
            .map_err(|error| BuiltError::Unavailable(error.to_string()))?
            .presenting(presents.clone())
            .with_resend_trace(resend_trace.clone())
            .with_run_trace(run.trace.clone());
        let addresses = reqwest.address_check();
        let bridge_upstream = reqwest.bridge_upstream();
        let RunSiteTransport {
            site_transport,
            proxies,
            run_proxy,
        } = select_run_site_transport(
            transport_override,
            run,
            settings,
            &config,
            presents.as_ref(),
            reqwest,
        );
        let bounds = FetchBounds::of(settings);
        let backend = configured_backend(
            transport_override.is_some(),
            run,
            settings,
            &addresses,
            &bounds,
            Arc::clone(&site_transport),
            run_proxy,
        );
        let caching = build_caching(run, context, settings);
        let state_owner = run.identity.owner().state_owner();
        let tier_config = Arc::new(HttpTierConfig {
            egress: Arc::new(egress),
            addresses,
            bridge_upstream,
            bounds,
            redundant: Redundant::owned(settings, state_owner.clone()),
            following: Following::of(settings),
            sessions: SessionTransports::owned(
                config,
                presents,
                engine.host_lang().map(str::to_owned),
                Some(resend_trace),
                Some(run.trace.clone()),
                state_owner,
            ),
            jars: Jars::new(identity.clock()),
            proxies,
            caching,
            next_binding_id: AtomicU64::new(0),
            run_trace: Some(run.trace.clone()),
        });
        Ok(Self {
            config: tier_config,
            base: BaseDescriptor {
                site_id: 0,
                site_transport,
                backend,
            },
            session: SessionDescriptor::default(),
            browser_fetch: None,
            attempt: AttemptDescriptor::default(),
        })
    }

    fn reset_warc_tap_cache(&mut self) {
        if let Some(warc) = &mut self.attempt.warc {
            warc.reset_tap_cache();
        }
    }

    /// Returns a clone whose transport sends through browser-fetch from inside
    /// `pooled`'s browser context (ADR 0020): excludes Response caching, cookie
    /// jars, `WithLocale`, and Fetch backends while preserving
    /// `other_code_may_read` and WARC capture.
    pub(super) fn in_browser(
        &self,
        pages: Arc<dyn BrowserPages>,
        run: &RunIdentity,
        pooled: &PooledSession,
        hand_over: &Arc<HandOver>,
        context: &CallContext,
        reuse: ReleaseOptions,
    ) -> Self {
        let other_code_may_read = session_other_code_may_read(run, pooled);
        let transport: Arc<dyn Transport> = Arc::new(BrowserFetch {
            pages,
            run_id: run.id().clone(),
            pooled: pooled.clone(),
            value: PageValue::new(Admitted, Lease::new(Arc::clone(hand_over))),
            context: context.clone(),
            egress: Arc::clone(&self.config.egress),
            reuse,
            run_trace: self.config.run_trace.clone(),
            attempt: hand_over.attempt(),
        });
        // The browser decodes what it fetches, which the Response cache
        // never stores, and owns its own cookie jar and locale, so
        // `browser_fetch` mode excludes caching, cookie jars, locale, and
        // Fetch backends while preserving `other_code_may_read` and WARC.
        let mut tier = self.clone();
        tier.session.other_code_may_read = other_code_may_read;
        tier.browser_fetch = Some(BrowserFetchDescriptor { transport });
        tier.reset_warc_tap_cache();
        tier
    }

    /// Whether this tier sends hops through a Session's browser context
    /// (`FetchTier::BrowserFetch`), which handles HTTP 401 authentication
    /// itself via CDP Fetch.authRequired (ADR 0092; #689).
    pub(in crate::tiers) fn is_in_browser(&self) -> bool {
        self.browser_fetch
            .as_ref()
            .map_or_else(|| self.base.site_transport.tier(), |bf| bf.transport.tier())
            == FetchTier::BrowserFetch
    }

    /// Access guards for a Secret-bearing hop to `url` on this tier: refuses
    /// Borrowed browsers that other code may read (ADR 0092) and `https:` /
    /// `wss:` hosts covered by `tls.accept_invalid_certs` (ADR 0042) before
    /// any Secret resolves or any network I/O leaves.
    pub(in crate::tiers) fn secret_hop_access(&self, url: &Url) -> SecretHopAccess {
        let tls_exception = matches!(url.scheme(), "https" | "wss")
            && url
                .host_str()
                .is_some_and(|host| self.config.sessions.config.exceptions.covers(host));
        SecretHopAccess {
            other_code_may_read: self.session.other_code_may_read,
            tls_exception,
        }
    }

    /// Whether a Fetch backend is configured and active on this tier.
    pub fn has_backend(&self) -> bool {
        self.browser_fetch.is_none() && self.base.backend.is_some()
    }

    /// The upstream connection policy the light-browser bridge uses for this
    /// tier's Session.
    pub(super) fn bridge_upstream(&self) -> BridgeUpstream {
        self.session
            .network
            .as_ref()
            .and_then(|network| network.upstream.as_ref())
            .map_or(&self.config.bridge_upstream, |upstream| {
                &upstream.bridge_upstream
            })
            .clone()
    }

    /// What this tier's redirect chains follow.
    pub(in crate::tiers) fn following(&self) -> &Following {
        &self.config.following
    }

    /// Redirect-following policy for a handler's own navigation on a document
    /// tier: identical to [`Self::following`] except refresh directives are
    /// never followed (ADR 0118).
    pub(in crate::tiers) fn following_without_refresh(&self) -> Following {
        Following {
            refresh: false,
            ..self.config.following.clone()
        }
    }

    /// Fetches a crawl request's lead hop through this Run's coalescing and
    /// hedging layer under this tier's timeouts and body limits.
    pub(super) fn fetch_lead_hop<'a>(
        &'a self,
        transport: &'a dyn Transport,
        of_run: OfRun<'a>,
        hop: (&'a Hop, Option<OwnDocument<'a>>),
        requester: &'a Requester<'a>,
    ) -> impl std::future::Future<Output = Result<Fetched, FetchFailure>> + 'a {
        self.config
            .redundant
            .fetch(transport, &self.config.bounds, of_run, hop, requester)
    }

    /// Fetches a follow-up or secret-bearing hop for a crawl request's own
    /// document under this tier's timeouts and body limits.
    pub(super) fn fetch_own_hop<'a>(
        &'a self,
        transport: &'a dyn Transport,
        hop: &'a Hop,
        clock: &'a Clock,
        own: OwnDocument<'a>,
    ) -> impl std::future::Future<Output = Result<Fetched, FetchFailure>> + 'a {
        fetch_with(
            transport,
            hop,
            &self.config.bounds,
            clock,
            FetchOptions {
                own: Some(own),
                ..FetchOptions::default()
            },
        )
    }

    /// The engine's innermost HTTP transport for this tier (Session proxy,
    /// Session local-source `Reqwest`, or Run `site_transport`), bypassing any
    /// Fetch backend.
    fn resolve_engine_transport(&self) -> Arc<dyn Transport> {
        if let Some(network) = &self.session.network {
            if let Some(proxy) = &network.proxy {
                return Arc::clone(proxy) as Arc<dyn Transport>;
            }
            if let Some(direct) = &network.direct {
                return Arc::clone(direct);
            }
        }
        if self.base.site_id == 0
            && let Some(backend) = &self.base.backend
        {
            return backend.fallback();
        }
        Arc::clone(&self.base.site_transport)
    }

    /// Resolves the innermost transport plus optional `FetchBackendTransport`
    /// and `WithLocale` stages.
    fn resolve_base_transport(&self, use_backend: bool) -> Arc<dyn Transport> {
        let base = if use_backend && let Some(run_backend) = &self.base.backend {
            let needs_session_backend =
                self.session.network.as_ref().is_some_and(|n| {
                    n.upstream.is_some() || n.proxy.is_some() || n.direct.is_some()
                });
            if !needs_session_backend && self.attempt.backend.is_none() {
                Arc::clone(run_backend) as Arc<dyn Transport>
            } else {
                let mut backend =
                    if needs_session_backend && let Some(network) = &self.session.network {
                        let fallback = self.resolve_engine_transport();
                        let addresses = network
                            .upstream
                            .as_ref()
                            .map_or(&self.config.addresses, |upstream| &upstream.addresses);
                        run_backend.for_session(addresses.clone(), network.proxy.clone(), fallback)
                    } else {
                        (**run_backend).clone()
                    };
                if let Some(attempt) = &self.attempt.backend {
                    backend =
                        backend.for_attempt(Arc::clone(&attempt.lease), &attempt.label_settings);
                }
                Arc::new(backend) as Arc<dyn Transport>
            }
        } else {
            self.resolve_engine_transport()
        };
        match self
            .session
            .network
            .as_ref()
            .and_then(|network| network.accept_language.as_ref())
        {
            Some(accept_language) => Arc::new(WithLocale {
                transport: base,
                accept_language: Arc::clone(accept_language),
            }),
            None => base,
        }
    }

    /// Builds the explicit value-typed cache key for one Session's resolved
    /// inner transport stack inside [`Jars`].
    fn transport_key(&self, effective_backend: bool, caching_enabled: bool) -> SessionTransportKey {
        let (own_local, proxy_session, accept_language) = match &self.session.network {
            Some(network) => (
                network.own_local.clone(),
                network
                    .proxy
                    .is_some()
                    .then(|| (Arc::clone(&network.session_key), network.proxy_kind)),
                network.accept_language.clone(),
            ),
            None => (None, None, None),
        };
        SessionTransportKey {
            site_id: self.base.site_id,
            own_local,
            proxy_session,
            use_backend: effective_backend,
            backend_attempt_id: if effective_backend {
                self.attempt.backend.as_ref().map(|attempt| attempt.id)
            } else {
                None
            },
            accept_language,
            caching_enabled,
        }
    }

    /// Wraps `inner` with at most one [`crate::warc::WarcTap`] when `scope`
    /// matches `self.attempt.warc`, reusing the memoized `WarcContent::All`
    /// tap whenever `tap_key` matches.
    fn apply_warc(
        &self,
        scope: WarcScope,
        tap_key: Option<ResolvedTapKey>,
        inner: Arc<dyn Transport>,
    ) -> Arc<dyn Transport> {
        let Some(warc) = &self.attempt.warc else {
            return inner;
        };
        let capture_this = match scope {
            WarcScope::DocumentsAndAll => true,
            WarcScope::AllOnly => {
                warc.capture.content == goodfetch_protocol::foxhound::warc::WarcContent::All
            }
        };
        if !capture_this {
            return inner;
        }
        if let (Some(all_tap), Some(key)) = (&warc.all_tap, tap_key) {
            if let Some((cached_key, cached_tap)) = all_tap.get()
                && cached_key == &key
            {
                return Arc::clone(cached_tap);
            }
            let wrapped = crate::warc::wrap(warc.capture.clone(), inner);
            let _ = all_tap.set((key, Arc::clone(&wrapped)));
            return wrapped;
        }
        crate::warc::wrap(warc.capture.clone(), inner)
    }

    /// Maps a [`HopPurpose`] to its stage-composition [`HopPolicy`].
    fn hop_policy<'a>(&'a self, purpose: HopPurpose<'a>) -> HopPolicy<'a> {
        match purpose {
            HopPurpose::DeferredDocument {
                following,
                deferred,
            } => HopPolicy {
                use_backend: true,
                cache: if let Some(run_caching) = &self.config.caching {
                    CacheMode::Chain {
                        run_caching,
                        deferred: Some(deferred),
                        conditional_revisit: following.conditional_revisit,
                    }
                } else {
                    CacheMode::Standard
                },
                warc: WarcScope::DocumentsAndAll,
            },
            HopPurpose::Ordinary | HopPurpose::PageRequest(PageRequestTransport::Standard) => {
                HopPolicy {
                    use_backend: true,
                    cache: CacheMode::Standard,
                    warc: WarcScope::AllOnly,
                }
            }
            HopPurpose::Source { following } => HopPolicy {
                use_backend: true,
                cache: if let Some(run_caching) = &self.config.caching
                    && following.conditional_revisit
                {
                    CacheMode::Chain {
                        run_caching,
                        deferred: None,
                        conditional_revisit: true,
                    }
                } else {
                    CacheMode::Standard
                },
                warc: WarcScope::AllOnly,
            },
            HopPurpose::SecretCrawlDocument { .. } => HopPolicy {
                use_backend: false,
                cache: CacheMode::Bypass,
                warc: WarcScope::DocumentsAndAll,
            },
            HopPurpose::PageRequest(PageRequestTransport::BypassBackend) | HopPurpose::SiteFile => {
                HopPolicy {
                    use_backend: false,
                    cache: CacheMode::Standard,
                    warc: WarcScope::AllOnly,
                }
            }
            HopPurpose::PageRequest(PageRequestTransport::Secret) => HopPolicy {
                use_backend: false,
                cache: if self.replaying() {
                    CacheMode::Standard
                } else {
                    CacheMode::Bypass
                },
                warc: WarcScope::AllOnly,
            },
        }
    }

    /// Resolves the HTTP-client stage stack (`FetchBackendTransport`,
    /// `WithLocale`, `Caching` / deferred stores, `WithJar`, and `WarcTap`)
    /// for `policy` when not in `browser_fetch` mode.
    fn resolve_http_transport(&self, policy: HopPolicy<'_>) -> Arc<dyn Transport> {
        let effective_backend = policy.use_backend && self.base.backend.is_some();
        match policy.cache {
            CacheMode::Standard => {
                let caching_enabled = self.config.caching.is_some();
                let key = self.transport_key(effective_backend, caching_enabled);
                let inner = if let Some(session) = &self.session.cookie_session {
                    if !effective_backend && self.base.backend.is_some() {
                        let (jar, session_caching) = self
                            .config
                            .jars
                            .jar_and_caching(session, self.config.caching.as_ref());
                        let base = self.resolve_base_transport(false);
                        Arc::new(WithJar {
                            transport: answering(session_caching.as_ref(), &base),
                            jar,
                        }) as Arc<dyn Transport>
                    } else {
                        self.config.jars.with_jar(
                            session,
                            &key,
                            self.config.caching.as_ref(),
                            |session_caching| {
                                let base = self.resolve_base_transport(effective_backend);
                                answering(session_caching, &base)
                            },
                        )
                    }
                } else {
                    let base = self.resolve_base_transport(effective_backend);
                    answering(self.config.caching.as_ref(), &base)
                };
                let tap_key = self
                    .attempt
                    .warc
                    .as_ref()
                    .filter(|warc| warc.all_tap.is_some())
                    .map(|_| ResolvedTapKey {
                        in_browser: false,
                        cookie_session: self.session.cookie_session.clone(),
                        transport: key,
                    });
                self.apply_warc(policy.warc, tap_key, inner)
            }
            CacheMode::Bypass => {
                let base = self.resolve_base_transport(effective_backend);
                let inner = if let Some(session) = &self.session.cookie_session {
                    let (jar, _) = self.config.jars.jar_and_caching(session, None);
                    Arc::new(WithJar {
                        transport: base,
                        jar,
                    }) as Arc<dyn Transport>
                } else {
                    base
                };
                self.apply_warc(policy.warc, None, inner)
            }
            CacheMode::Chain {
                run_caching,
                deferred,
                conditional_revisit,
            } => {
                let base = self.resolve_base_transport(effective_backend);
                let inner = if let Some(session) = &self.session.cookie_session {
                    let (jar, session_caching) =
                        self.config.jars.jar_and_caching(session, Some(run_caching));
                    let caching = session_caching.as_ref().unwrap_or(run_caching);
                    let cached =
                        cached::for_chain(caching, base, deferred.cloned(), conditional_revisit);
                    Arc::new(WithJar {
                        transport: cached,
                        jar,
                    }) as Arc<dyn Transport>
                } else {
                    cached::for_chain(run_caching, base, deferred.cloned(), conditional_revisit)
                };
                self.apply_warc(policy.warc, None, inner)
            }
        }
    }

    /// Canonical hop-purpose transport resolver: composes `FetchBackendTransport`,
    /// `WithLocale`, `Caching` / deferred chain stores, `WithJar`,
    /// `WarcCapture`, `Proxied`, and `BrowserFetch` in one fixed stage order
    /// independent of builder call order (spec #5181 / #5183).
    pub(in crate::tiers) fn resolve_transport(
        &self,
        purpose: HopPurpose<'_>,
    ) -> Arc<dyn Transport> {
        if let HopPurpose::SecretCrawlDocument { serve_transport } = purpose
            && self.replaying()
        {
            return Arc::clone(serve_transport);
        }
        let policy = self.hop_policy(purpose);
        if let Some(browser_fetch) = &self.browser_fetch {
            let tap_key = self
                .attempt
                .warc
                .as_ref()
                .filter(|warc| warc.all_tap.is_some())
                .map(|_| ResolvedTapKey {
                    in_browser: true,
                    cookie_session: None,
                    transport: self.transport_key(false, false),
                });
            return self.apply_warc(policy.warc, tap_key, Arc::clone(&browser_fetch.transport));
        }
        self.resolve_http_transport(policy)
    }

    /// Builds the transport for a secret-bearing crawl hop: replays through
    /// `serve_transport` when replaying, otherwise uses the engine's uncached
    /// transport with Session locale, cookies and optional WARC tap so
    /// plaintext Secrets never enter a Fetch backend, coalescing, or Response
    /// cache (ADR 0033).
    pub(super) fn secret_hop_transport(
        &self,
        serve_transport: &Arc<dyn Transport>,
    ) -> Arc<dyn Transport> {
        self.resolve_transport(HopPurpose::SecretCrawlDocument { serve_transport })
    }

    /// Sends one hop on this tier's active transport under its bounds.
    pub(in crate::tiers) async fn fetch_hop(
        &self,
        hop: &Hop,
        clock: &Clock,
    ) -> Result<Fetched, FetchFailure> {
        let transport = self.resolve_transport(HopPurpose::Ordinary);
        fetch(transport.as_ref(), hop, &self.config.bounds, clock).await
    }

    pub(super) async fn fetch_source_hop(
        &self,
        hop: &Hop,
        clock: &Clock,
        following: &Following,
    ) -> Result<Fetched, FetchFailure> {
        let transport = self.resolve_transport(HopPurpose::Source { following });
        fetch(transport.as_ref(), hop, &self.config.bounds, clock).await
    }

    /// Sends one hop of a served page's `page.request`, selecting the
    /// transport for `mode` (ADRs 0033, 0092, 0104 and 0106).
    pub(in crate::tiers) async fn send_page_request(
        &self,
        hop: &Hop,
        clock: &Clock,
        mode: PageRequestTransport,
    ) -> Result<Fetched, FetchFailure> {
        let transport = match mode {
            PageRequestTransport::Secret => self.secret_page_request_transport(),
            other => self.resolve_transport(HopPurpose::PageRequest(other)),
        };
        fetch(transport.as_ref(), hop, &self.config.bounds, clock).await
    }

    /// Builds the transport for a secret-bearing `page.request` hop: replays
    /// through [`Self::engine_transport`] when replaying, otherwise uses the
    /// engine's uncached transport with Session locale, cookies and optional
    /// `warc.content: all` tap so plaintext Secrets never enter a Fetch
    /// backend or Response cache (ADRs 0033 and 0092).
    pub(in crate::tiers) fn secret_page_request_transport(&self) -> Arc<dyn Transport> {
        self.resolve_transport(HopPurpose::PageRequest(PageRequestTransport::Secret))
    }

    /// The tier as the pool Session `session`, holding the local addresses
    /// `local` and resolved `browser.locale` `locale`, sends on it: its
    /// connections and DNS queries leave from `local` (ADR 0044), from the
    /// Run's for `None`; when the Run sets a proxy, its hops go through the
    /// proxy the Session took on its first hop, which it holds until it
    /// retires (#1640); and on a `standard` Session, a Session-specific
    /// `locale` overrides the Run's presented `Accept-Language` on its
    /// documents, redirect hops and robots.txt reads (ADR 0021; issue 2533).
    /// Passing `locale: None` explicitly clears any prior `Accept-Language`
    /// override.
    ///
    /// # Errors
    ///
    /// A message when its transport cannot be built.
    pub fn of_session(
        &self,
        session: &SessionId,
        proxy_kind: Option<goodfetch_protocol::page::proxy::ProxyKind>,
        local: Option<&LocalSource>,
        locale: Option<&str>,
    ) -> Result<HttpTier, String> {
        let (own_local, direct, upstream) =
            match self.config.sessions.for_session(session, local)? {
                Some((local, transport, upstream)) => (
                    Some(Arc::new(local.clone())),
                    Some(transport as Arc<dyn Transport>),
                    Some(upstream),
                ),
                None => (None, None, None),
            };
        let proxy = self.config.proxies.as_ref().map(|proxies| {
            proxies.of(
                session,
                proxy_kind,
                own_local.as_deref().cloned(),
                direct.clone(),
            )
        });
        let accept_language: Option<Arc<str>> = match locale {
            Some(locale)
                if matches!(
                    self.config.sessions.presents,
                    Some(TransportIdentity::Browser(_))
                ) =>
            {
                Some(Arc::from(DocumentRequest::accept_language_for(
                    Some(locale),
                    self.config.sessions.host_lang.as_deref(),
                )))
            }
            _ => None,
        };
        let mut tier = self.clone();
        tier.session.network =
            if own_local.is_none() && proxy.is_none() && accept_language.is_none() {
                None
            } else {
                Some(SessionNetwork {
                    session_key: Arc::from(session.0.as_str()),
                    own_local,
                    direct,
                    upstream,
                    proxy_kind,
                    proxy,
                    accept_language,
                })
            };
        tier.reset_warc_tap_cache();
        Ok(tier)
    }

    /// Whether this Session's proxy has not finished opening yet (spec #600;
    /// ADR 0102).
    #[must_use]
    pub fn needs_session_open(&self) -> bool {
        self.session
            .network
            .as_ref()
            .and_then(|network| network.proxy.as_ref())
            .is_some_and(|proxy| !proxy.is_open())
    }

    /// Opens this Session's proxy now if it has not opened yet, returning any
    /// proxy open [`CallError`] (such as `proxy_unavailable` or
    /// `setting_invalid`) without re-opening on the subsequent fetch (spec
    /// #600; ADR 0102).
    ///
    /// # Errors
    ///
    /// A proxy open [`CallError`] when opening the Session's proxy failed.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: dropping the future while `proxy.ensure_open()` is in
    /// flight leaves proxy opening uninitialized so a later `open_session` or
    /// hop call retries it cleanly.
    pub async fn open_session(&self) -> Result<(), CallError> {
        let Some(proxy) = self
            .session
            .network
            .as_ref()
            .and_then(|network| network.proxy.as_ref())
        else {
            return Ok(());
        };
        match proxy.ensure_open().await {
            Err(crate::driver::TransportFailure::Proxy(failure)) => Err(failure.0),
            Ok(()) | Err(_) => Ok(()),
        }
    }

    /// The tier as the pool Session `session` sends on it itself: its
    /// hops carry the cookies the answers to its earlier hops set, a
    /// redirect's among them, and keep those their own answers set (RFC
    /// 6265), in a jar no other Session reads (ADR 0021); those it sends
    /// with a cookie or a credential, or whose answer sets one, are
    /// answered from and kept in its own partition of the Response cache,
    /// which no other Session reads (ADR 0046).
    #[must_use]
    pub fn keeping_cookies_of(&self, session: &SessionId) -> HttpTier {
        let mut tier = self.clone();
        tier.session.cookie_session = Some(session.clone());
        tier.reset_warc_tap_cache();
        tier
    }

    /// Attaches a per-attempt WARC capture tap to this tier (ADRs 0105 and
    /// 0122; spec #582). Document fetches and their redirect hops are always
    /// captured; non-document HTTP fetches (`robots.txt`, `page.request`) are
    /// captured when `capture.content` is `all`.
    #[must_use]
    pub fn with_warc_capture(&self, capture: crate::warc::WarcCapture) -> HttpTier {
        let mut tier = self.clone();
        tier.attempt.warc = Some(WarcBinding::new(capture));
        tier
    }

    /// A transport for one served document fetch whose cache stores wait in
    /// the returned [`cached::DeferredStores`] until Block classification and
    /// Page check pass (ADRs 0006 and 0046, issue 795).
    pub(super) fn deferred_transport(
        &self,
        following: &Following,
    ) -> (Arc<dyn Transport>, cached::DeferredStores) {
        let deferred = cached::DeferredStores::default();
        let transport = self.resolve_transport(HopPurpose::DeferredDocument {
            following,
            deferred: &deferred,
        });
        (transport, deferred)
    }

    /// Returns a clone whose Fetch backend transport is bound to `lease` and
    /// `label_settings` so every `fetch.request` checks and never outlives the
    /// attempt's lease (ADRs 0033 and 0080) and bypasses the Fetch backend for
    /// logged-in or `session.http_credentials` Labels (story 7-205).
    pub(crate) fn with_attempt(
        &self,
        lease: Arc<dyn goodfetch_engine::lease::LeaseCheck>,
        label_settings: &goodfetch_engine::settings::Values,
    ) -> Self {
        if self.base.backend.is_none() {
            return self.clone();
        }
        let id = self.config.next_binding_id.fetch_add(1, Ordering::Relaxed) + 1;
        let mut tier = self.clone();
        tier.attempt.backend = Some(AttemptBackendBinding {
            id,
            lease,
            label_settings: label_settings.clone(),
        });
        tier.reset_warc_tap_cache();
        tier
    }

    /// Returns a clone whose HTTP transport uses the engine's own client
    /// rather than any configured Fetch backend, preserving caching and the
    /// Session's cookie jar (used by `light_browser` pages so handler
    /// `page.request` calls never route through `fetch.backend`, issue 1103).
    #[must_use]
    pub(crate) fn without_backend(&self) -> Self {
        if self.base.backend.is_none() && self.attempt.backend.is_none() {
            return self.clone();
        }
        let mut tier = self.clone();
        tier.base.backend = None;
        tier.attempt.backend = None;
        tier.reset_warc_tap_cache();
        tier
    }

    /// The Session's engine HTTP transport, bypassing any Fetch backend while
    /// keeping the Session's cookie jar, Response recording / cache, and
    /// `warc.content: all` capture: used by `page.request` inside a declared
    /// Effect (ADR 0106) and by site-level files (`robots.txt`,
    /// `/.well-known/tdmrep.json`, RSL licenses; ADRs 0086, 0105 and 0122).
    pub(crate) fn engine_transport(&self) -> Arc<dyn Transport> {
        self.resolve_transport(HopPurpose::SiteFile)
    }

    /// The tier Provenance names for a document this tier fetched under
    /// the tier choice `chosen` (ADR 0023): the tier that sent its hops,
    /// `browser_fetch` from inside the Session's browser and `http` on a
    /// transport of its own, whoever chose it; `chosen` itself where it
    /// names more than who sends, as `discovered_api` and `light_browser`
    /// do.
    #[must_use]
    pub fn sent_on(&self, chosen: FetchTier) -> FetchTier {
        match chosen {
            FetchTier::Http | FetchTier::BrowserFetch => {
                if let Some(browser_fetch) = &self.browser_fetch {
                    browser_fetch.transport.tier()
                } else if self.base.backend.is_some()
                    || self
                        .session
                        .network
                        .as_ref()
                        .is_some_and(|n| n.direct.is_some())
                {
                    FetchTier::Http
                } else {
                    self.base.site_transport.tier()
                }
            }
            other => other,
        }
    }

    /// Forgets the pool Session `session`, retired: its cookie jar, its
    /// local-source transport (once no open Session holds that source, #2369),
    /// its proxy and its own partition of the Response cache end with it (ADR
    /// 0046), the Run warned when it outlived its provider's sticky
    /// lifetime (#1640).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the partition undeleted, which the
    /// Run's discard deletes, or the warning unwritten; the jar, the local
    /// source and the proxy are forgotten before its first `.await`.
    pub async fn forget_session(&self, session: &SessionId) {
        self.config.jars.forget(session);
        self.config.sessions.forget(session);
        let proxy = self
            .config
            .proxies
            .as_ref()
            .and_then(|proxies| proxies.forget(session));
        if let Some(caching) = &self.config.caching {
            caching.forget(session).await;
        }
        if let Some(proxy) = proxy {
            proxy.warn_if_outlived().await;
        }
    }

    /// Whether this Run replays a Response recording (ADR 0105).
    pub fn replaying(&self) -> bool {
        self.browser_fetch.is_none()
            && self
                .config
                .caching
                .as_ref()
                .is_some_and(|caching| caching.replaying())
    }

    /// The address check of the tier's connections, which judges a crawl
    /// request's URL, and the addresses its name resolves to, before
    /// anything is sent for it (ADR 0017).
    pub fn address_check(&self) -> AddressCheck {
        self.session
            .network
            .as_ref()
            .and_then(|network| network.upstream.as_ref())
            .map_or(&self.config.addresses, |upstream| &upstream.addresses)
            .clone()
    }

    /// [`HttpTier::robots_txt`] as the navigation gate fetches robots.txt.
    pub fn robots_txt_fetch(&self) -> RobotsTxtFetch {
        let tier = self.clone();
        Arc::new(move |run, location| {
            let tier = tier.clone();
            Box::pin(async move { tier.robots_txt(&run, &location).await })
        })
    }

    /// Fetches the AI-use signal file at `url` for `run`, `TDMRep`'s
    /// well-known file or an RSL license, as [`HttpTier::robots_txt`]
    /// fetches robots.txt: its body, its first 500 KiB, when it answers
    /// `2xx`; `None` otherwise.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes the fetch's connection.
    pub async fn signal_file(&self, run: &RunIdentity, url: &Url) -> Option<Vec<u8>> {
        match self.robots_txt(run, url).await {
            Answer::Response { status, body } if (200..300).contains(&status) => Some(body),
            _ => None,
        }
    }

    /// Fetches the robots.txt at `location` for `run` (ADR 0086), following
    /// up to five redirects as RFC 9309 §2.3.1.2 asks: a `3xx` with a valid
    /// `Location` past them answers as itself, which is unavailable (no rules
    /// apply, recorded in the Run's Provenance); a `3xx` naming no valid
    /// `Location` or a failed fetch answers unreachable with its reason. Only
    /// its first 500 KiB are read and decoded, all RFC 9309 has a crawler
    /// parse, under the Run's limits (ADR 0067).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes the fetch's connection.
    pub async fn robots_txt(&self, run: &RunIdentity, location: &Url) -> Answer {
        let transport = self.engine_transport();
        let mut url = location.clone();
        let mut redirects = 0;
        loop {
            let fetched = match fetch_with(
                transport.as_ref(),
                &Hop::get(url.clone()),
                &self.config.bounds,
                &run.clock(),
                FetchOptions {
                    keep: Some(MAX_SIZE),
                    ..FetchOptions::default()
                },
            )
            .await
            {
                Ok(fetched) => fetched,
                Err(failure) => {
                    if failure.error().code() == goodfetch_protocol::run::RESPONSE_NOT_RECORDED.name
                    {
                        if run.is_strict_replay() {
                            return Answer::NotRecorded(Box::new(
                                goodfetch_engine::robots_txt::MissingRecorded::from_call_error(
                                    failure.error(),
                                ),
                            ));
                        }
                        // Under ordinary replay, a robots.txt the recording lacks is
                        // already listed as a miss and reads as no rules
                        // (ADR 0105).
                        return Answer::Response {
                            status: 404,
                            body: Vec::new(),
                        };
                    }
                    return Answer::from_fetch_error(failure.into_error());
                }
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
                Some(next) if redirects < ROBOTS_TXT_REDIRECTS => {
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
                    return Answer::Response {
                        status: fetched.status,
                        body: fetched.body.to_vec(),
                    };
                }
            }
        }
    }
}

#[cfg(test)]
mod test_helpers {
    use std::sync::Arc;

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::settings::Resolved;
    use goodfetch_engine::sync::StateOwner;

    use super::{
        AttemptDescriptor, BaseDescriptor, HttpTier, HttpTierConfig, SessionDescriptor,
        SessionTransports,
    };
    use crate::chain::Following;
    use crate::cookies::Jars;
    use crate::driver::{FetchBounds, Transport};
    use crate::redundant::Redundant;
    use crate::sync::{AtomicU64, Ordering};
    use crate::transports::{Reqwest, TransportConfig, TransportIdentity};

    impl SessionTransports {
        pub(in crate::tiers) fn kept_count(&self) -> usize {
            self.built.lock().transports.len()
        }
    }

    impl HttpTier {
        pub(in crate::tiers) fn with_config(
            resolved: &Resolved,
            cfg: TransportConfig,
            presents: Option<TransportIdentity>,
        ) -> (Self, FetchBounds) {
            let bounds = FetchBounds::of(resolved);
            let reqwest = Reqwest::new(cfg.clone())
                .expect("invariant: test loopback transport config is valid")
                .presenting(presents.clone());
            let addresses = reqwest.address_check();
            let bridge_upstream = reqwest.bridge_upstream();
            let base: Arc<dyn Transport> = Arc::new(reqwest);
            let tier_config = Arc::new(HttpTierConfig {
                egress: Arc::new(cfg.egress.clone()),
                addresses,
                bridge_upstream,
                bounds: bounds.clone(),
                redundant: Redundant::owned(resolved, StateOwner::new(|| {})),
                following: Following::of(resolved),
                sessions: SessionTransports::owned(
                    cfg,
                    presents,
                    None,
                    None,
                    None,
                    StateOwner::new(|| {}),
                ),
                jars: Jars::new(Clock::system()),
                proxies: None,
                caching: None,
                next_binding_id: AtomicU64::new(0),
                run_trace: None,
            });
            let tier = Self {
                config: tier_config,
                base: BaseDescriptor {
                    site_id: 0,
                    site_transport: base,
                    backend: None,
                },
                session: SessionDescriptor::default(),
                browser_fetch: None,
                attempt: AttemptDescriptor::default(),
            };
            (tier, bounds)
        }

        pub(in crate::tiers) fn with_test_transport(&mut self, transport: Arc<dyn Transport>) {
            self.base.site_id = self.config.next_binding_id.fetch_add(1, Ordering::Relaxed) + 1;
            self.base.site_transport = transport;
            self.reset_warc_tap_cache();
        }
    }
}

#[cfg(test)]
mod tests;
