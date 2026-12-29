//! The engine's own HTTP client (ADRs 0017, 0043 and 0060): the one place
//! the engine opens an outbound connection on the OS's network, which the
//! Simulation never carries. It sends one HTTP or HTTPS request over
//! HTTP/1.1 and streams the answer's body, the `resolve` setting applied
//! before any lookup (ADR 0059), every certificate verified by [`tls`]'s
//! per-host decision: Mozilla's roots, and the certificate authorities
//! trusted for the host's domain (ADR 0042). A certificate that fails ends
//! the request with `certificate_invalid` before anything is sent. It adds
//! no header of its own.
//!
//! Every connection it opens races pre-judged addresses under RFC 8305
//! ([`happy_eyeballs`], ADR 0118). [`race_addresses`] is the canonical
//! pre-judged TCP dialer shared across the engine, Foxhound's HTTP fetch
//! tier, the egress relay's upstream proxy dialer, and the per-Session
//! proxy relay: it binds local addresses and interface devices, applies
//! optional `TCP_NODELAY`, TCP keepalive, and Linux `TCP_USER_TIMEOUT`,
//! honors single-family local-address restrictions, and preserves the last
//! failed attempt's [`io::Error`].
//!
//! A Session with local addresses (ADR 0044) resolves names and connects
//! through [`LocalBinding`], as the egress relay of a browser Session does:
//! its lookups go through the engine's own resolver, their queries sent
//! from the Session's address, and each connection leaves from its address
//! of the family it connects over.
//!
//! ADR 0043 allows only two kinds of caller:
//! `pinned_download`, the one path for every connection nobody configured,
//! and the module of each kind of Operator-configured endpoint. Which
//! modules call it is `modules.toml`'s list, which a test holds to those
//! kinds, each a row of `egress`'s `CONFIGURED_KINDS`. An
//! Operator-configured endpoint goes through `ConfiguredEndpoint`, the
//! second egress class (ADR 0017): its URL and every address it resolves
//! to are judged under the Operator policy's `egress.no_private_endpoints`,
//! and it takes no certificate exception, only the authorities trusted for
//! its own domain and the client certificate listed for its own host
//! (ADR 0042, issue 1648). An endpoint that speaks no HTTP, such as an
//! email channel's SMTP server (issue 1388), gets the same judgement and
//! trust as a bare connection, `EndpointSettings`' `connect` and `secure`.
//!
//! Size: one client, whose lookup, egress judgement, connection race, TLS
//! and request all serve the same request on the same connection.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::time::Duration;

use http_body_util::BodyExt as _;
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use url::Host;

use crate::clock::Clock;
use crate::dns::{Dns, HostMapping, IpFamily, Resolution, Route, family_of};
use crate::egress::{ConfiguredKind, EndpointPolicy, Gate, Refused, Stopped};
use crate::happy_eyeballs::{Delays, Families, FamilyUnavailable, Race, RaceError, Won};
use crate::local_addresses::{Device, SessionAddresses};
use crate::response_limits::Limits;
use crate::settings::Resolved;
use crate::tasks::{self, BlockingThreads};
use crate::tls::{
    self, CertificateInvalid, ClientCertificateFailure, ClientCertificates, Trust, TrustedCas,
};

#[cfg(test)]
mod tests;

/// What a request may reach and trust, and how it races a host's addresses.
pub(crate) struct Network<'a> {
    /// The `resolve` setting.
    pub(crate) resolve: &'a HostMapping,
    /// What each host's certificate may chain to beside Mozilla's roots.
    pub(crate) trust: &'a Trust,
    /// The client certificates a host may be presented, or none.
    pub(crate) presenting: Option<&'a ClientCertificates>,
    /// What the race waits on.
    pub(crate) clock: Clock,
    /// The race's delays.
    pub(crate) delays: Delays,
}

/// A Session's local addresses (ADR 0044): what its connections bind (and,
/// when `egress.local_addresses` names an interface, the device its sockets
/// bind on Linux, macOS and illumos), and the engine's resolution whose
/// queries leave from them.
#[derive(Clone)]
pub struct LocalBinding {
    addresses: SessionAddresses,
    device: Device,
    dns: Dns,
}

impl LocalBinding {
    /// The Session holding `addresses` (bound to `device`, resolved once on a
    /// blocking thread when the Session opened), resolving through `dns` with
    /// its queries sent from them.
    pub fn new(addresses: SessionAddresses, device: Device, dns: &Dns) -> Self {
        Self {
            addresses,
            device,
            dns: dns.from_local_addresses(addresses.ipv4, addresses.ipv6),
        }
    }

    fn of(&self, family: IpFamily) -> Option<IpAddr> {
        match family {
            IpFamily::Ipv4 => self.addresses.ipv4.map(IpAddr::V4),
            IpFamily::Ipv6 => self.addresses.ipv6.map(IpAddr::V6),
        }
    }

    /// `server`'s addresses on its port: its literal address, the
    /// `resolve` mapping's, or the engine's own resolver's, asked from the
    /// Session's addresses.
    async fn addresses(
        &self,
        server: &Server<'_>,
        resolve: &HostMapping,
    ) -> Result<Vec<SocketAddr>, Failure> {
        let on_port = |address: &IpAddr| SocketAddr::new(*address, server.port);
        if let Some(fixed) = resolve.fixed(server.host) {
            return Ok(fixed.iter().map(on_port).collect());
        }
        match self.dns.lookup(server.host, Route::LocalAddress).await {
            Ok(Resolution::Addresses { addresses, .. }) => {
                Ok(addresses.iter().map(on_port).collect())
            }
            Ok(Resolution::ByProxy) | Err(_) => Err(Failure::Network),
        }
    }

