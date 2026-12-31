//! The HTTP transports (spec #579; ADRs 0020, 0060, 0118, 0127), each
//! filling the driver's `send(hop)`: direct `hyper-util` ([`HyperTransport`], backed
//! by [`hyper_client::HyperClient`]) in `standard` and `identified` Sessions,
//! here, and `wreq` in HTTP-only `stealth` Sessions (`impersonated`), which
//! sends its Identity profile's TLS and HTTP/2
//! fingerprint. Each opens its own sockets (ADR 0060's one exception for a
//! transport), names hosts through the engine's [`Dns`] (the
//! `network.resolve` mapping, then the engine's resolver) and verifies
//! certificates under the engine's [`Trust`]. Neither follows a redirect,
//! resends anything, decodes a content coding or sets a timeout of its
//! own: the driver does each. In a Session that may move to the browser,
//! browser-fetch (`in_browser`) takes their place, sending from inside the
//! Session's browser context (ADR 0020).
//!
//! **Connections (ADR 0118):** it keeps a pool of idle connections for
//! [`Reuse::Allowed`] hops and opens a new one, kept for nothing, for
//! each [`Reuse::Never`] hop, a resend's. It tells a reused connection
//! from a new one through [`OriginPoolState`] (and `MarkConnects` on `wreq`).
//! An origin that answered `HTTP_1_1_REQUIRED` is sent HTTP/1.1 alone from
//! then on.
//!
//! **Translation point (ADR 0127):** [`classify`] is where hyper's,
//! rustls's, h2's and the OS's failures, and a proxy's answer to the
//! tunnel request, become a [`TransportFailure`], a connection to the
//! proxy that could not open being the proxy's; any failure it does not
//! know is the generic [`TransportFailure::Other`] (ADR 0118). A proxy's
//! refusal of the tunnel is read from hyper-util's tunnel error, whose type
//! is private, by its text: hyper-util's `TunnelError` keeps no status of
//! the proxy's answer, so ADR 0053's ceiling learning cannot tell a 429 from
//! a 502 there.
//!
//! **Certificates (ADR 0042):** the direct `hyper-util` transport runs the
//! engine's rustls verifier through [`SharedTrust`], deciding per host
//! between Mozilla's roots, the domain's `tls.trusted_cas` and, for a domain
//! `tls.accept_invalid_certs` lists, its pin; a certificate that fails
//! verification ends the hop with `certificate_invalid` and a pinned host's
//! changed key with `certificate_changed`, before any byte of the request is
//! sent, and every later hop to that host in the Run too. A handshake that
//! stops for the exception's decision is sent again once it is taken, on a
//! new connection, nothing having gone to the host. Since rustls picks a
//! client certificate without the server name, [`HyperTransport`] keeps one set of
//! clients per listed domain of `tls.client_certificates`, built when a
//! host of the domain is first reached, and sends each hop to its host's.
//!
//! **The resolved-address check (ADR 0017):** a URL the egress policy
//! refuses opens no connection, nor does the address a URL names in place
//! of a host, in any spelling, which no resolver answers ([`judged`]).
//! Going direct, every address the resolver answers is judged in
//! the connector, on each connection's own lookup, before the connection
//! tries any of them, so neither a name answering a public and a private
//! address nor one whose answer turns private between connections reaches
//! the private one. Through a proxy, which would resolve the name again
//! itself, the transport resolves and judges it before sending anything to
//! the proxy. [`AddressCheck`] runs the same check ahead of a crawl
//! request. The `network.resolve` mapping's addresses are judged as the
//! resolver's are, as on the browser path: a Run reaching a mapped host on
//! a private address lists it in `egress.private_ranges`.
//!
//! **Local addresses (ADR 0044):** a Session holding local addresses
//! ([`LocalSource`]) sends every connection from its address of the
//! target's family, and every DNS query through the engine's resolver from
//! its address of the name server's family; a host answering, or an
//! address naming, only a family it holds no address of fails
//! `address_family_unavailable`. An interface name also binds the socket
//! to its device on Linux, macOS and illumos (`SO_BINDTODEVICE`,
//! `IP_BOUND_IF`), and only its address on Windows.
//!
//! **Connections (ADR 0118):** both transports open their TCP connections
//! through one connector, [`connect::Connect`], given to each library as
//! its TCP connector: the engine's connection race (RFC 8305) over the
//! transport resolver's judged answer, `resolver.attempt_delay` apart,
//! from the Session's local address of each attempt's family. A transport
//! keeps a name's answer for its TTL, so a host is looked up once, but
//! forgets the answer of one whose every address failed to connect, so the
//! next connection asks again (RFC 8305 section 9), as the engine's
//! `http_client::race_addresses` and `LocalBinding::forget` do: the proxy's
//! name through a proxy, else the host's.
//!
//! Size: one standard HTTP transport ([`HyperTransport`], backed by direct
//! `hyper-util`), with its clients per client-certificate scope, its
//! resolver and its failure classification: each is read only by its `send`,
//! so they stay one concern.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};

use bytes::Bytes;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::dns::{
    ConfigurationUnreadable, Dns, HostMapping, Resolution, ResolverSource, Route,
};
use goodfetch_engine::egress::{Gate, Policy, Refused, RequestKind};
use goodfetch_engine::happy_eyeballs::Delays;
use goodfetch_engine::ledger::RunCharging;
use goodfetch_engine::local_addresses::SessionAddresses;
use goodfetch_engine::request_signing::{RequestSigner, SignedHeaders};
use goodfetch_engine::run_trace::RequestLog;
use goodfetch_engine::secrets::secret_error;
use goodfetch_engine::tls::{
    CertificateExceptions, ClientCertificateFailure, ClientCertificates, Decision, SharedTrust,
    Trust, certificate_failure,
};
use goodfetch_page::ProxyRoute;
use goodfetch_page::document_request::DocumentRequest;
use goodfetch_protocol::dns::IpFamily;
use rustls::sign::CertifiedKey;
use secrecy::ExposeSecret as _;
use url::Url;

use crate::driver::{
    Body, CallFailure, Finishing, Hop, Reuse, Sending, Sent, Transport, TransportFailure,
};
use crate::headers::Headers;
use crate::sync::StaticAtomicU64;

macro_rules! impl_resend_accounting_builders {
    ($transport:ty) => {
        impl $transport {
            /// Attaches a Run trace [`RequestLog`] to record transport-level
            /// resends (`fetch.transport_resend`, ADR 0118).
            #[must_use]
            pub fn with_resend_trace(mut self, log: RequestLog) -> Self {
                self.resend.set_trace(log);
                self
            }

            /// Attaches the Run's [`goodfetch_engine::run_trace::RunTrace`] to
            /// record non-browser fetch-tier Timeline entries (ADRs 0031 and
            /// 0093).
            #[must_use]
            pub fn with_run_trace(mut self, trace: goodfetch_engine::run_trace::RunTrace) -> Self {
                self.resend.set_run_trace(trace);
                self
            }

            /// Attaches Run Usage [`RunCharging`] to charge transport-level
            /// resend wire bytes (`PROXY_BYTES`, ADR 0118).
            #[must_use]
            pub fn with_resend_charging(
                mut self,
                charging: RunCharging,
                proxy_kind: Option<String>,
            ) -> Self {
                self.resend.set_charging(charging, proxy_kind);
                self
            }
        }
    };
}

mod connect;
mod hyper_client;
mod impersonated;
mod in_browser;

use hyper_client::{HyperClient, ProxyEndpoint, SendError};
pub use impersonated::Wreq;
pub(crate) use in_browser::BrowserFetch;

/// Collects HTTP response headers from `raw` into [`Headers`] with pre-sized
/// capacity, preserving order, repeated headers, and lossy UTF-8 value
/// decoding without re-lowercasing already-lowercase [`http::HeaderName`]s.
fn headers_from_map(raw: &http::HeaderMap) -> Headers {
    let mut headers = Headers::with_capacity(raw.len());
    for (name, value) in raw {
        headers.push_lowercased(
            name.as_str().to_owned(),
            String::from_utf8_lossy(value.as_bytes()).into_owned(),
        );
    }
    headers
}

