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
    Body, CallFailure, Finishing, Hop, Reuse, Sending, Sent, Transport, TransportFailure,
};
use crate::headers::Headers;
use crate::transports::{LocalSource, Reqwest, TransportConfig, TransportIdentity};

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
    transport: Reqwest,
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
        let transport = Reqwest::new(TransportConfig {
            proxy: Some(proxy.route()),
            ..self.config.clone()
        })
        .map_err(|error| {
            tracing::warn!(%error, "a Session's transport through its proxy could not be built");
            TransportFailure::Other
        })?
        .presenting(self.presents.clone());
        Ok(Some(Opened { proxy, transport }))
    }

    /// Classifies the Session's proxy for a Fetch backend hop to `url`:
    /// [`BackendProxy::None`] when unproxied or bypassed,
    /// [`BackendProxy::Plain`] with the unauthenticated proxy URL, or
    /// [`BackendProxy::Credentialed`] when the proxy route carries a password
    /// or username so the engine sends the hop itself (ADRs 0033, 0092 and
    /// 0104; spec #597 stories 7-205 and 7-207).
    pub(crate) async fn proxy_for_backend(
        &self,
        url: &Url,
    ) -> Result<BackendProxy, TransportFailure> {
        let opened = self.opened.get_or_try_init(|| self.open()).await?;
        let Some(opened) = opened
            .as_ref()
            .filter(|opened| !opened.proxy.bypasses(url.as_str()))
        else {
            return Ok(BackendProxy::None);
        };
        Ok(BackendProxy::from_route(&opened.proxy.route()))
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
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "tests use deterministic Clock/Entropy and loopback listeners on Tokio runtime"
)]
#[expect(
    clippy::disallowed_types,
    reason = "test servers record request counts across short non-awaiting locks"
)]
mod tests {
    use std::collections::BTreeMap;
    use std::net::SocketAddr;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::deadline::Deadline;
    use goodfetch_engine::dns::{HostMapping, ResolverSource};
    use goodfetch_engine::egress::Policy;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::happy_eyeballs::Delays;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::politeness::{
        PolitenessOptions, RunPoliteness, RunPolitenessParts, SharedPoliteness,
        SharedPolitenessParts,
    };
    use goodfetch_engine::response_limits::Limits;
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::runs::RunParts;
    use goodfetch_engine::settings::{Layers, Resolved, Values, resolve};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_engine::tls::{CertificateExceptions, Trust};
    use goodfetch_engine::transport::{self, ConnectionReader, ConnectionWriter, Network};
    use goodfetch_engine::{
        CallContext, Channel, Composition, Contribution, Dependencies, Engine, EngineContext,
        Handler, Identity,
    };
    use goodfetch_frontier::backoff_classes::{Class, class};
    use goodfetch_page::BrowserRun;
    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
    };
    use goodfetch_protocol::connection::{CALL_CANCELLED, ProductVersion};
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;
    use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_FIRST_BYTE, TIMEOUT_NAVIGATION};
    use goodfetch_test_support::{CrashVfs, IoFault, TestEnv};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::{Notify, oneshot};
    use tokio::task::JoinHandle;
    use url::Url;

    use super::SessionProxies;
    use crate::driver::{FetchBounds, Hop, Reuse, Sending, Sent, Transport, fetch};
    use crate::headers::Headers;
    use crate::transports::{Reqwest, TransportConfig};

    const CAPTURE_RUN: Operation = Operation {
        name: "test.capture_proxied_run",
        description: "Captures RunParts and EngineContext for proxied transport tests.",
        class: OperationClass::Read,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
    };

    /// Wraps a direct transport and counts every hop sent through `self.direct`.
    struct CountingDirect {
        inner: Reqwest,
        calls: AtomicUsize,
        urls: std::sync::Mutex<Vec<String>>,
    }

    impl CountingDirect {
        fn new(config: TransportConfig) -> Arc<Self> {
            Arc::new(Self {
                inner: Reqwest::new(config).expect("valid direct reqwest transport"),
                calls: AtomicUsize::new(0),
                urls: std::sync::Mutex::new(Vec::new()),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn urls(&self) -> Vec<String> {
            self.urls.lock().unwrap().clone()
        }
    }

    impl Transport for CountingDirect {
        fn send<'a>(&'a self, hop: &'a Hop, reuse: Reuse) -> Sending<'a, Sent> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.urls.lock().unwrap().push(hop.url.to_string());
            self.inner.send(hop, reuse)
        }

        fn presents(&self, url: &Url) -> Headers {
            self.inner.presents(url)
        }
    }

    type OriginHook = Arc<dyn Fn(&str) + Send + Sync>;

    /// Controlled loopback origin recording every received HTTP path, serving
    /// optional redirects and an optional barrier for concurrency tests.
    struct TestOrigin {
        addr: SocketAddr,
        paths: Arc<std::sync::Mutex<Vec<String>>>,
        slow_entered: Arc<Notify>,
        slow_release: Arc<Notify>,
        task: JoinHandle<()>,
    }

    impl TestOrigin {
        async fn start(redirect_to_proxied_target: bool, on_request: Option<OriginHook>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let redirect_location = redirect_to_proxied_target
                .then(|| format!("http://proxied.test:{}/target", addr.port()));
            let paths = Arc::new(std::sync::Mutex::new(Vec::new()));
            let slow_entered = Arc::new(Notify::new());
            let slow_release = Arc::new(Notify::new());

            let paths_c = Arc::clone(&paths);
            let slow_entered_c = Arc::clone(&slow_entered);
            let slow_release_c = Arc::clone(&slow_release);
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let paths = Arc::clone(&paths_c);
                    let redirect_location = redirect_location.clone();
                    let on_request = on_request.clone();
                    let slow_entered = Arc::clone(&slow_entered_c);
                    let slow_release = Arc::clone(&slow_release_c);
                    tokio::spawn(async move {
                        let Some(head) = read_http_head(&mut stream).await else {
                            return;
                        };
                        let path = head
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/")
                            .to_owned();
                        paths.lock().unwrap().push(path.clone());
                        if let Some(hook) = &on_request {
                            hook(&path);
                        }
                        if path == "/slow" {
                            slow_entered.notify_one();
                            slow_release.notified().await;
                        }
                        let response = if path == "/redirect"
                            && let Some(location) = &redirect_location
                        {
                            format!(
                                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            )
                        } else {
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                                .to_owned()
                        };
                        let _ = stream.write_all(response.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });
            Self {
                addr,
                paths,
                slow_entered,
                slow_release,
                task,
            }
        }

        fn paths(&self) -> Vec<String> {
            self.paths.lock().unwrap().clone()
        }
    }

    impl Drop for TestOrigin {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    /// Controlled loopback HTTP forward proxy counting hits, active
    /// concurrency, and peak concurrency while forwarding plain HTTP requests
    /// to `origin_addr`.
    struct TestProxy {
        addr: SocketAddr,
        hits: Arc<AtomicUsize>,
        max_in_flight: Arc<AtomicUsize>,
        targets: Arc<std::sync::Mutex<Vec<String>>>,
        task: JoinHandle<()>,
    }

    impl TestProxy {
        async fn start(origin_addr: SocketAddr) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let hits = Arc::new(AtomicUsize::new(0));
            let in_flight = Arc::new(AtomicUsize::new(0));
            let max_in_flight = Arc::new(AtomicUsize::new(0));
            let targets = Arc::new(std::sync::Mutex::new(Vec::new()));

            let hits_c = Arc::clone(&hits);
            let in_flight_c = Arc::clone(&in_flight);
            let max_c = Arc::clone(&max_in_flight);
            let targets_c = Arc::clone(&targets);
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut client, _)) = listener.accept().await else {
                        break;
                    };
                    let hits = Arc::clone(&hits_c);
                    let in_flight = Arc::clone(&in_flight_c);
                    let max_in_flight = Arc::clone(&max_c);
                    let targets = Arc::clone(&targets_c);
                    tokio::spawn(async move {
                        let Some(head) = read_http_head(&mut client).await else {
                            return;
                        };
                        hits.fetch_add(1, Ordering::SeqCst);
                        let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        max_in_flight.fetch_max(current, Ordering::SeqCst);

                        let mut lines = head.lines();
                        let first = lines.next().unwrap_or_default();
                        let mut parts = first.split_whitespace();
                        let method = parts.next().unwrap_or("GET");
                        let raw_target = parts.next().unwrap_or("/");
                        targets.lock().unwrap().push(raw_target.to_owned());
                        let path = Url::parse(raw_target).map_or_else(
                            |_| raw_target.to_owned(),
                            |u| {
                                if let Some(q) = u.query() {
                                    format!("{}?{q}", u.path())
                                } else {
                                    u.path().to_owned()
                                }
                            },
                        );

                        if let Ok(mut upstream) = TcpStream::connect(origin_addr).await {
                            let mut forwarded = format!("{method} {path} HTTP/1.1\r\n");
                            for line in lines {
                                if line.is_empty() {
                                    break;
                                }
                                if !line.to_ascii_lowercase().starts_with("proxy-connection:") {
                                    forwarded.push_str(line);
                                    forwarded.push_str("\r\n");
                                }
                            }
                            forwarded.push_str("Connection: close\r\n\r\n");
                            if upstream.write_all(forwarded.as_bytes()).await.is_ok() {
                                let mut buf = Vec::new();
                                let _ = upstream.read_to_end(&mut buf).await;
                                let _ = client.write_all(&buf).await;
                                let _ = client.shutdown().await;
                            }
                        }
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                    });
                }
            });
            Self {
                addr,
                hits,
                max_in_flight,
                targets,
                task,
            }
        }

        fn hits(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }

        fn max_in_flight(&self) -> usize {
            self.max_in_flight.load(Ordering::SeqCst)
        }

        fn targets(&self) -> Vec<String> {
            self.targets.lock().unwrap().clone()
        }
    }

    impl Drop for TestProxy {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn read_http_head(stream: &mut TcpStream) -> Option<String> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 2048];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Some(String::from_utf8_lossy(&buf).into_owned())
    }

    struct LiveTestRun {
        parts: RunParts,
        engine: EngineContext,
        env: TestEnv,
        writer: ConnectionWriter,
        lines: tokio::io::Lines<BufReader<ConnectionReader>>,
        server: JoinHandle<()>,
    }

    impl LiveTestRun {
        async fn start() -> Self {
            let env = TestEnv::new();
            let (tx, rx) = oneshot::channel();
            let slot = Arc::new(std::sync::Mutex::new(Some(tx)));
            let slot_handler = Arc::clone(&slot);
            let identity = Identity {
                product: Product::Foxhound,
                product_version: ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap(),
                channel: Channel::CratesIo,
            };
            let composition = Composition::default()
                .with(goodfetch_engine::contribution())
                .with(Contribution::new("test").with_handler(Handler::new(
                    &CAPTURE_RUN,
                    move |_params: Value, context: CallContext| {
                        let slot = Arc::clone(&slot_handler);
                        async move {
                            let run_id = goodfetch_protocol::run::RunId::parse("proxied-test")
                                .expect("valid run id");
                            let parts = context
                                .runs()
                                .live(run_id)
                                .await
                                .expect("started test run exists");
                            if let Some(sender) = slot.lock().unwrap().take() {
                                let _ = sender.send((parts, context.engine().clone()));
                            }
                            Ok(json!({}))
                        }
                    },
                )));
            let engine = Engine::new(identity, &composition).unwrap();
            let deps = Dependencies {
                environment: BTreeMap::new(),
                keychain: goodfetch_engine::secrets::Keychain::absent(),
                home: Home::new(env.home().to_path_buf()),
                clock: Clock::system(),
                entropy: Entropy::seeded(1),
                blocking: BlockingPolicy::Inline,
                run_state_location: RunStateLocation::PerMajor,
                run_state: RunStateOptions::default(),
                politeness: PolitenessOptions::default(),
            };
            let (network, dialer) = transport::in_memory();
            let server = tokio::spawn(async move {
                engine
                    .run_attached(Network::InMemory(network), deps)
                    .await
                    .unwrap();
            });
            let (reader, mut writer) = dialer.connect().await.unwrap().split();
            let mut lines = BufReader::new(reader).lines();
            send_rpc(
                &mut writer,
                &mut lines,
                &json!({
                    "jsonrpc": "2.0", "id": 1, "method": "hello",
                    "params": {
                        "protocol_version": "0.1", "surface": "rust",
                        "needs": "foxhound", "product_version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            )
            .await;
            send_rpc(
                &mut writer,
                &mut lines,
                &json!({
                    "jsonrpc": "2.0", "id": 2, "method": "run.start",
                    "params": { "run_id": "proxied-test" }
                }),
            )
            .await;
            send_rpc(
                &mut writer,
                &mut lines,
                &json!({
                    "jsonrpc": "2.0", "id": 3, "method": CAPTURE_RUN.name, "params": {}
                }),
            )
            .await;
            let (parts, engine) = rx.await.unwrap();
            Self {
                parts,
                engine,
                env,
                writer,
                lines,
                server,
            }
        }

        fn browser_run_with_politeness(
            &self,
            politeness: RunPoliteness,
            session_owner: Option<&Arc<TaskOwner>>,
        ) -> Arc<BrowserRun> {
            let mut parts = self.parts.clone();
            parts.politeness = politeness;
            if let Some(owner) = session_owner {
                parts.identity = parts.identity.starting_on(owner);
            }
            BrowserRun::of(&parts, &self.engine)
        }

        fn run_politeness(
            &self,
            path: PathBuf,
            store_owner: &Arc<TaskOwner>,
            vfs: Option<String>,
            storage_failed: Option<Arc<std::sync::atomic::AtomicBool>>,
        ) -> RunPoliteness {
            let tables = goodfetch_engine::politeness::PolitenessTables {
                name: "goodfetch-page",
                statements: &["CREATE TABLE IF NOT EXISTS proxy_limits (
                    key TEXT NOT NULL PRIMARY KEY,
                    ceiling INTEGER,
                    ceiling_changed_at INTEGER,
                    last_start INTEGER
                ) STRICT"],
                prepared: &[],
            };
            let home = Home::new(self.env.home().to_path_buf());
            let secrets = goodfetch_engine::secrets::Secrets::new(
                goodfetch_engine::secrets::Carried {
                    environment: BTreeMap::new(),
                    keychain: goodfetch_engine::secrets::Keychain::absent(),
                    home: home.clone(),
                    entropy: Entropy::seeded(1),
                },
                Arc::new(goodfetch_engine::audit::AuditLog::of(
                    &home,
                    None,
                    Arc::clone(store_owner),
                )),
                Arc::clone(store_owner),
                self.parts.identity.clock(),
            );
            let shared = Arc::new(SharedPoliteness::new(SharedPolitenessParts {
                path,
                options: PolitenessOptions {
                    vfs,
                    ..PolitenessOptions::default()
                },
                tables: vec![tables],
                holder_gone: |_, _| false,
                engine: "test-proxied".to_owned(),
                clock: self.parts.identity.clock(),
                secrets,
                owner: store_owner.part("Politeness store"),
            }));
            let on_storage_failures: goodfetch_engine::politeness::OnStorageFailures =
                Box::new(move |mut rx, _| {
                    if let Some(flag) = &storage_failed {
                        let flag = Arc::clone(flag);
                        tokio::spawn(async move {
                            if rx.wait_for(Option::is_some).await.is_ok() {
                                flag.store(true, Ordering::SeqCst);
                            }
                        });
                    }
                });
            RunPoliteness::new(RunPolitenessParts {
                shared,
                run_id: self.parts.identity.id().to_string(),
                epoch: 1,
                folder: self.parts.identity.folder().to_owned(),
                admits: false,
                on_storage_failures,
                on_store_degraded: None,
                owner: self.parts.identity.owner().state_owner(),
            })
        }

        async fn finish(mut self) {
            drop(self.parts);
            drop(self.engine);
            send_rpc(
                &mut self.writer,
                &mut self.lines,
                &json!({
                    "jsonrpc": "2.0", "id": 4, "method": "run.finish",
                    "params": { "run_id": "proxied-test" }
                }),
            )
            .await;
            drop(self.writer);
            drop(self.lines);
            self.server.await.unwrap();
        }
    }

    async fn send_rpc(
        writer: &mut ConnectionWriter,
        lines: &mut tokio::io::Lines<BufReader<ConnectionReader>>,
        msg: &Value,
    ) -> Value {
        let mut bytes = serde_json::to_vec(msg).unwrap();
        bytes.push(b'\n');
        writer.write_all(&bytes).await.unwrap();
        writer.flush().await.unwrap();
        let target_id = &msg["id"];
        loop {
            let line = lines.next_line().await.unwrap().unwrap();
            let value: Value = serde_json::from_str(&line).unwrap();
            if value.get("method").is_none() && &value["id"] == target_id {
                assert!(value.get("result").is_some(), "RPC {msg} failed: {value}");
                return value;
            }
        }
    }

    fn resolve_settings(run: Value) -> Resolved {
        let Value::Object(map) = run else {
            unreachable!()
        };
        let layers = Layers {
            run: Values::read(SettingsLayer::Run, &map, Product::Foxhound).unwrap(),
            ..Layers::default()
        };
        resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap()
    }

    fn transport_config(settings: &Resolved, clock: Clock) -> TransportConfig {
        TransportConfig {
            trust: Trust::default_roots(),
            exceptions: CertificateExceptions::default(),
            client_certificates: None,
            proxy: None,
            resolve: HostMapping::of(settings),
            egress: Policy::new(&["*"], &[] as &[&str])
                .unwrap()
                .with_private_ranges(&["127.0.0.0/8".to_owned()])
                .unwrap(),
            clock,
            resolver: ResolverSource::system(),
            local: None,
            delays: Delays::default(),
        }
    }

    fn fetch_bounds() -> FetchBounds {
        FetchBounds {
            first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, 10_000, SettingsLayer::Run),
            navigation: Deadline::given(&TIMEOUT_NAVIGATION, 10_000, SettingsLayer::Run),
            limits: Limits::default(),
        }
    }

    /// Foxhound HTTP fetch tier withholds proxied hops unsent when the
    /// mandatory proxy Politeness store fails to open — both on an initial
    /// proxied request and after a permitted redirect from a `proxy.bypass`
    /// direct route — with zero sends to the controlled proxy, zero silent
    /// fallback to `self.direct`, and `Class::Done` (zero site backoff or
    /// proxy-capacity blame) (#4904).
    #[tokio::test]
    async fn store_open_failure_withholds_initial_and_redirect_hops_unsent() {
        let live = LiveTestRun::start().await;
        let broken_path = live.env.home().join("broken-store-dir");
        std::fs::create_dir_all(&broken_path).unwrap();
        let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let politeness = live.run_politeness(broken_path, &store_owner, None, None);
        let run = live.browser_run_with_politeness(politeness, None);

        let origin = TestOrigin::start(true, None).await;
        let proxy = TestProxy::start(origin.addr).await;

        let settings = resolve_settings(json!({
            "proxy": {
                "server": format!("http://{}", proxy.addr),
                "username": "acct-open-fail",
                "bypass": "direct.test"
            },
            "politeness": { "proxy": { "concurrency": 1 } },
            "network": {
                "resolve": {
                    "proxied.test": ["127.0.0.1"],
                    "direct.test": ["127.0.0.1"]
                }
            }
        }));
        let config = transport_config(&settings, run.identity.clock());
        let direct = CountingDirect::new(config.clone());
        let proxies = SessionProxies::new(
            &run,
            &settings,
            config,
            None,
            Arc::clone(&direct) as Arc<dyn Transport>,
        );
        let session = proxies.of(&SessionId("s1".to_owned()), None, None, None);
        let bounds = fetch_bounds();

        // 1. Initial proxied hop -> withheld unsent; 0 proxy hits, 0 origin hits, 0 direct fallback.
        let initial_url = Url::parse(&format!(
            "http://proxied.test:{}/initial",
            origin.addr.port()
        ))
        .unwrap();
        let err = fetch(
            session.as_ref(),
            &Hop::get(initial_url),
            &bounds,
            &run.identity.clock(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.error().code(), RUN_STATE_UNAVAILABLE.name);
        assert!(
            err.error().message().contains("withheld unsent"),
            "unexpected message: {}",
            err.error().message()
        );
        assert_eq!(
            class(err.transport().expect("transport failure").met()),
            Class::Done,
            "withheld hop must never trigger site backoff or proxy-capacity blame"
        );
        assert_eq!(proxy.hits(), 0);
        assert_eq!(direct.calls(), 0);
        assert_eq!(origin.paths(), Vec::<String>::new());

        // 2. Policy-authorized direct route (`proxy.bypass`) -> succeeds directly.
        let direct_ok =
            Url::parse(&format!("http://direct.test:{}/ok", origin.addr.port())).unwrap();
        let fetched = fetch(
            session.as_ref(),
            &Hop::get(direct_ok),
            &bounds,
            &run.identity.clock(),
        )
        .await
        .expect("policy-authorized direct route must succeed");
        assert_eq!(fetched.status, 200);
        assert_eq!(proxy.hits(), 0);
        assert_eq!(direct.calls(), 1);
        assert_eq!(origin.paths(), vec!["/ok"]);

        // 3. Permitted redirect from bypassed direct route to proxied target ->
        //    only `/redirect` is sent directly; following `Location` to `/target` is withheld unsent.
        let direct_redir = Url::parse(&format!(
            "http://direct.test:{}/redirect",
            origin.addr.port()
        ))
        .unwrap();
        let hop1 = fetch(
            session.as_ref(),
            &Hop::get(direct_redir),
            &bounds,
            &run.identity.clock(),
        )
        .await
        .expect("bypassed initial redirect hop must succeed directly");
        assert_eq!(hop1.status, 302);
        let redir_target = Url::parse(
            hop1.headers
                .get("location")
                .expect("302 response carries Location header"),
        )
        .unwrap();
        let redir_err = fetch(
            session.as_ref(),
            &Hop::get(redir_target),
            &bounds,
            &run.identity.clock(),
        )
        .await
        .unwrap_err();
        assert_eq!(redir_err.error().code(), RUN_STATE_UNAVAILABLE.name);
        assert!(redir_err.error().message().contains("withheld unsent"));
        assert_eq!(proxy.hits(), 0);
        assert_eq!(direct.calls(), 2);
        assert_eq!(origin.paths(), vec!["/ok", "/redirect"]);
        assert!(
            !direct.urls().iter().any(|u| u.contains("/target")),
            "withheld proxied redirect must never silently switch to direct: {:?}",
            direct.urls()
        );

        store_owner.stop().await;
        drop((session, proxies, run));
        live.finish().await;
    }

    /// Foxhound HTTP fetch tier withholds proxied hops unsent when taking a
    /// mandatory Permit fails — separately on an initial proxied hop and after
    /// a permitted proxied redirect — with zero leaked sends to the controlled
    /// proxy or origin and zero fallback to `self.direct` (#4904).
    #[tokio::test]
    async fn permit_take_failure_withholds_initial_and_redirect_hops_unsent() {
        // Case A: Permit-take failure after a permitted proxied redirect.
        {
            let live = LiveTestRun::start().await;
            let db_path = live.env.home().join("politeness-take-redirect.sqlite");
            let vfs = Arc::new(
                CrashVfs::register(
                    &live.env.unique_name("foxhound-proxy-take-redir"),
                    live.env.seed(),
                )
                .unwrap(),
            );
            let storage_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let politeness = live.run_politeness(
                db_path,
                &store_owner,
                Some(vfs.name().to_owned()),
                Some(Arc::clone(&storage_failed)),
            );
            let run = live.browser_run_with_politeness(politeness, None);

            let vfs_hook = Arc::clone(&vfs);
            let hook: OriginHook = Arc::new(move |path: &str| {
                if path == "/redirect" {
                    // Fault the Politeness SQLite file while hop 1 is in flight, before hop 2 starts.
                    vfs_hook.fail_at(vfs_hook.operations(), IoFault::Full);
                }
            });
            // Use a two-step redirect origin: `/redirect` points to `http://proxied.test:<port>/target`.
            let origin = TestOrigin::start(true, Some(hook)).await;
            let proxy = TestProxy::start(origin.addr).await;

            let settings = resolve_settings(json!({
                "proxy": {
                    "server": format!("http://{}", proxy.addr),
                    "username": "acct-take-redir"
                },
                "politeness": { "delegation": false, "proxy": { "concurrency": 1 } },
                "network": { "resolve": { "proxied.test": ["127.0.0.1"] } }
            }));
            let config = transport_config(&settings, run.identity.clock());
            let direct = CountingDirect::new(config.clone());
            let proxies = SessionProxies::new(
                &run,
                &settings,
                config,
                None,
                Arc::clone(&direct) as Arc<dyn Transport>,
            );
            let session = proxies.of(&SessionId("s-redir".to_owned()), None, None, None);
            let bounds = fetch_bounds();

            let start_url = Url::parse(&format!(
                "http://proxied.test:{}/redirect",
                origin.addr.port()
            ))
            .unwrap();
            let hop1 = fetch(
                session.as_ref(),
                &Hop::get(start_url),
                &bounds,
                &run.identity.clock(),
            )
            .await
            .expect("initial proxied hop succeeds before VFS fault triggers");
            assert_eq!(hop1.status, 302);
            let next_url = Url::parse(
                hop1.headers
                    .get("location")
                    .expect("302 response carries Location header"),
            )
            .unwrap();
            let err = fetch(
                session.as_ref(),
                &Hop::get(next_url),
                &bounds,
                &run.identity.clock(),
            )
            .await
            .unwrap_err();
            assert_eq!(err.error().code(), RUN_STATE_UNAVAILABLE.name);
            assert!(err.error().message().contains("withheld unsent"));
            assert_eq!(
                class(err.transport().expect("transport failure").met()),
                Class::Done
            );
            assert_eq!(proxy.hits(), 1, "only initial hop may traverse proxy");
            assert_eq!(direct.calls(), 0, "must never fall back to direct");
            assert_eq!(origin.paths(), vec!["/redirect"]);
            assert!(
                !proxy.targets().iter().any(|t| t.contains("/target")),
                "redirect hop must never reach proxy: {:?}",
                proxy.targets()
            );
            tokio::task::yield_now().await;
            assert!(
                storage_failed.load(Ordering::SeqCst),
                "essential storage failure watcher must observe Politeness storage fault"
            );

            store_owner.stop().await;
            drop((session, proxies, run));
            live.finish().await;
        }

        // Case B: Permit-take failure on initial hop after store opened cleanly.
        {
            let live = LiveTestRun::start().await;
            let db_path = live.env.home().join("politeness-take-init.sqlite");
            let vfs = CrashVfs::register(
                &live.env.unique_name("foxhound-proxy-take-init"),
                live.env.seed(),
            )
            .unwrap();
            let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
            let politeness =
                live.run_politeness(db_path, &store_owner, Some(vfs.name().to_owned()), None);
            let run = live.browser_run_with_politeness(politeness, None);

            let origin = TestOrigin::start(false, None).await;
            let proxy = TestProxy::start(origin.addr).await;

            let settings = resolve_settings(json!({
                "proxy": {
                    "server": format!("http://{}", proxy.addr),
                    "username": "acct-take-init"
                },
                "politeness": { "delegation": false, "proxy": { "concurrency": 1 } },
                "network": { "resolve": { "proxied.test": ["127.0.0.1"] } }
            }));
            let config = transport_config(&settings, run.identity.clock());
            let direct = CountingDirect::new(config.clone());
            let proxies = SessionProxies::new(
                &run,
                &settings,
                config,
                None,
                Arc::clone(&direct) as Arc<dyn Transport>,
            );
            let session = proxies.of(&SessionId("s-init".to_owned()), None, None, None);
            // Open the proxy cleanly first (store open succeeds -> Active), then fault the SQLite VFS.
            session.ensure_open().await.expect("store opens cleanly");
            vfs.fail_at(vfs.operations(), IoFault::Full);

            let bounds = fetch_bounds();
            let url = Url::parse(&format!(
                "http://proxied.test:{}/initial",
                origin.addr.port()
            ))
            .unwrap();
            let err = fetch(
                session.as_ref(),
                &Hop::get(url),
                &bounds,
                &run.identity.clock(),
            )
            .await
            .unwrap_err();
            assert_eq!(err.error().code(), RUN_STATE_UNAVAILABLE.name);
            assert!(err.error().message().contains("withheld unsent"));
            assert_eq!(proxy.hits(), 0);
            assert_eq!(direct.calls(), 0);
            assert_eq!(origin.paths(), Vec::<String>::new());

            store_owner.stop().await;
            drop((session, proxies, run));
            live.finish().await;
        }
    }

    /// Two Sessions sharing one proxy account (`politeness.proxy.concurrency: 1`)
    /// serialize cleanly through the controlled proxy (max in-flight == 1),
    /// ordinary grants succeed, and cancelling a waiting Session returns
    /// `call_cancelled` with zero leaked sends (#4904).
    #[tokio::test]
    async fn two_sessions_share_proxy_account_capacity_and_cancellation_contrasts_grant() {
        let live = LiveTestRun::start().await;
        let db_path = live.env.home().join("politeness-shared-acct.sqlite");
        let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let session_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let politeness = live.run_politeness(db_path, &store_owner, None, None);
        let run = live.browser_run_with_politeness(politeness, Some(&session_owner));

        let origin = TestOrigin::start(false, None).await;
        let proxy = TestProxy::start(origin.addr).await;

        let settings = resolve_settings(json!({
            "proxy": {
                "server": format!("http://{}", proxy.addr),
                "username": "shared-account"
            },
            "politeness": { "proxy": { "concurrency": 1 } },
            "network": { "resolve": { "proxied.test": ["127.0.0.1"] } }
        }));
        let config = transport_config(&settings, run.identity.clock());
        let direct = CountingDirect::new(config.clone());
        let proxies = SessionProxies::new(
            &run,
            &settings,
            config,
            None,
            Arc::clone(&direct) as Arc<dyn Transport>,
        );
        let session_a = proxies.of(&SessionId("session-a".to_owned()), None, None, None);
        let session_b = proxies.of(&SessionId("session-b".to_owned()), None, None, None);
        let bounds = fetch_bounds();

        // 1. Session A starts a slow hop; Session B waits for the shared account Permit.
        let slow_url =
            Url::parse(&format!("http://proxied.test:{}/slow", origin.addr.port())).unwrap();
        let ok_url = Url::parse(&format!("http://proxied.test:{}/ok", origin.addr.port())).unwrap();
        let clock = run.identity.clock();
        let slow_hop = Hop::get(slow_url.clone());
        let a_fut = fetch(session_a.as_ref(), &slow_hop, &bounds, &clock);

        let (a_res, b_res) =
            tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(a_fut, async {
                    origin.slow_entered.notified().await;
                    // While Session A is in flight at the proxy, start Session B and verify it waits.
                    let b_handle = tokio::spawn({
                        let session_b = Arc::clone(&session_b);
                        let bounds = fetch_bounds();
                        async move {
                            fetch(session_b.as_ref(), &Hop::get(ok_url), &bounds, &clock).await
                        }
                    });
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    assert_eq!(
                        proxy.hits(),
                        1,
                        "Session B must wait while Session A holds the sole account Permit"
                    );
                    origin.slow_release.notify_one();
                    b_handle.await.unwrap()
                })
            })
            .await
            .expect("step 1 (shared account serialization) timed out");
        assert_eq!(a_res.expect("Session A succeeds").status, 200);
        assert_eq!(
            b_res.expect("Session B succeeds after Session A").status,
            200
        );
        assert_eq!(proxy.hits(), 2);
        assert_eq!(proxy.max_in_flight(), 1);
        assert_eq!(direct.calls(), 0);

        // 2. Cancellation contrast: hold Session A in flight, wait on Session B, then
        //    cancel the Run's owner -> Session B returns `call_cancelled` with 0 leaked sends.
        let a_hold = tokio::spawn({
            let session_a = Arc::clone(&session_a);
            let bounds = fetch_bounds();
            async move { fetch(session_a.as_ref(), &Hop::get(slow_url), &bounds, &clock).await }
        });
        tokio::time::timeout(Duration::from_secs(5), origin.slow_entered.notified())
            .await
            .expect("step 2 (hold Session A at /slow) timed out");
        let b_cancel_url = Url::parse(&format!(
            "http://proxied.test:{}/cancelled",
            origin.addr.port()
        ))
        .unwrap();
        let b_wait = tokio::spawn({
            let session_b = Arc::clone(&session_b);
            let bounds = fetch_bounds();
            async move { fetch(session_b.as_ref(), &Hop::get(b_cancel_url), &bounds, &clock).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        session_owner.cancel();
        let cancel_err = tokio::time::timeout(Duration::from_secs(5), b_wait)
            .await
            .expect("cancelled Session B wait must return immediately")
            .unwrap()
            .unwrap_err();
        assert_eq!(cancel_err.error().code(), CALL_CANCELLED.name);
        origin.slow_release.notify_one();
        let _ = tokio::time::timeout(Duration::from_secs(5), a_hold).await;
        assert_eq!(
            proxy.hits(),
            3,
            "cancelled Session B must never leak a send to the proxy"
        );
        assert!(!origin.paths().iter().any(|p| p == "/cancelled"));

        store_owner.stop().await;
        drop((session_a, session_b, proxies, run));
        live.finish().await;
    }
}