    /// The addresses of `host` on `port`, as a Session holding these local
    /// addresses resolves it before it connects, such as the egress relay
    /// of a browser Session (ADR 0044): its literal address, the `resolve`
    /// mapping's, or the engine's own resolver's, whose queries leave
    /// from the Session's addresses.
    ///
    /// # Errors
    ///
    /// [`Failure::Network`] when the name has no address.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future abandons the lookup; nothing is kept.
    pub async fn lookup(
        &self,
        host: &str,
        port: u16,
        resolve: &HostMapping,
    ) -> Result<Vec<SocketAddr>, Failure> {
        let server = Server {
            host,
            port,
            plain: true,
        };
        self.addresses(&server, resolve).await
    }

    /// Socket dial options carrying this Session's local addresses and bound
    /// network interface device for [`race_addresses`].
    #[cfg_attr(
        not(target_os = "linux"),
        expect(
            clippy::clone_on_copy,
            reason = "Device is Clone-only on Linux (Arc<str>) and Copy on macOS/Windows"
        )
    )]
    pub fn dial_options(&self) -> DialOptions {
        DialOptions {
            local: Some(self.addresses),
            device: self.device.clone(),
            ..DialOptions::default()
        }
    }

    /// The IP families this Session's local addresses may reach.
    pub fn families(&self) -> Families {
        self.dial_options().families()
    }

    /// Drops cached DNS entries for `host` from this Session's resolver when
    /// every address failed to connect (RFC 8305 section 9).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before its first poll leaves the cache unchanged.
    pub async fn forget(&self, host: &str) {
        self.dns.forget(host).await;
    }

    /// A TCP connection to `address`, bound to the Session's address of its
    /// family.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::AddrNotAvailable`] when the Session holds no address
    /// of that family, so none is opened from another; else the
    /// connection's own failure.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes a connection still being opened.
    pub async fn connect(&self, address: SocketAddr) -> io::Result<TcpStream> {
        if self.of(family_of(address.ip())).is_none() {
            return Err(io::ErrorKind::AddrNotAvailable.into());
        }
        dial_socket(address, &self.dial_options()).await
    }
}

impl std::fmt::Debug for LocalBinding {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalBinding")
            .field("addresses", &self.addresses)
            .field("device", &self.device)
            .finish_non_exhaustive()
    }
}

/// Socket and local-binding options applied to each TCP connection attempt
/// opened by [`race_addresses`] (ADRs 0044 and 0118).
#[derive(Clone, Debug, Default)]
pub struct DialOptions {
    /// The Session's local IPv4/IPv6 bind addresses, when configured.
    pub local: Option<SessionAddresses>,
    /// The network device its sockets bind (`SO_BINDTODEVICE` on Linux,
    /// `IP_BOUND_IF` on macOS and illumos; ADR 0044), resolved once before
    /// connecting so async workers never block.
    pub device: Device,
    /// Whether to enable `TCP_NODELAY` on the connected socket.
    pub nodelay: bool,
    /// Optional TCP keepalive parameters applied before connecting.
    pub keepalive: Option<socket2::TcpKeepalive>,
    /// Optional Linux `TCP_USER_TIMEOUT` applied before connecting.
    #[cfg(target_os = "linux")]
    pub user_timeout: Option<Duration>,
}

impl DialOptions {
    /// The IP families connections under these options may reach: the single
    /// family held when `local` binds only one family, else both.
    pub fn families(&self) -> Families {
        match self.local.map(|local| (local.ipv4, local.ipv6)) {
            Some((Some(_), None)) => Families::Only(IpFamily::Ipv4),
            Some((None, Some(_))) => Families::Only(IpFamily::Ipv6),
            _ => Families::Both,
        }
    }

    fn local_address(&self, family: IpFamily) -> Option<IpAddr> {
        let local = self.local?;
        match family {
            IpFamily::Ipv4 => local.ipv4.map(IpAddr::V4),
            IpFamily::Ipv6 => local.ipv6.map(IpAddr::V6),
        }
    }
}

/// Why [`race_addresses`] connected nothing.
#[derive(Debug)]
pub enum DialError {
    /// The host has addresses only in the family the Session lacks.
    FamilyUnavailable(FamilyUnavailable),
    /// Every address tried failed to connect (or none were supplied).
    Unreachable {
        /// The addresses tried, in the order they failed.
        tried: Vec<SocketAddr>,
        /// The last failed attempt's [`io::Error`], when at least one ran.
        last_error: Option<io::Error>,
    },
}