/// What a transport reaches and trusts.
#[derive(Clone, Debug)]
pub struct TransportConfig {
    /// What each host's certificate may chain to beside Mozilla's roots.
    pub trust: Trust,
    /// The exceptions of `tls.accept_invalid_certs`, and where they pin.
    pub exceptions: CertificateExceptions,
    /// The client certificates of `tls.client_certificates`; none for a
    /// transport that presents none.
    pub client_certificates: Option<ClientCertificates>,
    /// The Session's proxy, whose connections reach it in place of the
    /// site, and the credentials it asks for; `None` to connect directly.
    pub proxy: Option<ProxyRoute>,
    /// The `network.resolve` mapping: host names and their addresses.
    pub resolve: HostMapping,
    /// The Session's egress policy.
    pub egress: Policy,
    /// What the resolver's cache keeps time on.
    pub clock: Clock,
    /// What the engine's own resolver reads: the system's configuration,
    /// read only when the Session's route asks the engine's resolver, or
    /// the name servers a test gives.
    pub resolver: ResolverSource,
    /// The Session's local addresses (`egress.local_addresses`), `None`
    /// to let the OS choose.
    pub local: Option<LocalSource>,
    /// The connection race's delays, `resolver.resolution_delay` and
    /// `resolver.attempt_delay` (ADR 0118).
    pub delays: Delays,
}

/// What a Session's connections and DNS queries leave from (ADR 0044): its
/// local addresses, and the interface they came from when
/// `egress.local_addresses` names one, whose device the socket binds where
/// the OS allows.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocalSource {
    /// Its IPv4 address.
    pub ipv4: Option<std::net::Ipv4Addr>,
    /// Its IPv6 address.
    pub ipv6: Option<std::net::Ipv6Addr>,
    /// The interface the addresses came from.
    pub interface: Option<String>,
}

impl LocalSource {
    /// The source of a Session holding `addresses`, of `interface` when
    /// one gave them.
    pub fn new(addresses: SessionAddresses, interface: Option<String>) -> Self {
        Self {
            ipv4: addresses.ipv4,
            ipv6: addresses.ipv6,
            interface,
        }
    }

    /// The families it holds an address of, IPv4 first.
    fn families(&self) -> Vec<IpFamily> {
        let mut families = Vec::new();
        if self.ipv4.is_some() {
            families.push(IpFamily::Ipv4);
        }
        if self.ipv6.is_some() {
            families.push(IpFamily::Ipv6);
        }
        families
    }
}

/// The family of `address`.
fn family_of(address: IpAddr) -> IpFamily {
    match address {
        IpAddr::V4(_) => IpFamily::Ipv4,
        IpAddr::V6(_) => IpFamily::Ipv6,
    }
}

/// The proxy of `route`, made with `all` and given its credentials with
/// `basic_auth` (used by `wreq`).
fn through<P, E>(
    route: &ProxyRoute,
    all: impl FnOnce(String) -> Result<P, E>,
    basic_auth: impl FnOnce(P, &str, &str) -> P,
) -> Result<P, E> {
    let proxy = all(route.url.clone())?;
    Ok(match &route.credentials {
        Some((username, password)) => basic_auth(proxy, username, password.expose_secret()),
        None => proxy,
    })
}

/// The URL a failure of `route`'s proxy names it by: its own, with the
/// username it answers with and never its password.
fn proxy_named(route: &ProxyRoute) -> Option<Url> {
    let mut url = Url::parse(&route.url).ok()?;
    if let Some((username, _)) = &route.credentials {
        url.set_username(username).ok()?;
    }
    Some(url)
}

/// Why a transport could not be built.
#[derive(Debug, thiserror::Error)]
pub enum TransportUnavailable {
    /// Its library refused the configuration, such as a proxy URL it does
    /// not take.
    #[error("the HTTP transport could not be built: {0}")]
    Client(String),
    /// The Session's route asks the engine's resolver, and the system's
    /// resolver configuration cannot be read.
    #[error(transparent)]
    Resolver(#[from] ConfigurationUnreadable),
}

/// What identity a Session's own HTTP transport presents on each hop
/// (ADRs 0021, 0045 and 0090; issues 2315 and 2497).
#[derive(Clone, Debug)]
pub enum TransportIdentity {
    /// A `standard` Session's browser document request.
    Browser(DocumentRequest),
    /// An `identified` Session's product `User-Agent` and its Web Bot Auth
    /// signer.
    Identified {
        /// `goodfetch-foxhound/<version>` with an optional ` (+<contact>)`.
        user_agent: String,
        /// Signs each request with `Signature-Agent`, `Signature-Input` and
        /// `Signature`.
        signer: Arc<RequestSigner>,
    },
}

/// Run trace and Usage accounting attached to a transport for transport-level
/// resends (`fetch.transport_resend` + `PROXY_BYTES`, ADR 0118).
#[derive(Clone, Default)]
pub(super) struct ResendAccounting {
    trace: Option<RequestLog>,
    run_trace: Option<goodfetch_engine::run_trace::RunTrace>,
    charging: Option<(RunCharging, Option<String>)>,
}

impl ResendAccounting {
    pub(super) fn set_trace(&mut self, log: RequestLog) {
        self.trace = Some(log);
    }

    pub(super) fn set_run_trace(&mut self, trace: goodfetch_engine::run_trace::RunTrace) {
        self.run_trace = Some(trace);
    }

    pub(super) fn set_charging(&mut self, charging: RunCharging, proxy_kind: Option<String>) {
        self.charging = Some((charging, proxy_kind));
    }

    pub(super) fn trace(&self) -> Option<&RequestLog> {
        self.trace.as_ref()
    }

    pub(super) fn run_trace(&self) -> Option<&goodfetch_engine::run_trace::RunTrace> {
        self.run_trace.as_ref()
    }

    pub(super) fn charging(&self) -> Option<(&RunCharging, Option<&str>)> {
        self.charging
            .as_ref()
            .map(|(charging, kind)| (charging, kind.as_deref()))
    }
}

impl fmt::Debug for ResendAccounting {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResendAccounting")
            .field("has_trace", &self.trace.is_some())
            .field("has_run_trace", &self.run_trace.is_some())
            .field("has_charging", &self.charging.is_some())
            .finish()
    }
}

/// Direct `hyper-util` transport of `standard` and `identified` Sessions.
#[derive(Clone, Debug)]
pub struct HyperTransport {
    /// The clients of each listed domain of `tls.client_certificates`,
    /// the domain's certificate presented, and those of every other host,
    /// presenting none. Clones share them.
    scopes: Scopes,
    http1_origins: Http1Origins,
    /// Origins whose TLS ALPN negotiated `http/1.1` on `clients.any`, so
    /// later hops skip the HTTP/2 `priority` attempt and reuse the pooled
    /// HTTP/1.1 connection directly (ADR 0021; issue 2534).
    http1_alpn_origins: Http1Origins,
    /// The resolver of its address check and its connections.
    resolver: Arc<Resolver>,
    /// The connector its clients open their TCP connections through.
    connect: connect::Connect,
    trust: SharedTrust,
    client_certificates: Option<ClientCertificates>,
    proxy: Option<ProxyRoute>,
    /// The identity its Session presents on each hop; none for a transport
    /// that presents none.
    identity: Option<TransportIdentity>,
    /// Optional Run trace + Usage accounting for transport-level resends (ADR 0118).
    resend: ResendAccounting,
}

/// Legacy alias for [`HyperTransport`]; external callers outside this crate
/// (such as `goodfetch-foxhound/tests/it/fetch_backend.rs`) still import it.
pub type Reqwest = HyperTransport;

impl_resend_accounting_builders!(HyperTransport);

/// The clients of one client-certificate scope: those offering HTTP/2 and
/// HTTP/1.1, and those offering HTTP/1.1 alone, for the origins that asked.
#[derive(Debug)]
struct ScopeClients {
    any: Clients,
    http1: Clients,
    client_cert: Option<Arc<CertifiedKey>>,
}

/// A client-certificate scope: a domain `tls.client_certificates` lists,
/// whose hosts present its certificate, or every other host, presenting
/// none.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Scope {
    /// The hosts no listed domain covers.
    Unscoped,
    /// The hosts of this listed domain.
    Listed(String),
}

/// The clients of each client-certificate scope.
#[derive(Clone, Debug, Default)]
struct Scopes(Arc<crate::sync::Mutex<BTreeMap<Scope, Arc<ScopeClients>>>>);

impl Scopes {
    fn scopes(&self) -> crate::sync::MutexGuard<'_, BTreeMap<Scope, Arc<ScopeClients>>> {
        self.0.lock()
    }
}

/// A pooled client, its positive idle-reuse pool state, and one that opens a
/// new connection for each request.
#[derive(Clone, Debug)]
struct Clients {
    pooled: HyperClient,
    new: HyperClient,
    pool: OriginPoolState,
}

/// How many times a hop's handshake may stop for an exception's decision:
/// a first use pins, then the next handshake passes.
const DECISIONS: usize = 3;

