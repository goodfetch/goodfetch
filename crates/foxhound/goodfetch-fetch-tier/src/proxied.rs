//! The HTTP tier's transports through a Run's proxy (#1640): a Run that
//! sets `proxy.server`, `proxy.provider` or `proxy.kind` sends every hop of
//! its own transport, a forced `http` tier's documents, robots.txt, the
//! AI-use signal files and sitemaps, through a proxy, as its browser
//! Sessions do. Each pool Session takes one proxy for its life, opened from
//! the same settings and Proxy-provider driver as a browser Session's on
//! its first hop and held until the Session retires; the Run's own reads,
//! the navigation gate's robots.txt and signal files, take one more. A hop
//! that `proxy.bypass` sends around the proxy goes on the Session's own
//! transport, and each hop through the proxy holds a Permit of the proxy's
//! limits until its body ends, given back as the proxy's refusal when the
//! proxy refused it, which lowers the proxy's ceiling (ADR 0053), as the
//! browser tier does. If the mandatory proxy Permit cannot be obtained
//! (store-open failure, permit-take failure, or cancellation), the hop is
//! **withheld unsent** with `run_state_unavailable` (or cancellation) before
//! touching the transport: it never falls back to `self.direct`, never lowers
//! the proxy's ceiling, and never backs off the site. A hop that was **sent**
//! and that the proxy answered or failed itself ends with the proxy's error,
//! `proxy_auth_failed` or `proxy_unavailable`, never the proxy's answer as the
//! site's. A proxy that did not open is opened again on the Session's next hop.
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::sync::{AtomicU64, Mutex, Ordering};

use bytes::Bytes;
use goodfetch_engine::request_signing::SignedHeaders;
use goodfetch_engine::settings::Resolved;
use goodfetch_page::{BrowserRun, TransportPermit, TransportProxy};
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::page::proxy::ProxyKind;
use tokio::sync::OnceCell;
use url::Url;

use crate::driver::{
    Body, CallFailure, Finishing, Hop, ObservationTime, Reuse, Sending, Sent, Transport,
    TransportFailure,
};
use crate::headers::Headers;
use crate::transports::{HyperTransport, LocalSource, TransportConfig, TransportIdentity};

/// The proxies of a Run's Sessions on its HTTP tier, by Session, each
/// opened on its Session's first hop; a retired Session's leaves with it.
pub(crate) struct SessionProxies {
    run: Arc<BrowserRun>,
    settings: Resolved,
    /// The Run's transport configuration, which each Session's proxied
    /// transport takes with its own local addresses and proxy.
    config: TransportConfig,
    /// The identity each presents: its Sessions' browser document request
    /// or `identified` user agent and signer.
    presents: Option<TransportIdentity>,
    /// The Run's own transport, sending directly: a Session's hops around
    /// the proxy go on it, unless the Session holds addresses of its own.
    direct: Arc<dyn Transport>,
    /// How many proxies opened, which orders them for a provider's servers.
    opened: AtomicU64,
    by_session: Mutex<BTreeMap<SessionId, Arc<Proxied>>>,
}

impl SessionProxies {
    /// The proxies of `run`'s Sessions under `settings`, its transports
    /// built from `config`, presenting `presents`, `direct` sending around
    /// the proxy.
    pub(crate) fn new(
        run: &Arc<BrowserRun>,
        settings: &Resolved,
        config: TransportConfig,
        presents: Option<TransportIdentity>,
        direct: Arc<dyn Transport>,
    ) -> Self {
        Self {
            run: Arc::clone(run),
            settings: settings.clone(),
            config,
            presents,
            direct,
            opened: AtomicU64::new(0),
            by_session: Mutex::owned(BTreeMap::new(), run.identity.owner().state_owner()),
        }
    }

    /// The transport of the Run's own reads, robots.txt and the AI-use
    /// signal files of its navigation gate, through a proxy of their own.
    pub(crate) fn of_run(&self) -> Arc<Proxied> {
        let sticky = SessionId(format!("{}.http", self.run.identity.id()));
        Arc::new(self.proxied(
            sticky,
            None,
            self.config.local.clone(),
            Arc::clone(&self.direct),
        ))
    }