/// Races TCP connection attempts to pre-judged `addresses` of `name` under
/// RFC 8305 (ADR 0118) using `clock`, `delays`, and `options`.
///
/// Every address in `addresses` must have been judged under the caller's
/// egress [`Gate`] before calling this function.
///
/// # Errors
///
/// [`DialError::FamilyUnavailable`] when `options.local` binds a single IP
/// family and `addresses` contains only addresses of the other family;
/// [`DialError::Unreachable`] when every tried address failed (preserving
/// the last attempt's [`io::Error`]) or `addresses` is empty.
///
/// # Cancel safety
///
/// Dropping the future closes every attempt in flight.
#[expect(
    clippy::disallowed_types,
    reason = "returns the winning outbound TCP stream opened by the engine's canonical pre-judged dialer (ADR 0060)"
)]
pub async fn race_addresses(
    name: &str,
    addresses: &[SocketAddr],
    clock: Clock,
    delays: Delays,
    options: &DialOptions,
) -> Result<Won<tokio::net::TcpStream>, DialError> {
    let race = Race {
        clock,
        delays,
        families: options.families(),
    };
    race.connect_addresses(name, addresses, |address| dial_socket(address, options))
        .await
        .map_err(|failed| match failed.error {
            RaceError::FamilyUnavailable(unavailable) => DialError::FamilyUnavailable(unavailable),
            RaceError::Unreachable { tried } => DialError::Unreachable {
                tried,
                last_error: failed.last_io,
            },
            RaceError::Lookup(_) => DialError::Unreachable {
                tried: Vec::new(),
                last_error: failed.last_io,
            },
        })
}

/// Where a request goes: the server it connects to and names in TLS.
pub(crate) struct Server<'a> {
    /// Its host name or IP address, without brackets.
    pub(crate) host: &'a str,
    /// Its port.
    pub(crate) port: u16,
    /// Whether it speaks plain HTTP rather than HTTPS.
    pub(crate) plain: bool,
}

/// An Operator-configured endpoint the engine connects to on its own
/// behalf, the second egress class (ADR 0017): no run's domain policy,
/// private ranges or certificate exception applies to it. Its kind is a row
/// of `egress`'s `CONFIGURED_KINDS`. A Plugin's `net.fetch` goes the same
/// way to a destination checked as a page's, under the run's domain policy
/// (ADR 0033), and takes no certificate exception either.
pub(crate) struct ConfiguredEndpoint<'a> {
    /// Its kind.
    pub(crate) kind: ConfiguredKind,
    /// The egress class it is judged under: [`Gate::Endpoint`] with what
    /// the Operator policy lets it reach, but for a Plugin's destination.
    pub(crate) gate: Gate<'a>,
    /// The `resolve` setting.
    pub(crate) resolve: &'a HostMapping,
    /// What its certificate may chain to beside Mozilla's roots: the
    /// authorities `tls.trusted_cas` lists for its own domain.
    pub(crate) trust: &'a Trust,
    /// The client certificates `tls.client_certificates` lists for the
    /// endpoints, of which its host's is presented when it asks for one;
    /// none for a connection nobody configured.
    pub(crate) presenting: Option<&'a ClientCertificates>,
    /// What the race waits on.
    pub(crate) clock: Clock,
    /// The race's delays.
    pub(crate) delays: Delays,
}

/// Why an Operator-configured endpoint got no request.
#[derive(Debug)]
pub(crate) enum EndpointFailure {
    /// The egress policy refused it before any connection: its scheme, or
    /// an address `egress.no_private_endpoints` refuses.
    Refused(Refused),
    /// It was sent and got no answer.
    Failed(Failure),
}

impl ConfiguredEndpoint<'_> {
    /// Sends `request`, whose URI is the endpoint's absolute URL, once the
    /// egress policy allows it, and answers its head; its body arrives
    /// through [`Response::chunk`]. Its [`Gate`] judges the URL before any
    /// lookup, then every address its host stands for before any
    /// connection, which tries only those; an invalid certificate ends it
    /// with `certificate_invalid` whatever `tls.accept_invalid_certs`
    /// lists.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes any connection it opened.
    pub(crate) async fn send<B: RequestBody>(
        &self,
        request: Request<B>,
    ) -> Result<Response, EndpointFailure> {
        let url = request.uri().to_string();
        self.send_at(&url, request).await
    }

    /// Sends `request` to `url`, an absolute URL as it was given, which
    /// its gate parses and judges: the request's own URI is replaced by
    /// the path and query of the URL as the parser leaves it. As
    /// [`Self::send`] otherwise.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes any connection it opened.
    pub(crate) async fn send_at<B: RequestBody>(
        &self,
        url: &str,
        request: Request<B>,
    ) -> Result<Response, EndpointFailure> {
        self.send_at_gated(url, request, self.gate).await
    }

    /// Sends `request` once `gate` allows its URL and resolved addresses
    /// (ADR 0017): used by `filter_lists.extra` URLs set in a Recipe or Run
    /// with [`Gate::Session`] (ADR 0047), to which no Operator-endpoint client
    /// certificate is presented.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes any connection it opened.
    pub(crate) async fn send_gated<B: RequestBody>(
        &self,
        request: Request<B>,
        gate: Gate<'_>,
    ) -> Result<Response, EndpointFailure> {
        let url = request.uri().to_string();
        self.send_at_gated(&url, request, gate).await
    }

    async fn send_at_gated<B: RequestBody>(
        &self,
        url: &str,
        mut request: Request<B>,
        gate: Gate<'_>,
    ) -> Result<Response, EndpointFailure> {
        let failed = |failure| EndpointFailure::Failed(failure);
        let passed = gate
            .pass(url, async |host, port| {
                let server = Server {
                    host,
                    port,
                    plain: true,
                };
                addresses(&server, self.resolve).await
            })
            .await
            .map_err(|stopped| match stopped {
                Stopped::Refused(refused) | Stopped::AddressRefused(refused) => {
                    EndpointFailure::Refused(refused)
                }
                Stopped::Unresolved(failure) => failed(failure),
            })?;
        let url = &passed.url;
        let plain = url.scheme() == "http";
        let host = match url.host() {
            Some(Host::Ipv6(address)) => address.to_string(),
            Some(host) => host.to_string(),
            None => return Err(failed(Failure::ServerName)),
        };
        let port = url
            .port_or_known_default()
            .ok_or(failed(Failure::ServerName))?;
        let authority = match url.port() {
            Some(port) => format!("{}:{port}", url.host_str().unwrap_or_default()),
            None => url.host_str().unwrap_or_default().to_owned(),
        };
        let path = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_owned(),
        };
        *request.uri_mut() = path.parse().map_err(|_| failed(Failure::ServerName))?;
        let authority = hyper::header::HeaderValue::from_str(&authority)
            .map_err(|_| failed(Failure::ServerName))?;
        request.headers_mut().insert(hyper::header::HOST, authority);
        let server = Server {
            host: &host,
            port,
            plain,
        };
        tracing::debug!(
            kind = self.kind.classed().name,
            "connecting to a configured destination"
        );
        let presenting = match gate {
            Gate::Session { .. } => None,
            Gate::Endpoint(_) | Gate::PluginEndpoint(_) => self.presenting,
        };
        let network = Network {
            resolve: self.resolve,
            trust: self.trust,
            presenting,
            clock: self.clock,
            delays: self.delays,
        };
        send_to(&server, &passed.addresses, request, &network)
            .await
            .map_err(failed)
    }
}