impl HyperTransport {
    /// A transport under `config`, holding its own connection pools, so
    /// hops of one Run reuse connections.
    ///
    /// # Errors
    ///
    /// [`TransportUnavailable`] when the proxy route is invalid, or when the
    /// Session's route needs the system's resolver configuration and it
    /// cannot be read.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "both transports take their configuration alike, and `Wreq::new` consumes it"
    )]
    pub fn new(config: TransportConfig) -> Result<Self, TransportUnavailable> {
        let resolver = Arc::new(Resolver::new(&config)?);
        let connect = connect::Connect::new(&config, Arc::clone(&resolver));
        let trust = SharedTrust::new(
            config.trust.clone(),
            config.exceptions.clone(),
            config.clock,
        );
        let transport = Self {
            identity: None,
            scopes: Scopes::default(),
            http1_origins: Http1Origins::default(),
            http1_alpn_origins: Http1Origins::default(),
            resolver,
            connect,
            trust,
            client_certificates: config.client_certificates.clone(),
            proxy: config.proxy.clone(),
            resend: ResendAccounting::default(),
        };
        let unscoped = transport.scope_clients(None)?;
        transport
            .scopes
            .scopes()
            .insert(Scope::Unscoped, Arc::new(unscoped));
        Ok(transport)
    }

    /// The transport presenting `identity` on every hop (ADR 0021): a
    /// `standard` Session's browser document request, or an `identified`
    /// Session's product user agent and Web Bot Auth signer; with none, a
    /// hop leaves with its own headers alone.
    #[must_use]
    pub fn presenting(mut self, identity: Option<TransportIdentity>) -> Self {
        self.identity = identity;
        self
    }

    /// Builds a single direct `hyper-util` client for `alpn` and `client`,
    /// pooled when `pool` is `Some` and dedicated/non-pooled when `None`.
    fn build_client(
        &self,
        alpn: &[&[u8]],
        client: Option<&Arc<CertifiedKey>>,
        pool: Option<OriginPoolState>,
    ) -> Result<HyperClient, TransportUnavailable> {
        let mut tls = self.trust.client_config(client.cloned());
        tls.alpn_protocols = alpn.iter().map(|protocol| protocol.to_vec()).collect();
        let proxy = self.proxy.as_ref().map(ProxyEndpoint::parse).transpose()?;
        Ok(HyperClient::new(self.connect.clone(), tls, proxy, pool))
    }

    /// The clients of a scope presenting `client`.
    fn scope_clients(
        &self,
        client: Option<&Arc<CertifiedKey>>,
    ) -> Result<ScopeClients, TransportUnavailable> {
        let clients = |alpn: &[&[u8]]| -> Result<Clients, TransportUnavailable> {
            let pool = OriginPoolState::default();
            Ok(Clients {
                pooled: self.build_client(alpn, client, Some(pool.clone()))?,
                new: self.build_client(alpn, client, None)?,
                pool,
            })
        };
        Ok(ScopeClients {
            any: clients(&[b"h2", b"http/1.1"])?,
            http1: clients(&[b"http/1.1"])?,
            client_cert: client.cloned(),
        })
    }

    /// The clients of `host`'s client-certificate scope, built when a host
    /// of a listed domain is first reached, and whether they present a
    /// client certificate.
    async fn scope_of(&self, host: &str) -> Result<(Arc<ScopeClients>, bool), TransportFailure> {
        let scope = self
            .client_certificates
            .as_ref()
            .and_then(|certificates| certificates.scope_of(host))
            .map_or(Scope::Unscoped, Scope::Listed);
        let client = match (&scope, &self.client_certificates) {
            (Scope::Listed(_), Some(certificates)) => certificates
                .for_host(host)
                .await
                .map_err(|failure| client_certificate_failure(&failure))?,
            _ => None,
        };
        let presents = client.is_some();
        if let Some(clients) = self.scopes.scopes().get(&scope) {
            return Ok((Arc::clone(clients), presents));
        }
        let built = Arc::new(
            self.scope_clients(client.as_ref())
                .map_err(|_| TransportFailure::Other)?,
        );
        let clients = Arc::clone(self.scopes.scopes().entry(scope).or_insert(built));
        Ok((clients, presents))
    }

    /// The address check of its connections, run ahead of a request.
    pub fn address_check(&self) -> AddressCheck {
        AddressCheck(Arc::clone(&self.resolver))
    }

    /// The upstream connection policy the light-browser bridge uses for this
    /// transport: its address check, its Session's local address and device,
    /// its per-host TLS trust and exceptions, and its client certificates
    /// (issue 1657).
    pub(crate) fn bridge_upstream(&self) -> BridgeUpstream {
        self.connect.bridge_upstream(
            self.address_check(),
            self.trust.clone(),
            self.client_certificates.clone(),
        )
    }

    /// The client set (`any` or `http1`) for `hop` among `clients`.
    fn clients_for<'c>(&self, clients: &'c ScopeClients, hop: &Hop) -> &'c Clients {
        if self.http1_origins.contains(&hop.url) {
            &clients.http1
        } else {
            &clients.any
        }
    }

    /// Builds a dedicated, non-coalesced single-origin client for a `421`
    /// resend (ADR 0118; RFC 9110 §15.5.20).
    fn dedicated_client(
        &self,
        clients: &ScopeClients,
        hop: &Hop,
    ) -> Result<HyperClient, TransportFailure> {
        let alpn: &[&[u8]] = if self.http1_origins.contains(&hop.url) {
            &[b"http/1.1"]
        } else {
            &[b"h2", b"http/1.1"]
        };
        self.build_client(alpn, clients.client_cert.as_ref(), None)
            .map_err(|_| TransportFailure::Other)
    }

    /// The `priority` header value this transport's Session presents on an
    /// HTTP/2 hop (ADR 0021; issue 2534): `None` when the Session is not a
    /// `standard` one presenting a browser document request.
    fn http2_priority(&self) -> Option<&'static str> {
        match self.identity.as_ref() {
            Some(TransportIdentity::Browser(request)) => Some(request.http2_priority()),
            _ => None,
        }
    }

    /// Dispatches `hop` once on `client`, optionally requiring HTTP/2 and
    /// appending `priority` at the end of its headers.
    async fn send_once(
        client: &HyperClient,
        hop: &Hop,
        http2_priority: Option<&str>,
    ) -> Result<http::Response<hyper::body::Incoming>, SendError> {
        client.send(hop, http2_priority).await
    }

    /// Sends `hop` once on `clients`: its answer, or its failure with the
    /// TLS error its handshake ended with, if one did.
    async fn send_on(
        &self,
        clients: &ScopeClients,
        hop: &Hop,
        reuse: Reuse,
    ) -> Result<Sent, (TransportFailure, Option<Box<rustls::Error>>)> {
        let group = self.clients_for(clients, hop);
        let dedicated = match reuse {
            Reuse::DedicatedOrigin => Some(
                self.dedicated_client(clients, hop)
                    .map_err(|failure| (failure, None))?,
            ),
            Reuse::Allowed | Reuse::Never => None,
        };
        let client = match reuse {
            Reuse::Allowed => &group.pooled,
            Reuse::Never => &group.new,
            Reuse::DedicatedOrigin => dedicated
                .as_ref()
                .expect("invariant: DedicatedOrigin builds a dedicated client"),
        };
        // Over HTTPS on an origin not known to be HTTP/1.1-only, require HTTP/2
        // when attaching the browser's `priority` header (issue 2534). If ALPN
        // negotiates `http/1.1`, hyper-util rejects `Version::HTTP_2` before
        // writing any HTTP bytes and returns the open HTTP/1.1 connection to
        // the pool, so the immediate retry reuses it without `priority`.
        let try_http2_priority = if hop.url.scheme() == "https"
            && !self.http1_origins.contains(&hop.url)
            && !self.http1_alpn_origins.contains(&hop.url)
            && !hop.headers.contains("priority")
        {
            self.http2_priority()
        } else {
            None
        };
        let origin: Option<Arc<str>> = (reuse == Reuse::Allowed)
            .then(|| Arc::<str>::from(hop.url.origin().ascii_serialization()));
        let checkout = origin
            .as_ref()
            .map(|origin| group.pool.checkout(Arc::clone(origin)));
        let mut response = Self::send_once(client, hop, try_http2_priority).await;
        if try_http2_priority.is_some()
            && response.as_ref().is_err_and(|error| {
                matches!(error, SendError::Client(client_err) if is_http2_unsupported(client_err))
            })
        {
            self.http1_alpn_origins.insert(&hop.url);
            response = Self::send_once(client, hop, None).await;
        }
        let head = checkout.map(PoolCheckout::finish_head).unwrap_or_default();
        let response = response.map_err(|error| match error {
            SendError::InvalidRequest(failure) => (failure, None),
            SendError::Client(error) => {
                let failure = map_pool_failure(
                    failure_of(&error, &hop.url),
                    self.proxy.is_some(),
                    error.is_connect(),
                    head,
                    &self.http1_origins,
                    &hop.url,
                );
                (failure, tls_error(&error).map(Box::new))
            }
        })?;
        let (parts, body) = response.into_parts();
        let sent_head = SentHead {
            status: parts.status.as_u16(),
            version: parts.version,
            headers: headers_from_map(&parts.headers),
            head,
            forwarded: self.proxy.is_some() && hop.url.scheme() == "http",
        };
        Ok(finish_sent_head(
            hop,
            sent_head,
            origin.map(|origin| (&group.pool, origin)),
            |protocol, idle_on_finish| {
                Box::new(HyperBody {
                    body,
                    protocol,
                    idle_on_finish,
                })
            },
        ))
    }

    /// Sends `hop` over TLS to `host`, its certificate decided per host:
    /// sent again on a new connection each time its handshake stopped for
    /// the exception's decision, which [`SharedTrust::decide`] then took.
    async fn send_to(&self, host: &str, hop: &Hop, reuse: Reuse) -> Result<Sent, TransportFailure> {
        self.trust
            .before(host)
            .await
            .map_err(TransportFailure::CertificateChanged)?;
        let (clients, presents) = self.scope_of(host).await?;
        let trusted_ca = self.trust.uses_trusted_ca(host);
        for _ in 0..DECISIONS {
            let decision = match self.send_on(&clients, hop, reuse).await {
                Ok(mut sent) => {
                    sent.certificate_exception = self.trust.exception(host);
                    sent.custom_tls =
                        sent.certificate_exception.is_some() || presents || trusted_ca;
                    return Ok(sent);
                }
                Err((failure, None)) => return Err(failure),
                Err((failure, Some(tls))) => match self.trust.decide(host, &tls, presents).await {
                    None => return Err(failure),
                    Some(decision) => decision,
                },
            };
            apply_tls_decision(decision, host, self.client_certificates.as_ref())?;
        }
        Err(TransportFailure::Tls)
    }
}