    /// The transport of the pool Session `session`, at `proxy_kind` when
    /// the Session pool picked one, holding `local`, the Run's local
    /// addresses for `None`, and sending around the proxy on `direct`, the
    /// Run's own transport for `None`: the one it took on its first use,
    /// kept until it retires.
    pub(crate) fn of(
        &self,
        session: &SessionId,
        proxy_kind: Option<ProxyKind>,
        local: Option<LocalSource>,
        direct: Option<Arc<dyn Transport>>,
    ) -> Arc<Proxied> {
        let mut by_session = self.by_session.lock();
        Arc::clone(by_session.entry(session.clone()).or_insert_with(|| {
            // Named apart from the Session's browser's, `{run}.session-{n}`,
            // and from every other Run's.
            let sticky = SessionId(format!("{}.http.{}", self.run.identity.id(), session.0));
            let local = local.or_else(|| self.config.local.clone());
            let direct = direct.unwrap_or_else(|| Arc::clone(&self.direct));
            Arc::new(self.proxied(sticky, proxy_kind, local, direct))
        }))
    }

    /// The transport of the retired Session `session`, taken off the
    /// table, if it took one.
    pub(crate) fn forget(&self, session: &SessionId) -> Option<Arc<Proxied>> {
        self.by_session.lock().remove(session)
    }

    fn proxied(
        &self,
        sticky: SessionId,
        proxy_kind: Option<ProxyKind>,
        local: Option<LocalSource>,
        direct: Arc<dyn Transport>,
    ) -> Proxied {
        Proxied {
            run: Arc::clone(&self.run),
            settings: self.settings.clone(),
            sticky,
            proxy_kind,
            ordinal: self.opened.fetch_add(1, Ordering::Relaxed) + 1,
            config: TransportConfig {
                local,
                proxy: None,
                ..self.config.clone()
            },
            presents: self.presents.clone(),
            direct,
            opened: OnceCell::new(),
        }
    }
}

/// One Session's transport through its proxy, opened on its first hop.
pub(crate) struct Proxied {
    run: Arc<BrowserRun>,
    settings: Resolved,
    /// The name its proxy's sticky username takes.
    sticky: SessionId,
    /// The proxy kind the Session pool chose for it, if any.
    proxy_kind: Option<ProxyKind>,
    /// Its position among the Run's proxies, from 1.
    ordinal: u64,
    /// Its transport's configuration, without the proxy.
    config: TransportConfig,
    presents: Option<TransportIdentity>,
    /// Its transport around the proxy, for the hops `proxy.bypass` names.
    direct: Arc<dyn Transport>,
    /// Its proxy and the transport through it, once opened; none when the
    /// settings name no proxy after all.
    opened: OnceCell<Option<Opened>>,
}

/// A Session's proxy and the transport that sends through it.
struct Opened {
    proxy: TransportProxy,
    transport: HyperTransport,
}

/// How a Session's resolved proxy applies to a Fetch backend hop (ADRs 0033,
/// 0092 and 0104; spec #597 stories 7-205 and 7-207).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BackendProxy {
    /// The Session has no proxy or `proxy.bypass` excludes this URL.
    None,
    /// An unauthenticated proxy server URL safe to hand to a Fetch backend.
    Plain(String),
    /// A proxy whose route carries credentials (a password or username); the
    /// engine must send this hop itself instead of handing it to a Fetch backend.
    Credentialed,
}

impl BackendProxy {
    /// Classifies `route` for a Fetch backend hop: any proxy carrying
    /// `route.credentials` or URL userinfo must stay inside the engine
    /// (story 7-205); an unauthenticated proxy is forwarded by URL (story 7-207).
    pub(crate) fn from_route(route: &goodfetch_page::ProxyRoute) -> Self {
        if route.credentials.is_some() {
            return Self::Credentialed;
        }
        let Ok(parsed) = Url::parse(&route.url) else {
            return Self::None;
        };
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Self::Credentialed;
        }
        Self::Plain(parsed.to_string())
    }
}