/// What the machine's settings let every Operator-configured endpoint
/// reach and trust: `egress.no_private_endpoints`, `network.resolve`,
/// `tls.trusted_cas`, the race's delays and `network.max_body_size`, which
/// caps every reply as each endpoint's own limit does, with the blocking
/// threads its `tls.trusted_cas` files are read on, and the client
/// certificates `tls.client_certificates` lists for the endpoints. Each
/// endpoint's module holds one and sends through it with its own kind.
#[derive(Clone, Debug)]
pub(crate) struct EndpointSettings {
    policy: EndpointPolicy,
    page_policy: Option<crate::egress::Policy>,
    resolve: HostMapping,
    trusted_cas: TrustedCas,
    cached_trust: Arc<tokio::sync::OnceCell<Trust>>,
    client_certificates: ClientCertificates,
    blocking: BlockingThreads,
    clock: Clock,
    delays: Delays,
    max_body_size: u64,
}

/// Why an Operator-configured endpoint gave no whole answer.
#[derive(Debug)]
pub enum WholeFailure {
    /// The egress policy refused it before any connection.
    Refused(Refused),
    /// Its certificate failed verification, so nothing was sent.
    CertificateInvalid(CertificateInvalid),
    /// The client certificate listed for its host cannot be presented, so
    /// nothing was sent.
    ClientCertificate(ClientCertificateFailure),
    /// No answer, or a connection that broke.
    Network,
    /// The answer was longer than the caller's limit. Its status line came
    /// first, so a caller that reads only the status can still act on it.
    TooLong {
        /// The status the endpoint answered with.
        status: StatusCode,
    },
}

impl WholeFailure {
    /// The failure of an endpoint the policy allowed: a certificate's or a
    /// client certificate's, else the network's.
    fn of(failure: Failure) -> Self {
        match failure {
            Failure::CertificateInvalid(invalid) => Self::CertificateInvalid(invalid),
            Failure::ClientCertificate(failure) => Self::ClientCertificate(failure),
            Failure::ServerName | Failure::Network => Self::Network,
        }
    }
}

impl EndpointSettings {
    /// The settings `settings`, the machine's resolved ones, give, whose
    /// `tls.trusted_cas` files are read on `blocking` (issue 2106), with no
    /// client certificate.
    pub(crate) fn of(settings: &Resolved, clock: Clock, blocking: BlockingThreads) -> Self {
        Self {
            policy: EndpointPolicy::of(settings),
            page_policy: None,
            resolve: HostMapping::of(settings),
            trusted_cas: TrustedCas::of(settings),
            cached_trust: Arc::new(tokio::sync::OnceCell::new()),
            client_certificates: ClientCertificates::default(),
            blocking,
            clock,
            delays: Delays::of(settings),
            max_body_size: Limits::of(settings).max_body_size,
        }
    }