/// Applies the per-host TLS certificate exception [`Decision`] shared by
/// [`HyperTransport`] and [`Wreq`]: returns `Ok(())` to retry on [`Decision::Again`],
/// or maps [`Decision::Changed`] / [`Decision::Excepted`] to their typed
/// [`TransportFailure`].
fn apply_tls_decision(
    decision: Decision,
    host: &str,
    client_certificates: Option<&ClientCertificates>,
) -> Result<(), TransportFailure> {
    match decision {
        Decision::Again => Ok(()),
        Decision::Changed(changed) => Err(TransportFailure::CertificateChanged(changed)),
        // A client certificate never goes to a host reached through its
        // exception.
        Decision::Excepted => Err(client_certificates
            .and_then(|certificates| certificates.refused(host))
            .map_or(TransportFailure::Tls, |refused| {
                TransportFailure::ClientCertificate(CallFailure(secret_error(&refused)))
            })),
    }
}

/// Classifies transport-level connection reuse and proxy failures shared by
/// [`HyperTransport`] and [`Wreq`] (ADR 0118).
fn map_pool_failure(
    failure: TransportFailure,
    has_proxy: bool,
    is_connect: bool,
    head: HeadOutcome,
    http1_origins: &Http1Origins,
    url: &Url,
) -> TransportFailure {
    match failure {
        // Every connection a proxied transport opens goes to its proxy, so one
        // that could not open is the proxy's, never the site's: a tunnel's says
        // so itself, an `http:` hop's does not.
        TransportFailure::ConnectionRefused | TransportFailure::ConnectionTimedOut
            if has_proxy && is_connect =>
        {
            TransportFailure::ProxyUnreachable
        }
        TransportFailure::ConnectionClosed | TransportFailure::ConnectionReset
            if head.reused_idle && head.zero_response_bytes =>
        {
            TransportFailure::ClosedAtReuse
        }
        TransportFailure::Http11Required => {
            http1_origins.insert(url);
            TransportFailure::Http11Required
        }
        other => other,
    }
}

/// Response head fields assembled by [`finish_sent_head`].
struct SentHead {
    status: u16,
    version: http::Version,
    headers: Headers,
    head: HeadOutcome,
    forwarded: bool,
}

/// Assembles a [`Sent`] response from its head and body builder, computing
/// ADR 0118 idle-reuse proof and HTTP/1.1 keep-alive mark-idle state once for
/// both [`HyperTransport`] and [`Wreq`].
fn finish_sent_head(
    hop: &Hop,
    sent: SentHead,
    pool_origin: Option<(&OriginPoolState, Arc<str>)>,
    make_body: impl FnOnce(&'static str, Option<(OriginPoolState, Arc<str>)>) -> Box<dyn Body>,
) -> Sent {
    let protocol = protocol_name(sent.version);
    // Only an HTTP/1.1 response on a positively proven idle reused connection
    // qualifies for 408 resend (ADR 0118).
    let reused = sent.head.reused_idle && sent.version == http::Version::HTTP_11;
    let idle_on_finish = pool_origin.and_then(|(pool, origin)| {
        is_keep_alive_http1(
            &hop.method,
            &hop.headers,
            sent.status,
            sent.version,
            &sent.headers,
        )
        .then(|| (pool.clone(), origin))
    });
    Sent {
        status: sent.status,
        headers: sent.headers,
        body: make_body(protocol, idle_on_finish),
        reused,
        decoded: false,
        certificate_exception: None,
        custom_tls: false,
        origin: None,
        forwarded: sent.forwarded,
    }
}

/// The failure a client certificate that cannot be presented ends a hop
/// with: the Secret-provider driver's own error, or `setting_invalid`.
fn client_certificate_failure(failure: &ClientCertificateFailure) -> TransportFailure {
    let error = match failure {
        ClientCertificateFailure::Secret(secret) => Some(secret_error(secret)),
        ClientCertificateFailure::Unusable { .. } => failure.setting_invalid(),
    };
    error.map_or(TransportFailure::Tls, |error| {
        TransportFailure::ClientCertificate(CallFailure(error))
    })
}

/// The TLS error down `error`'s chain of sources, if its handshake ended
/// with one.
fn tls_error(error: &(dyn Error + 'static)) -> Option<rustls::Error> {
    let mut next = Some(error);
    while let Some(error) = next {
        if let Some(tls) = error.downcast_ref::<rustls::Error>() {
            return Some(tls.clone());
        }
        next = next_source(error);
    }
    None
}

impl Transport for HyperTransport {
    fn proxy(&self) -> Option<Url> {
        self.proxy.as_ref().and_then(proxy_named)
    }

    fn presents(&self, url: &Url) -> Headers {
        match self.identity.as_ref() {
            Some(TransportIdentity::Browser(request)) => request
                .headers(url)
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect(),
            Some(TransportIdentity::Identified { user_agent, .. }) => {
                let mut headers = Headers::with_capacity(1);
                headers.push("user-agent", user_agent.as_str());
                headers
            }
            None => Headers::new(),
        }
    }

    fn sign(&self, url: &Url) -> Option<SignedHeaders> {
        match self.identity.as_ref() {
            Some(TransportIdentity::Identified { signer, .. }) => signer.sign(url),
            _ => None,
        }
    }

    fn resend_trace(&self) -> Option<&RequestLog> {
        self.resend.trace()
    }

    fn run_trace(&self) -> Option<&goodfetch_engine::run_trace::RunTrace> {
        self.resend.run_trace()
    }

    fn resend_charging(&self, _url: &Url) -> Option<(&RunCharging, Option<&str>)> {
        self.proxy.as_ref()?;
        self.resend.charging()
    }

    fn send<'a>(&'a self, hop: &'a Hop, reuse: Reuse) -> Sending<'a, Sent> {
        Box::pin(async move {
            self.resolver.before_sending(&hop.url).await?;
            match hop.url.host_str() {
                Some(host) if hop.url.scheme() == "https" => self.send_to(host, hop, reuse).await,
                _ => {
                    let unscoped = self
                        .scopes
                        .scopes()
                        .get(&Scope::Unscoped)
                        .cloned()
                        .expect("invariant: the transport builds its unscoped clients");
                    self.send_on(&unscoped, hop, reuse)
                        .await
                        .map_err(|(failure, _)| failure)
                }
            }
        })
    }
}

/// How many origins [`OriginPoolState`] tracks for positive idle-reuse proof:
/// evicted origins fail closed to `reused = false` (ADR 0118).
const POOL_ORIGINS: usize = 256;

/// Positive-evidence idle-connection tracker shared between a pooled HTTP
/// client's connector layer ([`hyper_client::HyperClient`] or [`MarkConnects`]
/// for `wreq`) and its response bodies (ADR 0118). Fails closed to
/// `reused = false` whenever a fresh connect happened, no prior HTTP/1.1
/// keep-alive response finished cleanly, or concurrent hops raced on the same
/// origin.
#[derive(Clone, Debug, Default)]
pub(super) struct OriginPoolState(Arc<crate::sync::Mutex<OriginPoolInner>>);

#[derive(Debug, Default)]
struct OriginPoolInner {
    connects: u64,
    origins: BTreeMap<Arc<str>, OriginSlot>,
    order: VecDeque<Arc<str>>,
}

#[derive(Debug, Default)]
struct OriginSlot {
    in_flight: usize,
    idle_http1: usize,
    raced_epoch: u64,
    observed: bool,
    read_bytes: Arc<StaticAtomicU64>,
}

/// Positive-evidence outcome of one pooled hop's response head.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct HeadOutcome {
    /// Whether the hop positively proved it reused an idle HTTP/1.1
    /// connection (zero connects and zero concurrent races).
    pub(super) reused_idle: bool,
    /// Whether zero post-TLS decrypted response bytes arrived for this origin
    /// between checkout and head completion.
    pub(super) zero_response_bytes: bool,
}

/// RAII checkout guard for one pooled hop on an origin: decrements `in_flight`
/// on cancellation or drop, and answers positive idle-reuse proof at head end.
pub(super) struct PoolCheckout {
    pool: OriginPoolState,
    origin: Arc<str>,
    connects_before: u64,
    raced_before: u64,
    read_bytes_before: u64,
    eligible: bool,
    active: bool,
}

/// Canonical ASCII origin (`scheme://host[:port]`) of a connector destination
/// URI, matching `Url::origin().ascii_serialization()`.
fn origin_of_uri(uri: &http::Uri) -> Option<Arc<str>> {
    let scheme = uri.scheme_str()?;
    let host = uri.host()?;
    let formatted = match uri.port_u16() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    };
    let url = Url::parse(&formatted).ok()?;
    Some(Arc::<str>::from(url.origin().ascii_serialization()))
}