/// A Fetch backend hop's proxy classification paired with its mandatory proxy
/// Permit whenever the hop leaves through an unauthenticated proxy.
pub(crate) enum BackendProxyPermit {
    /// The Session has no proxy or `proxy.bypass` excludes this URL.
    None,
    /// An unauthenticated proxy server URL paired with its mandatory Permit,
    /// held across the backend request, and whether `http:` requests are
    /// forwarded (rather than tunneled) through it.
    Plain {
        url: String,
        permit: TransportPermit,
        forwarded: bool,
    },
    /// A proxy whose route carries credentials; the engine sends the hop itself
    /// through its fallback transport (which takes its own Permit).
    Credentialed,
}

impl Proxied {
    /// Whether this Session's proxy has already finished opening.
    pub(crate) fn is_open(&self) -> bool {
        self.opened.initialized()
    }

    /// Opens the Session's proxy now if it has not opened yet, so a crawl
    /// can report waiting reason `session` while a replacement Session's
    /// proxy opens (spec #600; ADR 0102).
    pub(crate) async fn ensure_open(&self) -> Result<(), TransportFailure> {
        self.opened
            .get_or_try_init(|| self.open())
            .await
            .map(|_| ())
    }

    /// Opens the Session's proxy and the transport through it.
    async fn open(&self) -> Result<Option<Opened>, TransportFailure> {
        let opened = TransportProxy::open(
            &self.run,
            &self.settings,
            self.sticky.clone(),
            self.ordinal,
            self.proxy_kind,
        )
        .await
        .map_err(|error| TransportFailure::Proxy(CallFailure(error)))?;
        let Some(proxy) = opened else {
            return Ok(None);
        };
        let transport = HyperTransport::new(TransportConfig {
            proxy: Some(proxy.route()),
            ..self.config.clone()
        })
        .map_err(|error| {
            tracing::warn!(%error, "a Session's transport through its proxy could not be built");
            TransportFailure::Other
        })?
        .presenting(self.presents.clone())
        .with_resend_trace(goodfetch_engine::run_trace::RequestLog::new(
            &self.run.trace,
        ))
        .with_run_trace(self.run.trace.clone())
        .with_resend_charging(
            self.run.charging.clone(),
            self.proxy_kind.map(|kind| kind.as_str().to_owned()),
        );
        Ok(Some(Opened { proxy, transport }))
    }

    /// Classifies the Session's proxy for a Fetch backend hop to `url` and,
    /// when the hop will leave through an unauthenticated proxy, acquires its
    /// mandatory proxy Permit before returning [`BackendProxyPermit::Plain`]
    /// so no Fetch backend hop bypasses `politeness.proxy` or fails open
    /// (ADRs 0033, 0053, 0088, 0092 and 0104).
    pub(crate) async fn proxy_for_backend(
        &self,
        url: &Url,
    ) -> Result<BackendProxyPermit, TransportFailure> {
        let opened = self.opened.get_or_try_init(|| self.open()).await?;
        let Some(opened) = opened
            .as_ref()
            .filter(|opened| !opened.proxy.bypasses(url.as_str()))
        else {
            return Ok(BackendProxyPermit::None);
        };
        match BackendProxy::from_route(&opened.proxy.route()) {
            BackendProxy::None => Ok(BackendProxyPermit::None),
            BackendProxy::Credentialed => Ok(BackendProxyPermit::Credentialed),
            BackendProxy::Plain(proxy_url) => {
                let permit = opened
                    .proxy
                    .permit()
                    .await
                    .map_err(|error| TransportFailure::Proxy(CallFailure(error)))?;
                let forwarded = opened.proxy.forwarded(url.as_str());
                Ok(BackendProxyPermit::Plain {
                    url: proxy_url,
                    permit,
                    forwarded,
                })
            }
        }
    }

    /// Classifies a Fetch backend's response through a plain proxy and records
    /// a proxy refusal on `permit` when the proxy answered 429/502.
    pub(crate) async fn classify_backend_response(
        &self,
        url: &str,
        status: u16,
        headers: &Headers,
        permit: TransportPermit,
    ) -> Result<(), TransportFailure> {
        let Some(Some(opened)) = self.opened.get() else {
            return Ok(());
        };
        let proxy_status = headers.get("proxy-status");
        if let Some(error) = opened.proxy.answered(url, status, proxy_status) {
            if opened.proxy.refused_response(url, status, proxy_status) {
                permit.refused().await;
            }
            return Err(TransportFailure::Proxy(CallFailure(error)));
        }
        Ok(())
    }