    /// Switches this endpoint to `policy` while staying under
    /// [`Gate::Endpoint`] (never applying a page's `domain_policy`, ADR 0017).
    pub(crate) fn with_policy(mut self, policy: EndpointPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Strict fail-closed settings without a resolved settings snapshot:
    /// refuses all private/loopback/link-local/metadata endpoints and trusts
    /// only default roots.
    pub(crate) fn strict(clock: Clock, blocking: BlockingThreads) -> Self {
        Self {
            policy: EndpointPolicy::new(true),
            page_policy: None,
            resolve: HostMapping::default(),
            trusted_cas: TrustedCas::default(),
            cached_trust: Arc::new(tokio::sync::OnceCell::new()),
            client_certificates: ClientCertificates::default(),
            blocking,
            clock,
            delays: Delays::default(),
            max_body_size: goodfetch_protocol::response_limits::DEFAULT_MAX_BODY_SIZE,
        }
    }

    /// Switches this endpoint to the `PageReachable` egress class under
    /// `policy`, used when the endpoint URL itself was supplied by a Run or
    /// Recipe layer (ADRs 0017 and 0043).
    pub(crate) fn with_page_policy(mut self, policy: crate::egress::Policy) -> Self {
        self.page_policy = Some(policy);
        self
    }

    /// Judges `url`, an endpoint's absolute URL, before any lookup, as a
    /// configuration is checked: its scheme, and for a host written as an
    /// address, that address under `egress.no_private_endpoints`. A host
    /// written as a name is judged again, with its addresses, at each
    /// connection.
    ///
    /// # Errors
    ///
    /// [`Refused`] for a scheme other than HTTP's or an address the policy
    /// refuses.
    pub(crate) fn judge(&self, url: &str) -> Result<(), Refused> {
        let judged = Gate::Endpoint(self.policy).judge(url)?;
        if let (Some(address), Some(port)) = (judged.host().parse::<IpAddr>().ok(), judged.port()) {
            judged.addresses(&[SocketAddr::new(address, port)])?;
        }
        Ok(())
    }

    /// Judges `host` on `port`, resolving its addresses when
    /// `egress.no_private_endpoints` is on so non-HTTP drivers (databases,
    /// object storage, FTP/SFTP) refuse hostnames that resolve to private or
    /// loopback addresses before connecting (ADR 0017).
    ///
    /// # Errors
    ///
    /// [`WholeFailure::Refused`] when the host or any resolved address is
    /// refused; [`WholeFailure::Network`] when resolution fails while
    /// `egress.no_private_endpoints` is on.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future abandons the lookup without opening a connection.
    pub(crate) async fn judge_host(
        &self,
        named: &str,
        host: &str,
        port: u16,
    ) -> Result<(), WholeFailure> {
        let judged = Gate::Endpoint(self.policy)
            .judge_host(host, named)
            .map_err(WholeFailure::Refused)?;
        if !self.policy.no_private_endpoints() {
            return Ok(());
        }
        let server = Server {
            host: judged.lookup_name(),
            port,
            plain: true,
        };
        let found = addresses(&server, &self.resolve)
            .await
            .map_err(WholeFailure::of)?;
        judged.addresses(&found).map_err(WholeFailure::Refused)?;
        Ok(())
    }

    /// The same settings, presenting to each endpoint the client
    /// certificate `certificates` lists for its host.
    pub(crate) fn presenting(self, certificates: ClientCertificates) -> Self {
        Self {
            client_certificates: certificates,
            ..self
        }
    }

    /// Sends `request`, whose URI is the endpoint's absolute URL, to an
    /// endpoint of `kind`, and answers its whole answer, at most `limit`
    /// bytes of body and at most `network.max_body_size`.
    ///
    /// # Errors
    ///
    /// [`WholeFailure`] when the policy refused the endpoint, its
    /// certificate failed, the client certificate listed for its host
    /// cannot be presented, or it gave no whole answer within both limits.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes the connection it opened.
    pub(crate) async fn send_whole(
        &self,
        kind: ConfiguredKind,
        request: Request<Bytes>,
        limit: usize,
    ) -> Result<hyper::Response<Bytes>, WholeFailure> {
        let url = request.uri().to_string();
        let trust = self.trust().await;
        let gate = match self.page_policy.as_ref() {
            Some(policy) => Gate::Session {
                policy,
                kind: crate::egress::RequestKind::Fetch,
            },
            None => Gate::Endpoint(self.policy),
        };
        self.send_whole_through(kind, gate, trust, &url, request, limit)
            .await
    }

    /// What the machine's settings let every Operator-configured endpoint
    /// reach.
    pub(crate) fn policy(&self) -> EndpointPolicy {
        self.policy
    }

    /// The clock these settings wait on.
    pub(crate) fn clock(&self) -> Clock {
        self.clock
    }

    /// Sends `request` to `url`, as it was given, through `gate`, trusting
    /// `trust`, which [`Self::trust`] read, and answers as
    /// [`Self::send_whole`]: a Plugin's `net.fetch` (ADR 0033), whose
    /// destination [`Gate::Session`] judges as a page's, to which no client
    /// certificate is presented, or [`Gate::PluginEndpoint`] as an
    /// Operator-configured endpoint's.
    ///
    /// # Errors
    ///
    /// As [`Self::send_whole`].
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes the connection it opened.
    pub(crate) async fn send_whole_through(
        &self,
        kind: ConfiguredKind,
        gate: Gate<'_>,
        trust: &Trust,
        url: &str,
        request: Request<Bytes>,
        limit: usize,
    ) -> Result<hyper::Response<Bytes>, WholeFailure> {
        let presenting = match gate {
            Gate::Session { .. } => None,
            Gate::Endpoint(_) | Gate::PluginEndpoint(_) => Some(&self.client_certificates),
        };
        let endpoint = ConfiguredEndpoint {
            kind,
            gate,
            resolve: &self.resolve,
            trust,
            presenting,
            clock: self.clock,
            delays: self.delays,
        };
        let mut answer = endpoint
            .send_at(url, request.map(Full::new))
            .await
            .map_err(|failure| match failure {
                EndpointFailure::Refused(refused) => WholeFailure::Refused(refused),
                EndpointFailure::Failed(failure) => WholeFailure::of(failure),
            })?;
        let limit = limit.min(usize::try_from(self.max_body_size).unwrap_or(usize::MAX));
        let mut body = Vec::new();
        while let Some(bytes) = answer.chunk().await.map_err(|_| WholeFailure::Network)? {
            if body.len() + bytes.len() > limit {
                return Err(WholeFailure::TooLong {
                    status: answer.status,
                });
            }
            body.extend_from_slice(&bytes);
        }
        let mut response = hyper::Response::new(Bytes::from(body));
        *response.status_mut() = answer.status;
        *response.headers_mut() = answer.headers;
        Ok(response)
    }

    /// A TCP connection to `host` on `port`, an endpoint of `kind` that
    /// speaks no HTTP, such as an SMTP server, once the egress policy allows
    /// it: the host judged before any lookup and every address it stands
    /// for before any connection, which tries only those, raced under
    /// RFC 8305. A refusal names `named`, the endpoint as its setting
    /// writes it.
    ///
    /// # Errors
    ///
    /// [`WholeFailure::Refused`] when the policy refused the host or an
    /// address; [`WholeFailure::Network`] when it has no address or none
    /// connected.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes every attempt in flight.
    pub(crate) async fn connect(
        &self,
        kind: ConfiguredKind,
        named: &str,
        host: &str,
        port: u16,
    ) -> Result<TcpStream, WholeFailure> {
        self.connect_through(kind, Gate::Endpoint(self.policy), named, host, port, true)
            .await
    }

    /// Judges `host`, resolves its addresses through `self.resolve` / DNS, and
    /// judges every resolved address under `gate` without opening any socket
    /// (ADR 0017; used before starting a `direct` Plugin, ADR 0033).
    ///
    /// # Errors
    ///
    /// [`WholeFailure::Refused`] when `gate` refuses the host or any resolved
    /// address; [`WholeFailure::Network`] when resolution fails.
    pub(crate) async fn check_host(
        &self,
        gate: Gate<'_>,
        named: &str,
        host: &str,
        port: u16,
    ) -> Result<Vec<SocketAddr>, WholeFailure> {
        let judged = gate
            .judge_host(host, named)
            .map_err(WholeFailure::Refused)?;
        let server = Server {
            host: judged.lookup_name(),
            port,
            plain: true,
        };
        let found = addresses(&server, &self.resolve)
            .await
            .map_err(WholeFailure::of)?;
        judged.addresses(&found).map_err(WholeFailure::Refused)?;
        Ok(found)
    }

    /// Resolves `host` and checks every resolved address through `gate`; when
    /// `dial` is true, connects via Happy Eyeballs to the validated addresses.
    /// When `dial` is false, stops after validation and returns
    /// `Err(WholeFailure::Network)` so callers can enforce higher-level
    /// allowlists (such as `net.connect`'s endpoint/target restriction) after
    /// running the canonical SSRF checks without opening any socket.
    pub(crate) async fn connect_through(
        &self,
        kind: ConfiguredKind,
        gate: Gate<'_>,
        named: &str,
        host: &str,
        port: u16,
        dial: bool,
    ) -> Result<TcpStream, WholeFailure> {
        let judged = gate
            .judge_host(host, named)
            .map_err(WholeFailure::Refused)?;
        let server = Server {
            host: judged.lookup_name(),
            port,
            plain: true,
        };
        let found = addresses(&server, &self.resolve)
            .await
            .map_err(WholeFailure::of)?;
        judged.addresses(&found).map_err(WholeFailure::Refused)?;
        if !dial {
            return Err(WholeFailure::Network);
        }
        tracing::debug!(
            kind = kind.classed().name,
            "connecting to an Operator-configured endpoint"
        );
        race_addresses(
            judged.host(),
            &found,
            self.clock,
            self.delays,
            &DialOptions::default(),
        )
        .await
        .map(|won| won.connection)
        .map_err(|_| WholeFailure::Network)
    }

    /// TLS over `tcp`, a connection [`Self::connect`] opened to `host`,
    /// offering no ALPN protocol: the host's certificate verified as an
    /// HTTPS endpoint's is, and the client certificate listed for it
    /// presented.
    ///
    /// # Errors
    ///
    /// [`WholeFailure`] when the certificate failed, the client certificate
    /// cannot be presented, or the handshake broke.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes the connection.
    pub(crate) async fn secure(
        &self,
        host: &str,
        tcp: TcpStream,
    ) -> Result<tokio_rustls::client::TlsStream<TcpStream>, WholeFailure> {
        let server_name =
            ServerName::try_from(host.to_owned()).map_err(|_| WholeFailure::Network)?;
        let trust = self.trust().await;
        let network = Network {
            resolve: &self.resolve,
            trust,
            presenting: Some(&self.client_certificates),
            clock: self.clock,
            delays: self.delays,
        };
        handshake(server_name, host, tcp, &network, Alpn::Unnamed)
            .await
            .map_err(WholeFailure::of)
    }

    /// Pre-loads and caches `tls.trusted_cas` once on the blocking threads so
    /// subsequent requests perform zero CA file opens (ADR 0140 `F6.opens`).
    pub(crate) async fn preload_trust(&self) {
        let _ = self.trust().await;
    }

    /// The trust of the endpoint's certificate: the authorities
    /// `tls.trusted_cas` lists for each domain, read at most once on its
    /// blocking threads and shared across clones; a file that cannot be read
    /// is logged and trusts nothing.
    pub(crate) async fn trust(&self) -> &Trust {
        self.cached_trust
            .get_or_init(|| async {
                let listed = self.trusted_cas.clone();
                self.blocking.run(move || listed.read_files()).await
            })
            .await
    }
}

/// Why a request got no answer.
#[derive(Debug)]
pub enum Failure {
    /// The host is no name TLS can verify.
    ServerName,
    /// No answer, or a connection that broke.
    Network,
    /// The host's certificate failed verification, so nothing was sent:
    /// `certificate_invalid`.
    CertificateInvalid(CertificateInvalid),
    /// The client certificate listed for the host cannot be presented, so
    /// no handshake started.
    ClientCertificate(ClientCertificateFailure),
}

/// A request's body: none for a GET, its bytes for an endpoint's POST.
pub(crate) trait RequestBody:
    hyper::body::Body<Data = Bytes, Error: Into<Box<dyn std::error::Error + Send + Sync>>>
    + Send
    + 'static
{
}

impl<B> RequestBody for B where
    B: hyper::body::Body<Data = Bytes, Error: Into<Box<dyn std::error::Error + Send + Sync>>>
        + Send
        + 'static
{
}

/// The task that drives one connection, plain or over TLS, until it ends.
type Connection = Pin<Box<dyn Future<Output = hyper::Result<()>> + Send>>;

#[expect(
    clippy::disallowed_types,
    reason = "the engine's own HTTP client opens its outbound sockets, which the Simulation never carries (ADR 0060)"
)]
pub(crate) type TcpStream = tokio::net::TcpStream;