impl OriginPoolState {
    fn lock(&self) -> crate::sync::MutexGuard<'_, OriginPoolInner> {
        self.0.lock()
    }

    /// Records that the pooled client's connector opened a connection, on any
    /// task, so no in-flight hop can misclassify a fresh connect as idle reuse.
    fn note_connect(&self) {
        let mut inner = self.lock();
        inner.connects = inner.connects.wrapping_add(1);
    }

    fn slot_mut<'a>(inner: &'a mut OriginPoolInner, origin: &Arc<str>) -> &'a mut OriginSlot {
        if !inner.origins.contains_key(origin.as_ref()) {
            if inner.order.len() >= POOL_ORIGINS {
                // Prefer evicting an idle origin with zero in-flight hops;
                // otherwise evict the oldest entry (failing closed on it).
                let evict_index = inner
                    .order
                    .iter()
                    .position(|key| {
                        inner
                            .origins
                            .get(key)
                            .is_none_or(|slot| slot.in_flight == 0)
                    })
                    .unwrap_or(0);
                if let Some(oldest) = inner.order.remove(evict_index) {
                    inner.origins.remove(&oldest);
                }
            }
            inner.order.push_back(Arc::clone(origin));
            inner
                .origins
                .insert(Arc::clone(origin), OriginSlot::default());
        }
        inner
            .origins
            .get_mut(origin.as_ref())
            .expect("invariant: origin was just ensured in map")
    }

    /// Returns the post-TLS decrypted byte counter for `uri`'s origin and
    /// marks that origin as observed so `ClosedAtReuse` has positive proof
    /// that zero response bytes arrived before close (ADR 0118).
    pub(super) fn read_counter_for_uri(&self, uri: &http::Uri) -> Arc<StaticAtomicU64> {
        let Some(origin) = origin_of_uri(uri) else {
            return Arc::new(StaticAtomicU64::new(0));
        };
        let mut inner = self.lock();
        let slot = Self::slot_mut(&mut inner, &origin);
        slot.observed = true;
        Arc::clone(&slot.read_bytes)
    }

    /// Begins tracking one pooled hop to `origin`.
    pub(super) fn checkout(&self, origin: Arc<str>) -> PoolCheckout {
        let mut inner = self.lock();
        let connects_before = inner.connects;
        let slot = Self::slot_mut(&mut inner, &origin);
        let was_alone = slot.in_flight == 0;
        let had_idle = slot.idle_http1 > 0;
        if !was_alone {
            slot.raced_epoch = slot.raced_epoch.wrapping_add(1);
        }
        let raced_before = slot.raced_epoch;
        let read_bytes_before = slot.read_bytes.load(Ordering::Acquire);
        slot.in_flight += 1;
        let eligible = was_alone && had_idle;
        if eligible {
            slot.idle_http1 -= 1;
        }
        PoolCheckout {
            pool: self.clone(),
            origin,
            connects_before,
            raced_before,
            read_bytes_before,
            eligible,
            active: true,
        }
    }

    /// Records positive proof that an HTTP/1.1 keep-alive response finished
    /// reading its body cleanly and returned its connection to the idle pool.
    pub(super) fn mark_idle(&self, origin: &Arc<str>) {
        let mut inner = self.lock();
        let slot = Self::slot_mut(&mut inner, origin);
        slot.idle_http1 = slot.idle_http1.saturating_add(1);
    }
}

impl PoolCheckout {
    /// Finishes head checkout and returns positive proof of whether this hop
    /// reused a previously completed idle HTTP/1.1 connection with zero
    /// connects, zero concurrent races, and zero post-TLS response bytes.
    pub(super) fn finish_head(mut self) -> HeadOutcome {
        self.active = false;
        let mut inner = self.pool.lock();
        let connects_after = inner.connects;
        let Some(slot) = inner.origins.get_mut(self.origin.as_ref()) else {
            return HeadOutcome::default();
        };
        slot.in_flight = slot.in_flight.saturating_sub(1);
        let reused_idle = self.eligible
            && connects_after == self.connects_before
            && slot.raced_epoch == self.raced_before;
        let zero_response_bytes =
            slot.observed && slot.read_bytes.load(Ordering::Acquire) == self.read_bytes_before;
        HeadOutcome {
            reused_idle,
            zero_response_bytes,
        }
    }
}

impl Drop for PoolCheckout {
    fn drop(&mut self) {
        if self.active
            && let Some(mut inner) = self.pool.0.lock_on_drop()
            && let Some(slot) = inner.origins.get_mut(self.origin.as_ref())
        {
            slot.in_flight = slot.in_flight.saturating_sub(1);
        }
    }
}

/// Wire protocol label for `version`.
pub(super) fn protocol_name(version: http::Version) -> &'static str {
    match version {
        http::Version::HTTP_09 => "http/0.9",
        http::Version::HTTP_10 => "http/1.0",
        http::Version::HTTP_11 => "http/1.1",
        http::Version::HTTP_2 => "h2",
        http::Version::HTTP_3 => "h3",
        _ => "http",
    }
}

/// Whether `headers` contains comma-separated token `token` (case-insensitive)
/// under `name`.
fn headers_contain_token(headers: &Headers, name: &str, token: &str) -> bool {
    headers.all(name).any(|value| {
        value
            .split(',')
            .any(|part| part.trim().eq_ignore_ascii_case(token))
    })
}

/// Whether a response on `version` with `request_headers` and `headers` keeps
/// its HTTP/1.1 connection alive in the pool once its body finishes cleanly
/// (RFC 9112).
pub(super) fn is_keep_alive_http1(
    method: &http::Method,
    request_headers: &Headers,
    status: u16,
    version: http::Version,
    headers: &Headers,
) -> bool {
    if version != http::Version::HTTP_11 {
        return false;
    }
    if headers_contain_token(request_headers, "connection", "close")
        || headers_contain_token(headers, "connection", "close")
    {
        return false;
    }
    let bodiless = *method == http::Method::HEAD
        || (100..200).contains(&status)
        || status == 204
        || status == 304;
    bodiless
        || headers.contains("content-length")
        || headers_contain_token(headers, "transfer-encoding", "chunked")
}

/// The connector layer that records every connection opened by a pooled client
/// into its [`OriginPoolState`], regardless of which task executes the connect.
#[derive(Clone, Debug)]
pub(super) struct MarkConnects(pub(super) OriginPoolState);