    /// Warns the Run, once, when the Session outlived its provider's sticky
    /// lifetime, so its exit may have changed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the warning unwritten.
    pub(crate) async fn warn_if_outlived(&self) {
        if let Some(Some(opened)) = self.opened.get() {
            opened.proxy.warn_if_outlived(&self.run.warnings).await;
        }
    }
}

impl Transport for Proxied {
    fn send<'a>(&'a self, hop: &'a Hop, reuse: Reuse) -> Sending<'a, Sent> {
        Box::pin(async move {
            let opened = self.opened.get_or_try_init(|| self.open()).await?;
            let url = hop.url.as_str();
            let Some(opened) = opened.as_ref().filter(|opened| !opened.proxy.bypasses(url)) else {
                return self.direct.send(hop, reuse).await;
            };
            let permit = opened
                .proxy
                .permit()
                .await
                .map_err(|error| TransportFailure::Proxy(CallFailure(error)))?;
            match opened.transport.send(hop, reuse).await {
                Ok(sent) => {
                    let proxy_status = sent.headers.get("proxy-status");
                    if let Some(error) = opened.proxy.answered(url, sent.status, proxy_status) {
                        if opened
                            .proxy
                            .refused_response(url, sent.status, proxy_status)
                        {
                            permit.refused().await;
                        }
                        return Err(TransportFailure::Proxy(CallFailure(error)));
                    }
                    let body = Box::new(Holding {
                        body: sent.body,
                        permit: Some(permit),
                    });
                    let forwarded = opened.proxy.forwarded(url);
                    Ok(Sent {
                        body,
                        forwarded,
                        ..sent
                    })
                }
                Err(failure) => {
                    let network_error = failure.network_error();
                    if opened.proxy.refused_failure(url, network_error) {
                        permit.refused().await;
                    }
                    Err(opened
                        .proxy
                        .failure(url, network_error)
                        .map_or(failure, |error| TransportFailure::Proxy(CallFailure(error))))
                }
            }
        })
    }

    fn presents(&self, url: &Url) -> Headers {
        // Its transport through the proxy presents what the direct one
        // does: its Sessions' browser's document request or declared identity.
        self.direct.presents(url)
    }

    fn sign(&self, url: &Url) -> Option<SignedHeaders> {
        self.direct.sign(url)
    }

    fn resend_trace(&self) -> Option<&goodfetch_engine::run_trace::RequestLog> {
        self.direct.resend_trace()
    }

    fn run_trace(&self) -> Option<&goodfetch_engine::run_trace::RunTrace> {
        self.direct.run_trace()
    }

    fn resend_charging(
        &self,
        url: &Url,
    ) -> Option<(&goodfetch_engine::ledger::RunCharging, Option<&str>)> {
        let opened = self.opened.get()?.as_ref()?;
        if opened.proxy.bypasses(url.as_str()) {
            return None;
        }
        opened.transport.resend_charging(url)
    }
}

/// A body through the proxy, holding its hop's Permit until it ends.
struct Holding {
    body: Box<dyn Body>,
    permit: Option<TransportPermit>,
}

impl Body for Holding {
    fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
        Box::pin(async move {
            let chunk = self.body.chunk().await;
            if !matches!(chunk, Ok(Some(_))) {
                self.permit = None;
            }
            chunk
        })
    }

    fn finish(&mut self) -> Finishing<'_> {
        self.body.finish()
    }

    fn truncated(&mut self) -> Finishing<'_> {
        self.body.truncated()
    }

    fn abort(&mut self) -> Finishing<'_> {
        self.permit = None;
        self.body.abort()
    }

    fn protocol(&self) -> Option<&'static str> {
        self.body.protocol()
    }

    fn observation_time(&self) -> ObservationTime {
        self.body.observation_time()
    }
}

#[cfg(test)]
mod tests;