/// An answer whose body is still arriving.
pub struct Response {
    /// Its status.
    pub(crate) status: StatusCode,
    /// Its `Content-Length`, when it gave a number.
    pub(crate) content_length: Option<u64>,
    /// Its headers.
    pub(crate) headers: hyper::HeaderMap,
    body: Incoming,
    connection: Connection,
    connection_done: bool,
}

impl std::fmt::Debug for Response {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Response")
            .field("status", &self.status)
            .field("content_length", &self.content_length)
            .finish_non_exhaustive()
    }
}

impl Response {
    /// Its status code.
    pub fn status(&self) -> u16 {
        self.status.as_u16()
    }

    /// The body's next bytes; `None` once it ended.
    ///
    /// # Errors
    ///
    /// [`Failure::Network`] when the connection broke.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no bytes already received.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, Failure> {
        loop {
            tokio::select! {
                frame = self.body.frame() => {
                    match frame {
                        None => return Ok(None),
                        Some(Err(_)) => return Err(Failure::Network),
                        Some(Ok(frame)) => {
                            if let Ok(bytes) = frame.into_data() {
                                return Ok(Some(bytes));
                            }
                        }
                    }
                }
                ended = &mut self.connection, if !self.connection_done => {
                    self.connection_done = true;
                    if ended.is_err() {
                        return Err(Failure::Network);
                    }
                }
            }
        }
    }
}