impl<S> tower_layer::Layer<S> for MarkConnects {
    type Service = Marking<S>;

    fn layer(&self, inner: S) -> Self::Service {
        Marking {
            inner,
            pool: self.0.clone(),
        }
    }
}

/// A pooled client's connector, behind [`MarkConnects`].
#[derive(Clone, Debug)]
pub(super) struct Marking<S> {
    inner: S,
    pool: OriginPoolState,
}

impl<S, Request> tower_service::Service<Request> for Marking<S>
where
    S: tower_service::Service<Request>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(context)
    }

    fn call(&mut self, request: Request) -> Self::Future {
        self.pool.note_connect();
        self.inner.call(request)
    }
}

/// How many origins [`Http1Origins`] remembers: past it, the one that
/// answered `HTTP_1_1_REQUIRED` longest ago is forgotten, and its next
/// request costs one resend on HTTP/1.1 (ADR 0118).
const HTTP1_ORIGINS: usize = 256;

/// The origins that answered `HTTP_1_1_REQUIRED`, which keep HTTP/1.1 for
/// the transport's life (ADR 0118). Clones share them.
#[derive(Clone, Debug, Default)]
struct Http1Origins {
    has_entries: Arc<crate::sync::AtomicBool>,
    remembered: Arc<crate::sync::Mutex<Remembered>>,
}

/// The origins [`Http1Origins`] remembers, and the order they came in.
#[derive(Debug, Default)]
struct Remembered {
    origins: BTreeSet<String>,
    order: VecDeque<String>,
}

impl Http1Origins {
    fn remembered(&self) -> crate::sync::MutexGuard<'_, Remembered> {
        self.remembered.lock()
    }

    fn contains(&self, url: &Url) -> bool {
        if !self.has_entries.load(Ordering::Acquire) {
            return false;
        }
        self.remembered()
            .origins
            .contains(&url.origin().ascii_serialization())
    }

    fn insert(&self, url: &Url) {
        let origin = url.origin().ascii_serialization();
        let mut remembered = self.remembered();
        if remembered.origins.contains(&origin) {
            return;
        }
        if remembered.order.len() == HTTP1_ORIGINS
            && let Some(oldest) = remembered.order.pop_front()
        {
            remembered.origins.remove(&oldest);
        }
        remembered.origins.insert(origin.clone());
        remembered.order.push_back(origin);
        self.has_entries.store(true, Ordering::Release);
    }
}

/// A direct `hyper` answer's body.
struct HyperBody {
    body: hyper::body::Incoming,
    protocol: &'static str,
    idle_on_finish: Option<(OriginPoolState, Arc<str>)>,
}

impl Body for HyperBody {
    fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
        Box::pin(async move {
            loop {
                match http_body_util::BodyExt::frame(&mut self.body).await {
                    Some(Ok(frame)) => {
                        if let Ok(data) = frame.into_data() {
                            return Ok(Some(data));
                        }
                    }
                    Some(Err(error)) => {
                        self.idle_on_finish = None;
                        return Err(classify(&error));
                    }
                    None => {
                        if let Some((pool, origin)) = self.idle_on_finish.take() {
                            pool.mark_idle(&origin);
                        }
                        return Ok(None);
                    }
                }
            }
        })
    }

    fn abort(&mut self) -> Finishing<'_> {
        self.idle_on_finish = None;
        Box::pin(async {})
    }

    fn protocol(&self) -> Option<&'static str> {
        Some(self.protocol)
    }
}

/// `error`'s failure, as a hop to `url` reports it.
fn failure_of(error: &(dyn Error + 'static), url: &Url) -> TransportFailure {
    classify(error).of_hop(url)
}

/// Why the transport's resolver gave no address.
#[derive(Debug, thiserror::Error)]
enum ResolveFailure {
    #[error("no address for the name")]
    NotResolved,
    #[error("{name} has no address of the family the Session holds")]
    Family { name: String, held: IpFamily },
    #[error("{0}")]
    Egress(Refused),
}

impl From<ResolveFailure> for TransportFailure {
    fn from(failure: ResolveFailure) -> Self {
        match failure {
            ResolveFailure::NotResolved => Self::NameNotResolved,
            ResolveFailure::Family { name, held } => Self::AddressFamily { name, held },
            ResolveFailure::Egress(refused) => Self::Egress(refused),
        }
    }
}

/// The transport's resolver: the engine's [`Dns`], whose answers, the
/// `network.resolve` mapping's included, the Session's egress policy
/// judges: in the connector when the connection goes direct, so
/// every address a connection may try is judged on its own lookup before
/// it tries one; ahead of the request when it goes through a proxy, which
/// would resolve the name again itself. The transport's clients and its
/// [`AddressCheck`] share it, so a transport looks a name up once.
struct Resolver {
    dns: Dns,
    /// The route its lookups take: the engine's own resolver, from the
    /// Session's local address, for a Session holding one, on every OS
    /// (ADR 0044); the direct route otherwise.
    route: Route,
    egress: Policy,
    /// Whether its connections go to the site directly, not through a
    /// proxy.
    direct: bool,
    /// The families its connections may reach, those the Session holds a
    /// local address of; every family when it holds none.
    families: Option<Vec<IpFamily>>,
}

impl Resolver {
    /// The resolver of a transport under `config`, its connections
    /// reaching every family the Session holds.
    ///
    /// # Errors
    ///
    /// [`ConfigurationUnreadable`] when its route needs the system's
    /// resolver configuration and it cannot be read.
    fn new(config: &TransportConfig) -> Result<Self, ConfigurationUnreadable> {
        let route = if config.local.is_some() {
            Route::LocalAddress
        } else {
            Route::Direct
        };
        let dns = Dns::new(
            config.resolve.clone(),
            config.resolver.for_route(route)?,
            config.clock,
        );
        let dns = match &config.local {
            Some(local) => dns.from_local_addresses(local.ipv4, local.ipv6),
            None => dns,
        };
        let families = config.local.as_ref().map(LocalSource::families);
        Ok(Self {
            dns,
            route,
            egress: config.egress.clone(),
            direct: config.proxy.is_none(),
            families,
        })
    }

    /// Whether its connections go to the site directly, not through a
    /// proxy.
    fn direct(&self) -> bool {
        self.direct
    }

    /// Forgets `name`'s answer, after a connection none of its addresses
    /// let open, so the next connection asks the name servers again (RFC
    /// 8305 section 9).
    async fn forget(&self, name: &str) {
        self.dns.forget(name).await;
    }

    /// The addresses of `name` for the connector, judged when the
    /// connection goes direct.
    fn addresses(
        &self,
        name: String,
    ) -> impl Future<Output = Result<Vec<SocketAddr>, ResolveFailure>> + Send + 'static {
        lookup(
            (self.dns.clone(), self.route),
            self.direct().then(|| self.egress.clone()),
            self.families.clone(),
            name,
        )
    }

    /// Judges a hop to `url` before it is sent: its URL and any address it
    /// names in place of a host, and, through a proxy, the addresses its
    /// name resolves to, the proxy's own lookup being out of the
    /// transport's reach (ADR 0017).
    async fn before_sending(&self, url: &Url) -> Result<(), ResolveFailure> {
        judged(url, &self.egress).map_err(ResolveFailure::Egress)?;
        if self.direct() {
            return Ok(());
        }
        self.resolved(url).await
    }

    /// Judges the addresses `url`'s name resolves to, whatever the route.
    async fn resolved(&self, url: &Url) -> Result<(), ResolveFailure> {
        let Some(url::Host::Domain(name)) = url.host() else {
            return Ok(());
        };
        lookup(
            (self.dns.clone(), self.route),
            Some(self.egress.clone()),
            None,
            name.to_owned(),
        )
        .await
        .map(|_| ())
        .map_err(|failure| match failure {
            ResolveFailure::Egress(refused) => ResolveFailure::Egress(Refused {
                url: url.to_string(),
                ..refused
            }),
            failure @ (ResolveFailure::NotResolved | ResolveFailure::Family { .. }) => failure,
        })
    }

    /// Judges `url` as a transport connection to it would be judged.
    /// A name that resolves to no address passes: its fetch then fails
    /// with `name_not_resolved`.
    async fn check(&self, url: &Url) -> Result<(), Refused> {
        judged(url, &self.egress)?;
        match self.resolved(url).await {
            Ok(()) | Err(ResolveFailure::NotResolved | ResolveFailure::Family { .. }) => Ok(()),
            Err(ResolveFailure::Egress(refused)) => Err(refused),
        }
    }

    /// The addresses a connection to `url`'s host may use, each judged as
    /// the transport's own connections are.
    async fn connectable(&self, url: &Url) -> Result<Vec<IpAddr>, Option<Refused>> {
        judged(url, &self.egress).map_err(Some)?;
        match url.host() {
            Some(url::Host::Ipv4(address)) => Ok(vec![IpAddr::V4(address)]),
            Some(url::Host::Ipv6(address)) => Ok(vec![IpAddr::V6(address)]),
            Some(url::Host::Domain(name)) => lookup(
                (self.dns.clone(), self.route),
                Some(self.egress.clone()),
                None,
                name.to_owned(),
            )
            .await
            .map(|addresses| addresses.iter().map(SocketAddr::ip).collect())
            .map_err(|failure| match failure {
                ResolveFailure::Egress(refused) => Some(refused),
                ResolveFailure::NotResolved | ResolveFailure::Family { .. } => None,
            }),
            None => Err(None),
        }
    }
}

