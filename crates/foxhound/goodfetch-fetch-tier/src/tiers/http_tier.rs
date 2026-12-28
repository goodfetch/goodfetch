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
use std::sync::Arc;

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
use crate::sync::Mutex;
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
    /// The cookie jars and cached per-Session [`WithJar`] wrappers of the
    /// Run's Sessions that send their HTTP themselves, which every clone
    /// shares.
    jars: Jars,
    /// The proxies of the Run's Sessions, when it sets one, which every
    /// clone shares (#1640).
    proxies: Option<SessionProxies>,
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

/// The HTTP tier of one Run: its transport, whose connections its hops
/// share, and the engine's timeouts its fetches wait under.
#[derive(Clone)]
pub struct HttpTier {
    /// Immutable run-level configuration and shared Run registries.
    config: Arc<HttpTierConfig>,
    /// reqwest, or browser-fetch in a Session that may move to the browser,
    /// answering from `caching` first.
    transport: Arc<dyn Transport>,
    /// `transport` without `caching`, which a pool Session's own caching
    /// is put over.
    uncached: Arc<dyn Transport>,
    /// The engine's own fallback HTTP transport (reqwest, `SessionProxies`, or
    /// the test seam), passed to `configured_backend` and `of_session`'s
    /// `backend.for_session` when no proxy or per-session local transport is
    /// bound.
    site_transport: Arc<dyn Transport>,
    /// The Run's configured Fetch backend transport (`fetch.backend`), when
    /// set (spec #597; ADRs 0033 and 0104).
    backend: Option<Arc<FetchBackendTransport>>,
    /// Session-specific `AddressCheck` and `BridgeUpstream` when
    /// [`HttpTier::of_session`] bound a Session-owned [`LocalSource`]; `None`
    /// uses `config`'s defaults with zero per-clone overhead.
    session_upstream: Option<Arc<SessionUpstream>>,
    /// The proxied transport of the specific Session [`HttpTier::of_session`]
    /// bound this tier to, when the Run uses a proxy (spec #600).
    session_proxy: Option<Arc<crate::proxied::Proxied>>,
    /// What its transports answer from before they send, unless the Run
    /// only sends (ADR 0046).
    caching: Option<Arc<Caching>>,
    /// The Session's cookie jar when [`HttpTier::keeping_cookies_of`] wrapped
    /// the transport, kept so [`HttpTier::deferred_transport`] and other
    /// transport-rebuilding methods preserve it.
    jar: Option<Arc<crate::cookies::Jar>>,
    /// Per-attempt WARC capture tap when `warc.enabled` is true (ADRs 0105
    /// and 0122; spec #582).
    warc: Option<crate::warc::WarcCapture>,
    /// Session-specific `Accept-Language` header set by [`HttpTier::of_session`]
    /// so transport-rebuilding paths (`with_attempt`, `without_backend`,
    /// `engine_transport`, `secret_uncached_with_jar`) preserve [`WithLocale`].
    accept_language: Option<Arc<str>>,
    /// Whether this tier sends through a Borrowed browser that other code may
    /// read (`RunningBrowser` or non-exclusive `CdpUrl`, ADR 0092).
    other_code_may_read: bool,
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

/// Wraps `transport` with `warc`'s tap when `warc.content` is `all` (so
/// non-document HTTP requests such as `robots.txt` and `page.request` are
/// captured in addition to documents and redirect hops).
fn wrap_warc_if_all(
    warc: Option<&crate::warc::WarcCapture>,
    transport: Arc<dyn Transport>,
) -> Arc<dyn Transport> {
    match warc {
        Some(capture)
            if capture.content == goodfetch_protocol::foxhound::warc::WarcContent::All =>
        {
            crate::warc::wrap(capture.clone(), transport)
        }
        _ => transport,
    }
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
        let uncached: Arc<dyn Transport> = match &backend {
            Some(backend) => Arc::clone(backend) as Arc<dyn Transport>,
            None => Arc::clone(&site_transport),
        };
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
            run_trace: Some(run.trace.clone()),
        });
        Ok(Self {
            config: tier_config,
            transport: answering(caching.as_ref(), &uncached),
            uncached,
            site_transport,
            backend,
            session_upstream: None,
            session_proxy: None,
            caching,
            jar: None,
            warc: None,
            accept_language: None,
            other_code_may_read: false,
        })
    }

    /// Returns a clone whose transport sends through browser-fetch from inside
    /// `pooled`'s browser context (ADR 0020).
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
        });
        // The browser decodes what it fetches, which the Response cache
        // never stores, so it answers none of its hops.
        Self {
            config: Arc::clone(&self.config),
            uncached: Arc::clone(&transport),
            transport: wrap_warc_if_all(self.warc.as_ref(), transport),
            site_transport: Arc::clone(&self.site_transport),
            backend: None,
            session_upstream: self.session_upstream.clone(),
            session_proxy: self.session_proxy.clone(),
            caching: None,
            jar: None,
            warc: self.warc.clone(),
            accept_language: None,
            other_code_may_read,
        }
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
            other_code_may_read: self.other_code_may_read,
            tls_exception,
        }
    }

    /// Whether a Fetch backend is configured on this tier.
    pub fn has_backend(&self) -> bool {
        self.backend.is_some()
    }

    /// The upstream connection policy the light-browser bridge uses for this
    /// tier's Session.
    pub(super) fn bridge_upstream(&self) -> BridgeUpstream {
        self.session_upstream
            .as_ref()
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

    fn with_session_cookies(&self, transport: Arc<dyn Transport>) -> Arc<dyn Transport> {
        match &self.jar {
            Some(jar) => Arc::new(WithJar {
                transport,
                jar: Arc::clone(jar),
            }),
            None => transport,
        }
    }

    /// Wraps `transport` with this Session's [`WithLocale`] override when one
    /// was set by [`Self::of_session`].
    fn with_locale(&self, transport: Arc<dyn Transport>) -> Arc<dyn Transport> {
        match &self.accept_language {
            Some(accept_language) => Arc::new(WithLocale {
                transport,
                accept_language: Arc::clone(accept_language),
            }),
            None => transport,
        }
    }

    // Documents are captured in both WARC modes. Their caller decides whether
    // the underlying transport bypasses the cache or defers stores.
    fn document_transport(&self, transport: Arc<dyn Transport>) -> Arc<dyn Transport> {
        let with_cookies = self.with_session_cookies(transport);
        match &self.warc {
            Some(capture) => crate::warc::wrap(capture.clone(), with_cookies),
            None => with_cookies,
        }
    }

    fn ordinary_transport(
        &self,
        uncached: &Arc<dyn Transport>,
        warc: Option<&crate::warc::WarcCapture>,
    ) -> Arc<dyn Transport> {
        let cached = answering(self.caching.as_ref(), uncached);
        wrap_warc_if_all(warc, self.with_session_cookies(cached))
    }

    fn with_base_transport(
        &self,
        uncached: Arc<dyn Transport>,
        backend: Option<Arc<FetchBackendTransport>>,
        session_upstream: Option<Arc<SessionUpstream>>,
        session_proxy: Option<Arc<crate::proxied::Proxied>>,
    ) -> Self {
        Self {
            config: Arc::clone(&self.config),
            transport: self.ordinary_transport(&uncached, self.warc.as_ref()),
            uncached,
            site_transport: Arc::clone(&self.site_transport),
            backend,
            session_upstream,
            session_proxy,
            caching: self.caching.clone(),
            jar: self.jar.clone(),
            warc: self.warc.clone(),
            accept_language: self.accept_language.clone(),
            other_code_may_read: self.other_code_may_read,
        }
    }

    /// Builds the engine's uncached transport with Session locale for
    /// Secret-bearing hops so plaintext Secrets never enter a Fetch backend
    /// or Response cache while preserving Session `Accept-Language`
    /// (ADRs 0021, 0033 and 0092).
    fn secret_uncached(&self) -> Arc<dyn Transport> {
        match &self.backend {
            Some(backend) => self.with_locale(backend.fallback()),
            None => Arc::clone(&self.uncached),
        }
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
        if self.replaying() {
            return Arc::clone(serve_transport);
        }
        self.document_transport(self.secret_uncached())
    }

    /// Sends one hop on this tier's active transport under its bounds.
    pub(in crate::tiers) async fn fetch_hop(
        &self,
        hop: &Hop,
        clock: &Clock,
    ) -> Result<Fetched, FetchFailure> {
        fetch(self.transport.as_ref(), hop, &self.config.bounds, clock).await
    }

    /// Only deferred stores and caller-owned validators need a chain's own
    /// cache wrapper. Ordinary source reads reuse the Session's transport.
    fn cache_for_chain(
        &self,
        following: &Following,
        deferred: Option<&cached::DeferredStores>,
    ) -> Option<Arc<dyn Transport>> {
        let caching = self.caching.as_ref()?;
        if deferred.is_none() && !following.conditional_revisit {
            return None;
        }
        Some(cached::for_chain(
            caching,
            Arc::clone(&self.uncached),
            deferred.cloned(),
            following.conditional_revisit,
        ))
    }

    pub(super) async fn fetch_source_hop(
        &self,
        hop: &Hop,
        clock: &Clock,
        following: &Following,
    ) -> Result<Fetched, FetchFailure> {
        let Some(transport) = self.cache_for_chain(following, None) else {
            return self.fetch_hop(hop, clock).await;
        };
        let transport = wrap_warc_if_all(self.warc.as_ref(), self.with_session_cookies(transport));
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
            PageRequestTransport::Standard => Arc::clone(&self.transport),
            PageRequestTransport::BypassBackend => self.engine_transport(),
            PageRequestTransport::Secret => self.secret_page_request_transport(),
        };
        fetch(transport.as_ref(), hop, &self.config.bounds, clock).await
    }

    /// Builds the transport for a secret-bearing `page.request` hop: replays
    /// through [`Self::engine_transport`] when replaying, otherwise uses the
    /// engine's uncached transport with Session locale, cookies and optional
    /// `warc.content: all` tap so plaintext Secrets never enter a Fetch
    /// backend or Response cache (ADRs 0033 and 0092).
    pub(in crate::tiers) fn secret_page_request_transport(&self) -> Arc<dyn Transport> {
        if self.replaying() {
            return self.engine_transport();
        }
        wrap_warc_if_all(
            self.warc.as_ref(),
            self.with_session_cookies(self.secret_uncached()),
        )
    }
    /// The tier as the pool Session `session`, holding the local addresses
    /// `local` and resolved `browser.locale` `locale`, sends on it: its
    /// connections and DNS queries leave from `local` (ADR 0044), from the
    /// Run's for `None`; when the Run sets a proxy, its hops go through the
    /// proxy the Session took on its first hop, which it holds until it
    /// retires (#1640); and on a `standard` Session, a Session-specific
    /// `locale` overrides the Run's presented `Accept-Language` on its
    /// documents, redirect hops and robots.txt reads (ADR 0021; issue 2533).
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
        let (own, direct, session_upstream) =
            match self.config.sessions.for_session(session, local)? {
                Some((local, transport, upstream)) => (
                    Some(local),
                    Some(transport as Arc<dyn Transport>),
                    Some(upstream),
                ),
                None => (None, None, self.session_upstream.clone()),
            };
        let (mut uncached, session_proxy, backend, mut rebuilt) = if let Some(backend) =
            &self.backend
        {
            let session_proxy = self
                .config
                .proxies
                .as_ref()
                .map(|proxies| proxies.of(session, proxy_kind, own.cloned(), direct.clone()));
            let fallback: Arc<dyn Transport> = match (&session_proxy, direct) {
                (Some(proxy), _) => Arc::clone(proxy) as Arc<dyn Transport>,
                (None, Some(direct)) => direct,
                (None, None) => Arc::clone(&self.site_transport),
            };
            let addresses = session_upstream
                .as_ref()
                .map_or(&self.config.addresses, |upstream| &upstream.addresses);
            let bound =
                Arc::new(backend.for_session(addresses.clone(), session_proxy.clone(), fallback));
            let uncached: Arc<dyn Transport> = Arc::clone(&bound) as Arc<dyn Transport>;
            (uncached, session_proxy, Some(bound), true)
        } else {
            match (&self.config.proxies, direct) {
                (Some(proxies), direct) => {
                    let bound = proxies.of(session, proxy_kind, own.cloned(), direct);
                    let session_proxy = Arc::clone(&bound);
                    (bound as Arc<dyn Transport>, Some(session_proxy), None, true)
                }
                (None, Some(direct)) => (direct, None, None, true),
                (None, None) => (Arc::clone(&self.uncached), None, None, false),
            }
        };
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
        if let Some(accept_language) = &accept_language {
            uncached = Arc::new(WithLocale {
                transport: uncached,
                accept_language: Arc::clone(accept_language),
            });
            rebuilt = true;
        }
        if !rebuilt {
            // The Run's own transport, already answering from its source.
            return Ok(self.clone());
        }
        let mut tier = self.with_base_transport(uncached, backend, session_upstream, session_proxy);
        if let Some(accept_language) = accept_language {
            tier.accept_language = Some(accept_language);
        }
        Ok(tier)
    }

    /// Whether this Session's proxy has not finished opening yet (spec #600;
    /// ADR 0102).
    #[must_use]
    pub fn needs_session_open(&self) -> bool {
        self.session_proxy
            .as_ref()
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
    pub async fn open_session(&self) -> Result<(), CallError> {
        let Some(proxy) = &self.session_proxy else {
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
        let session_jar =
            self.config
                .jars
                .with_jar(session, &self.uncached, self.caching.as_ref(), answering);
        HttpTier {
            config: Arc::clone(&self.config),
            transport: wrap_warc_if_all(self.warc.as_ref(), session_jar.transport),
            uncached: Arc::clone(&self.uncached),
            site_transport: Arc::clone(&self.site_transport),
            backend: self.backend.clone(),
            session_upstream: self.session_upstream.clone(),
            session_proxy: self.session_proxy.clone(),
            caching: session_jar.caching,
            jar: Some(session_jar.jar),
            warc: self.warc.clone(),
            accept_language: self.accept_language.clone(),
            other_code_may_read: self.other_code_may_read,
        }
    }

    /// Attaches a per-attempt WARC capture tap to this tier (ADRs 0105 and
    /// 0122; spec #582). Document fetches and their redirect hops are always
    /// captured; non-document HTTP fetches (`robots.txt`, `page.request`) are
    /// captured when `capture.content` is `all`.
    #[must_use]
    pub fn with_warc_capture(&self, capture: crate::warc::WarcCapture) -> HttpTier {
        let transport = match &self.warc {
            Some(existing)
                if existing.content == goodfetch_protocol::foxhound::warc::WarcContent::All =>
            {
                self.ordinary_transport(&self.uncached, Some(&capture))
            }
            _ => wrap_warc_if_all(Some(&capture), Arc::clone(&self.transport)),
        };
        HttpTier {
            config: Arc::clone(&self.config),
            transport,
            uncached: Arc::clone(&self.uncached),
            site_transport: Arc::clone(&self.site_transport),
            backend: self.backend.clone(),
            session_upstream: self.session_upstream.clone(),
            session_proxy: self.session_proxy.clone(),
            caching: self.caching.clone(),
            jar: self.jar.clone(),
            warc: Some(capture),
            accept_language: self.accept_language.clone(),
            other_code_may_read: self.other_code_may_read,
        }
    }

    /// A transport for one served document fetch whose cache stores wait in
    /// the returned [`cached::DeferredStores`] until Block classification and
    /// Page check pass (ADRs 0006 and 0046, issue 795).
    pub(super) fn deferred_transport(
        &self,
        following: &Following,
    ) -> (Arc<dyn Transport>, cached::DeferredStores) {
        let deferred = cached::DeferredStores::default();
        let transport = match self.cache_for_chain(following, Some(&deferred)) {
            Some(cached) => self.document_transport(cached),
            None => match &self.warc {
                Some(capture)
                    if capture.content == goodfetch_protocol::foxhound::warc::WarcContent::All =>
                {
                    Arc::clone(&self.transport)
                }
                Some(capture) => crate::warc::wrap(capture.clone(), Arc::clone(&self.transport)),
                None => Arc::clone(&self.transport),
            },
        };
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
        let Some(backend) = &self.backend else {
            return self.clone();
        };
        let bound = Arc::new(backend.for_attempt(lease, label_settings));
        let uncached = self.with_locale(Arc::clone(&bound) as Arc<dyn Transport>);
        self.with_base_transport(
            uncached,
            Some(bound),
            self.session_upstream.clone(),
            self.session_proxy.clone(),
        )
    }

    /// Returns a clone whose HTTP transport uses the engine's own client
    /// rather than any configured Fetch backend, preserving caching and the
    /// Session's cookie jar (used by `light_browser` pages so handler
    /// `page.request` calls never route through `fetch.backend`, issue 1103).
    #[must_use]
    pub(crate) fn without_backend(&self) -> Self {
        let Some(backend) = &self.backend else {
            return self.clone();
        };
        self.with_base_transport(
            self.with_locale(backend.fallback()),
            None,
            self.session_upstream.clone(),
            self.session_proxy.clone(),
        )
    }

    /// The Session's engine HTTP transport, bypassing any Fetch backend while
    /// keeping the Session's cookie jar, Response recording / cache, and
    /// `warc.content: all` capture: used by `page.request` inside a declared
    /// Effect (ADR 0106) and by site-level files (`robots.txt`,
    /// `/.well-known/tdmrep.json`, RSL licenses; ADRs 0086, 0105 and 0122).
    pub(crate) fn engine_transport(&self) -> Arc<dyn Transport> {
        let Some(backend) = &self.backend else {
            return Arc::clone(&self.transport);
        };
        self.ordinary_transport(&self.with_locale(backend.fallback()), self.warc.as_ref())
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
            FetchTier::Http | FetchTier::BrowserFetch => self.transport.tier(),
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
        if let Some(caching) = &self.caching {
            caching.forget(session).await;
        }
        if let Some(proxy) = proxy {
            proxy.warn_if_outlived().await;
        }
    }

    /// Whether this Run replays a Response recording (ADR 0105).
    pub fn replaying(&self) -> bool {
        self.caching
            .as_ref()
            .is_some_and(|caching| caching.replaying())
    }

    /// The address check of the tier's connections, which judges a crawl
    /// request's URL, and the addresses its name resolves to, before
    /// anything is sent for it (ADR 0017).
    pub fn address_check(&self) -> AddressCheck {
        self.session_upstream
            .as_ref()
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

    use super::{HttpTier, HttpTierConfig, SessionTransports};
    use crate::chain::Following;
    use crate::cookies::Jars;
    use crate::driver::{FetchBounds, Transport};
    use crate::redundant::Redundant;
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
                run_trace: None,
            });
            let tier = Self {
                config: tier_config,
                transport: Arc::clone(&base),
                uncached: Arc::clone(&base),
                site_transport: base,
                backend: None,
                session_upstream: None,
                session_proxy: None,
                caching: None,
                jar: None,
                warc: None,
                accept_language: None,
                other_code_may_read: false,
            };
            (tier, bounds)
        }

        pub(in crate::tiers) fn with_test_transport(&mut self, transport: Arc<dyn Transport>) {
            self.transport = Arc::clone(&transport);
            self.uncached = Arc::clone(&transport);
            self.site_transport = transport;
        }
    }
}