/// Sends `request` to `server`, over HTTPS unless the server is plain, and
/// answers its head; its body arrives through [`Response::chunk`].
///
/// # Cancel safety
///
/// Dropping the future closes any connection it opened.
pub(crate) async fn send<B: RequestBody>(
    server: &Server<'_>,
    request: Request<B>,
    network: &Network<'_>,
) -> Result<Response, Failure> {
    let found = addresses(server, network.resolve).await?;
    send_to(server, &found, request, network).await
}

/// Sends `request` to `server` at one of `found`, its addresses, over
/// HTTPS ([`open_tls`]) unless the server is plain, and answers its head.
///
/// # Cancel safety
///
/// Dropping the future closes any connection it opened.
async fn send_to<B: RequestBody>(
    server: &Server<'_>,
    found: &[SocketAddr],
    request: Request<B>,
    network: &Network<'_>,
) -> Result<Response, Failure> {
    let (mut sender, mut connection) = if server.plain {
        let tcp = open(server, found, network).await?;
        let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
            .await
            .map_err(|_| Failure::Network)?;
        (sender, Box::pin(connection) as Connection)
    } else {
        let tls = open_tls(server, found, network).await?;
        let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
            .await
            .map_err(|_| Failure::Network)?;
        (sender, Box::pin(connection) as Connection)
    };
    let mut connection_done = false;
    let head = {
        let sent = sender.send_request(request);
        tokio::pin!(sent);
        loop {
            tokio::select! {
                answered = &mut sent => break answered.map_err(|_| Failure::Network)?,
                ended = &mut connection, if !connection_done => {
                    connection_done = true;
                    if ended.is_err() {
                        return Err(Failure::Network);
                    }
                }
            }
        }
    };
    let content_length = head
        .headers()
        .get(hyper::header::CONTENT_LENGTH)
        .and_then(|length| length.to_str().ok())
        .and_then(|length| length.parse().ok());
    let headers = head.headers().clone();
    Ok(Response {
        status: head.status(),
        content_length,
        headers,
        body: head.into_body(),
        connection,
        connection_done,
    })
}