/// Judges a hop to `url` under the Session's egress policy `egress` before
/// anything is sent (ADR 0017): its URL, and the address the URL names in
/// place of a host, which no resolver answers: a transport connects to it
/// without a lookup, and a proxy, which would connect to it, is never sent
/// it.
///
/// # Errors
///
/// [`Refused`] by the domain policy, or by the address check for an address
/// a page may not reach.
pub(crate) fn judged(url: &Url, egress: &Policy) -> Result<(), Refused> {
    let judged = Gate::Session {
        policy: egress,
        kind: RequestKind::Fetch,
    }
    .judge_url(url)?;
    let address = match url.host() {
        Some(url::Host::Ipv4(address)) => IpAddr::V4(address),
        Some(url::Host::Ipv6(address)) => IpAddr::V6(address),
        _ => return Ok(()),
    };
    let port = url.port_or_known_default().unwrap_or_default();
    judged.addresses(&[SocketAddr::new(address, port)])
}

/// The addresses `dns` gives `name` on `route`, the `network.resolve`
/// mapping's as the resolver's, judged by `judged` when given, and only
/// those of `families` when given: a name answering in none of them, with
/// a Session holding one family, fails with the family held.
async fn lookup(
    (dns, route): (Dns, Route),
    judged: Option<Policy>,
    families: Option<Vec<IpFamily>>,
    name: String,
) -> Result<Vec<SocketAddr>, ResolveFailure> {
    let Ok(Resolution::Addresses { addresses, .. }) = dns.lookup(&name, route).await else {
        return Err(ResolveFailure::NotResolved);
    };
    let addresses: Vec<IpAddr> = match families {
        Some(families) => {
            let held: Vec<IpAddr> = addresses
                .iter()
                .copied()
                .filter(|address| families.contains(&family_of(*address)))
                .collect();
            match (held.is_empty(), families.as_slice()) {
                (true, [family]) if !addresses.is_empty() => {
                    return Err(ResolveFailure::Family {
                        name,
                        held: *family,
                    });
                }
                (true, _) => return Err(ResolveFailure::NotResolved),
                (false, _) => held,
            }
        }
        None => addresses,
    };
    let addresses: Vec<SocketAddr> = addresses
        .into_iter()
        .map(|address| SocketAddr::new(address, 0))
        .collect();
    if let Some(policy) = judged {
        // The connector holds the name alone: the gate judges it as the
        // host, so a host listed in `egress.private_ranges` opens its own
        // connections; the hop's URL replaces this name in a refusal.
        let named = format!("http://{name}/");
        Gate::Session {
            policy: &policy,
            kind: RequestKind::Fetch,
        }
        .judge_host(&name, &named)
        .and_then(|judged| judged.addresses(&addresses))
        .map_err(ResolveFailure::Egress)?;
    }
    Ok(addresses)
}

/// The address check of a transport's connections, run ahead of a crawl
/// request, so one whose host stands for an address the Session's egress
/// policy refuses ends before anything is sent (ADR 0017): the URL, any
/// address it names in place of a host, and the addresses its name
/// resolves to through the transport's own resolver, whose cache it
/// shares.
#[derive(Clone, Debug)]
pub struct AddressCheck(Arc<Resolver>);

impl fmt::Debug for Resolver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Resolver")
            .field("direct", &self.direct)
            .finish_non_exhaustive()
    }
}

impl AddressCheck {
    /// Judges `url` as the transport's connection to it would be judged.
    /// A name that resolves to no address passes: its fetch then fails
    /// with `name_not_resolved`.
    ///
    /// # Errors
    ///
    /// [`Refused`] by the domain policy or the address check.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future drops its lookup.
    pub async fn check(&self, url: &Url) -> Result<(), Refused> {
        self.0.check(url).await
    }

    /// The addresses a connection to `url`'s host may use, each judged as
    /// the transport's own connections are: the address the URL names in
    /// place of a host, or those its name resolves to. The light-browser
    /// bridge connects to these alone (ADR 0017).
    ///
    /// # Errors
    ///
    /// `Some` refusal by the domain policy or the address check; `None`
    /// for a name that resolves to no address.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future drops its lookup.
    pub(crate) async fn connectable(&self, url: &Url) -> Result<Vec<IpAddr>, Option<Refused>> {
        self.0.connectable(url).await
    }
}

/// An upstream TLS failure from [`BridgeUpstream::connect_tls`], opaque to
/// `light_browser` so it does not import `driver` (`modules.toml`).
#[derive(Debug)]
pub(crate) struct BridgeTlsFailure(TransportFailure);

impl BridgeTlsFailure {
    /// Whether this failure is a TLS verification/handshake refusal rather
    /// than a plain connect/timeout error.
    pub(crate) fn is_tls(&self) -> bool {
        matches!(
            self.0,
            TransportFailure::CertificateInvalid(_)
                | TransportFailure::CertificateChanged(_)
                | TransportFailure::ClientCertificate(_)
                | TransportFailure::Tls
        )
    }

    /// The engine [`CallError`] for a fetch of `url` that hit this failure.
    pub(crate) fn error(&self, url: &str) -> goodfetch_engine::CallError {
        self.0.error(url)
    }
}

/// Everything the light-browser bridge needs to open an upstream connection
/// with the same egress, local-address (`egress.local_addresses`) and
/// per-host TLS (`tls::SharedTrust`, client certificates) rules as the
/// standard HTTP tier (issue 1657).
#[derive(Clone, Debug)]
pub(crate) struct BridgeUpstream {
    pub(crate) addresses: AddressCheck,
    local: Option<LocalSource>,
    device: goodfetch_engine::local_addresses::Device,
    delays: Delays,
    trust: SharedTrust,
    client_certificates: Option<ClientCertificates>,
}

impl BridgeUpstream {
    /// Races pre-judged `addresses` on `port` under RFC 8305 Happy Eyeballs
    /// within one shared `deadline` on `clock`, delegating socket options and
    /// dialing to [`goodfetch_engine::http_client::race_addresses`].
    #[expect(
        clippy::disallowed_types,
        reason = "the light-browser bridge opens its upstream TCP sockets through this helper (ADR 0060)"
    )]
    pub(crate) async fn connect_tcp(
        &self,
        addresses: &[IpAddr],
        port: u16,
        clock: &Clock,
        deadline: std::time::Duration,
    ) -> Option<tokio::net::TcpStream> {
        let targets: Vec<SocketAddr> = addresses
            .iter()
            .map(|address| SocketAddr::new(*address, port))
            .collect();
        let options = connect::dial_options(self.local.as_ref(), &self.device);
        goodfetch_page::relay_deadlines::within_or_none(
            clock,
            deadline,
            goodfetch_engine::http_client::race_addresses(
                "",
                &targets,
                *clock,
                self.delays,
                &options,
            ),
        )
        .await
        .and_then(|outcome| outcome.ok().map(|won| won.connection))
    }

    /// Opens a TLS stream to `host` over `addresses`:`port`, applying the same
    /// per-host [`SharedTrust`] and [`ClientCertificates`] decisions as the
    /// standard HTTP tier (`HyperTransport::send_to`).
    #[expect(
        clippy::disallowed_types,
        reason = "the light-browser bridge opens its upstream TLS sockets through this helper (ADR 0060)"
    )]
    pub(crate) async fn connect_tls(
        &self,
        addresses: &[IpAddr],
        host: &str,
        port: u16,
        clock: &Clock,
        deadline: std::time::Duration,
    ) -> Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>, BridgeTlsFailure> {
        self.connect_tls_inner(addresses, host, port, clock, deadline)
            .await
            .map_err(BridgeTlsFailure)
    }

    #[expect(
        clippy::disallowed_types,
        reason = "the light-browser bridge opens its upstream TLS sockets through this helper (ADR 0060)"
    )]
    async fn connect_tls_inner(
        &self,
        addresses: &[IpAddr],
        host: &str,
        port: u16,
        clock: &Clock,
        deadline: std::time::Duration,
    ) -> Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>, TransportFailure> {
        self.trust
            .before(host)
            .await
            .map_err(TransportFailure::CertificateChanged)?;
        let client = match &self.client_certificates {
            Some(certificates) if certificates.scope_of(host).is_some() => certificates
                .for_host(host)
                .await
                .map_err(|failure| client_certificate_failure(&failure))?,
            _ => None,
        };
        let presents = client.is_some();
        let mut config = self.trust.client_config(client);
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        let server_name = rustls::pki_types::ServerName::try_from(host.to_owned())
            .map_err(|_| TransportFailure::Tls)?;
        for _ in 0..DECISIONS {
            let tcp = self
                .connect_tcp(addresses, port, clock, deadline)
                .await
                .ok_or(TransportFailure::Other)?;
            let handshake = goodfetch_page::relay_deadlines::within_or_none(
                clock,
                deadline,
                connector.connect(server_name.clone(), tcp),
            )
            .await;
            match handshake {
                Some(Ok(stream)) => return Ok(stream),
                None => return Err(TransportFailure::Other),
                Some(Err(io_error)) => {
                    let tls = io_error
                        .get_ref()
                        .and_then(|error| error.downcast_ref::<rustls::Error>());
                    let failure = tls.map_or(TransportFailure::Tls, |tls| {
                        if matches!(tls, rustls::Error::InvalidCertificate(_)) {
                            certificate_failure(tls)
                                .map_or(TransportFailure::Tls, TransportFailure::CertificateInvalid)
                        } else {
                            TransportFailure::Tls
                        }
                    });
                    let Some(tls) = tls else {
                        return Err(failure);
                    };
                    let Some(decision) = self.trust.decide(host, tls, presents).await else {
                        return Err(failure);
                    };
                    match decision {
                        Decision::Again => {}
                        Decision::Changed(changed) => {
                            return Err(TransportFailure::CertificateChanged(changed));
                        }
                        Decision::Excepted => {
                            return Err(self
                                .client_certificates
                                .as_ref()
                                .and_then(|certificates| certificates.refused(host))
                                .map_or(TransportFailure::Tls, |refused| {
                                    TransportFailure::ClientCertificate(CallFailure(secret_error(
                                        &refused,
                                    )))
                                }));
                        }
                    }
                }
            }
        }
        Err(TransportFailure::Tls)
    }

    /// The certificate exception taken for `host`, if any.
    pub(crate) fn exception(&self, host: &str) -> Option<goodfetch_engine::tls::ExceptionUsed> {
        self.trust.exception(host)
    }
}

/// The failure `error` is, read down its chain of sources: the first one
/// a variant names decides; anything else is the generic case. Standard HTTP
/// transport's translation point.
pub(crate) fn classify(error: &(dyn Error + 'static)) -> TransportFailure {
    walk(error, named)
}

/// The next error in `error`'s source chain, including the inner error wrapped
/// by a [`std::io::Error`] (whose `Error::source` skips `get_ref`).
fn next_source<'a>(error: &'a (dyn Error + 'static)) -> Option<&'a (dyn Error + 'static)> {
    match error.downcast_ref::<std::io::Error>() {
        Some(io) => io.get_ref().map(|inner| inner as &(dyn Error + 'static)),
        None => error.source(),
    }
}

/// The failure `error` is, read down its chain of sources with
/// `library`'s names for its own errors beside those every transport
/// shares: the first one a variant names decides; anything else is the
/// generic case.
fn walk(
    error: &(dyn Error + 'static),
    library: fn(&(dyn Error + 'static)) -> Option<TransportFailure>,
) -> TransportFailure {
    let mut next = Some(error);
    while let Some(error) = next {
        if let Some(failure) = shared(error)
            .or_else(|| library(error))
            .or_else(|| io_failure(error))
        {
            return failure;
        }
        next = next_source(error);
    }
    TransportFailure::Other
}

/// The failure one error of a chain names among those every transport
/// meets: its resolver's, and a proxy's answer to the tunnel request.
fn shared(error: &(dyn Error + 'static)) -> Option<TransportFailure> {
    if let Some(resolve) = error.downcast_ref::<ResolveFailure>() {
        return Some(match resolve {
            ResolveFailure::NotResolved => TransportFailure::NameNotResolved,
            ResolveFailure::Family { name, held } => TransportFailure::AddressFamily {
                name: name.clone(),
                held: *held,
            },
            ResolveFailure::Egress(refused) => TransportFailure::Egress(refused.clone()),
        });
    }
    tunnel_failure(&error.to_string())
}

/// The failure one error of the standard HTTP transport's chain names, if it
/// names one: rustls's, h2's and hyper's.
fn named(error: &(dyn Error + 'static)) -> Option<TransportFailure> {
    if let Some(tls) = error.downcast_ref::<rustls::Error>() {
        return Some(match tls {
            rustls::Error::InvalidCertificate(_) => certificate_failure(tls)
                .map_or(TransportFailure::Tls, TransportFailure::CertificateInvalid),
            _ => TransportFailure::Tls,
        });
    }
    if let Some(h2) = error.downcast_ref::<h2::Error>() {
        return match h2.reason() {
            // Only a remote per-stream `RST_STREAM` proves the peer refused
            // this stream without processing it; a connection-level `GOAWAY`
            // or local error never proves non-processing for non-idempotent
            // methods (RFC 9113 §6.4 / §6.8; ADR 0118).
            Some(h2::Reason::REFUSED_STREAM) if h2.is_remote() && h2.is_reset() => {
                Some(TransportFailure::RefusedStream)
            }
            Some(h2::Reason::HTTP_1_1_REQUIRED) if h2.is_remote() && h2.is_reset() => {
                Some(TransportFailure::Http11Required)
            }
            Some(h2::Reason::ENHANCE_YOUR_CALM) => Some(TransportFailure::EnhanceYourCalm),
            // A remote graceful `GOAWAY(NO_ERROR)` fails only streams with
            // `stream_id > last_stream_id` in `h2`, proving the site never
            // processed them (RFC 9113 §6.8).
            Some(h2::Reason::NO_ERROR) if h2.is_go_away() && h2.is_remote() => {
                Some(TransportFailure::GoAwayUnprocessed)
            }
            _ => None,
        };
    }
    if let Some(hyper) = error.downcast_ref::<hyper::Error>() {
        if hyper.is_parse() {
            return Some(TransportFailure::InvalidResponse);
        }
        if hyper.is_incomplete_message() {
            return Some(TransportFailure::ConnectionClosed);
        }
    }
    None
}

/// The failure an OS error of a chain names, if it names one.
fn io_failure(error: &(dyn Error + 'static)) -> Option<TransportFailure> {
    let io = error.downcast_ref::<std::io::Error>()?;
    if io.get_ref().is_some() {
        return None;
    }
    match io.kind() {
        std::io::ErrorKind::ConnectionRefused => Some(TransportFailure::ConnectionRefused),
        std::io::ErrorKind::TimedOut => Some(TransportFailure::ConnectionTimedOut),
        std::io::ErrorKind::ConnectionReset => Some(TransportFailure::ConnectionReset),
        std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionAborted => {
            Some(TransportFailure::ConnectionClosed)
        }
        _ => None,
    }
}

/// The proxy's answer to the tunnel request, as hyper-util's private
/// tunnel error writes it, and `wreq`'s, which writes the same words.
fn tunnel_failure(text: &str) -> Option<TransportFailure> {
    match text.strip_prefix("tunnel error: ")? {
        "unsuccessful" => Some(TransportFailure::TunnelRefused),
        "proxy authorization required" => Some(TransportFailure::ProxyAuthenticationRequired),
        "failed to create underlying connection" => Some(TransportFailure::ProxyUnreachable),
        _ => None,
    }
}

/// Whether `error` is hyper-util's private `UserUnsupportedVersion`, returned
/// before any request byte is written when a `Version::HTTP_2` request lands
/// on a connection whose ALPN negotiated HTTP/1.1 (ADR 0127; issue 2534).
fn is_http2_unsupported(error: &(dyn Error + 'static)) -> bool {
    let mut next = Some(error);
    while let Some(source) = next {
        if source.to_string() == "client error (UserUnsupportedVersion)" {
            return true;
        }
        next = next_source(source);
    }
    false
}

#[cfg(test)]
mod tests;