/// A TLS connection to `server` at one of `found`, its certificate
/// verified under the network's trust before anything is sent, presenting
/// the client certificate listed for its host, whose key is resolved once
/// the connection is open, right before the handshake.
///
/// # Cancel safety
///
/// Dropping the future closes any connection it opened.
async fn open_tls(
    server: &Server<'_>,
    found: &[SocketAddr],
    network: &Network<'_>,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, Failure> {
    let server_name =
        ServerName::try_from(server.host.to_owned()).map_err(|_| Failure::ServerName)?;
    let tcp = open(server, found, network).await?;
    handshake(server_name, server.host, tcp, network, Alpn::Http1).await
}

/// What a TLS handshake offers in ALPN.
#[derive(Clone, Copy)]
enum Alpn {
    /// HTTP/1.1 alone.
    Http1,
    /// Nothing: a protocol with no ALPN name, such as SMTP.
    Unnamed,
}

/// The TLS handshake on `tcp` with `host`, named `server_name`, its
/// certificate verified under the network's trust before anything is sent,
/// presenting the client certificate listed for the host, whose key is
/// resolved right before the handshake.
///
/// # Cancel safety
///
/// Dropping the future closes the connection.
async fn handshake(
    server_name: ServerName<'static>,
    host: &str,
    tcp: TcpStream,
    network: &Network<'_>,
    alpn: Alpn,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, Failure> {
    let client = match network.presenting {
        Some(listed) => listed
            .for_host(host)
            .await
            .map_err(Failure::ClientCertificate)?,
        None => None,
    };
    let mut config = network.trust.client_config(network.clock, client);
    if matches!(alpn, Alpn::Unnamed) {
        config.alpn_protocols.clear();
    }
    tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(server_name, tcp)
        .await
        .map_err(|error| {
            tls::certificate_invalid(&error, host)
                .map_or(Failure::Network, Failure::CertificateInvalid)
        })
}

/// A connection to `server` at one of `found`, its addresses.
async fn open(
    server: &Server<'_>,
    found: &[SocketAddr],
    network: &Network<'_>,
) -> Result<TcpStream, Failure> {
    race_addresses(
        server.host,
        found,
        network.clock,
        network.delays,
        &DialOptions::default(),
    )
    .await
    .map(|won| won.connection)
    .map_err(|_| Failure::Network)
}

/// One TCP connection attempt to `address` applying `options` (keepalive,
/// Linux user timeout, bound network device, local address, and `TCP_NODELAY`).
#[expect(
    clippy::disallowed_types,
    reason = "the engine's own HTTP client opens its outbound sockets, which the Simulation never carries (ADR 0060)"
)]
async fn dial_socket(address: SocketAddr, options: &DialOptions) -> io::Result<TcpStream> {
    let socket = if address.is_ipv4() {
        tokio::net::TcpSocket::new_v4()?
    } else {
        tokio::net::TcpSocket::new_v6()?
    };
    let sock_ref = socket2::SockRef::from(&socket);
    if let Some(keepalive) = &options.keepalive
        && let Err(error) = sock_ref.set_tcp_keepalive(keepalive)
    {
        tracing::warn!(%error, "the connection's TCP keepalive could not be set");
    }
    #[cfg(target_os = "linux")]
    if let Some(user_timeout) = options.user_timeout
        && let Err(error) = sock_ref.set_tcp_user_timeout(Some(user_timeout))
    {
        tracing::warn!(%error, "the connection's TCP user timeout could not be set");
    }
    options.device.bind(&sock_ref, address)?;
    if let Some(local) = options.local_address(family_of(address.ip())) {
        socket.bind(SocketAddr::new(local, 0))?;
    }
    let stream = socket.connect(address).await?;
    if options.nodelay
        && let Err(error) = stream.set_nodelay(true)
    {
        tracing::debug!(%error, "could not enable TCP_NODELAY on outbound socket");
    }
    Ok(stream)
}

/// The addresses of `host` on `port`, as the engine itself resolves it
/// before connecting: its literal address (an IPv6 one without brackets),
/// the `resolve` mapping's, or the system resolver's, its zone ID
/// included. A Borrowed browser resolves names itself, so the engine
/// judges these for each of its requests at interception (ADR 0056), and a
/// `cdp_url` before connecting to it.
///
/// # Errors
///
/// [`Failure::Network`] when the name has no address.
///
/// # Cancel safety
///
/// Dropping the future abandons the lookup; nothing is kept.
pub async fn lookup(
    host: &str,
    port: u16,
    resolve: &HostMapping,
) -> Result<Vec<SocketAddr>, Failure> {
    let server = Server {
        host,
        port,
        plain: true,
    };
    addresses(&server, resolve).await
}

/// `server`'s addresses on its port: its literal address, the `resolve`
/// mapping's, or the system resolver's on a thread of the lookup pool
/// ([`tasks::system_lookup`], #2870), each as the resolver gives it, its
/// zone ID included.
async fn addresses(server: &Server<'_>, resolve: &HostMapping) -> Result<Vec<SocketAddr>, Failure> {
    let on_port = |address: &IpAddr| SocketAddr::new(*address, server.port);
    if let Some(fixed) = resolve.fixed(server.host) {
        return Ok(fixed.iter().map(on_port).collect());
    }
    let found = tasks::system_lookup(server.host, server.port)
        .await
        .map_err(|_| Failure::Network)?;
    if found.is_empty() {
        return Err(Failure::Network);
    }
    Ok(found)
}
