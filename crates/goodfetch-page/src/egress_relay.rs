//! The egress relay (ADRs 0017, 0042, 0044 and 0089; spec #564): every
//! browser Session the engine launches reaches the network through a
//! loopback HTTP proxy of its own while `security.raw_cdp_egress_proxy` is
//! on, its default. A browser resolves names itself, so the interception's
//! check of a request cannot hold the address its connection then uses;
//! the relay resolves each name itself and judges every answer before it
//! connects to those addresses alone, so an answer that changes in between
//! (DNS rebinding) reaches nothing, and a raw CDP client or a Lent page
//! that switches interception off, a WebSocket and WebRTC over TCP are held
//! at the network layer too, with no relaunch. The domain policy is judged
//! there again, for the connections no interception sees.
//!
//! Size: one concern, the per-Session loopback egress relay lifecycle,
//! credentials, TLS termination handle, and refusal/outcome recording.
//!
//! [`EgressRelay::endpoint`] is `relay_for(session)`: a loopback address
//! and the Session's own credentials, which the engine's interception
//! gives the browser when it asks (Chromium's `Fetch.authRequired`), so no
//! other local process can use the relay: a connection without them gets
//! a `407` and no relayed byte. The relay tunnels (`CONNECT`) and forwards
//! absolute-form HTTP requests ([`serve`]), leaving the bytes, the TLS
//! handshake among them, unchanged; it notes the browser's ClientHello as
//! it passes, which its own look at a certificate the browser refused
//! sends again, so the site sees the browser's fingerprint alone. A
//! Session with an upstream proxy is chained through it, its credentials
//! sent by the relay; the address check runs before anything goes to the
//! proxy. Every refusal is recorded in the Run trace as a request that
//! failed, and kept for the call whose navigation it failed.
//!
//! A Session with local addresses (ADR 0044) goes through its relay
//! whatever `security.raw_cdp_egress_proxy` says: each connection the
//! relay opens, to a site or to the upstream proxy, leaves from the
//! Session's address of its family, and each name it resolves is asked
//! through the engine's own resolver from that address, so nothing the
//! browser sends reveals the machine's other addresses.
//!
//! A host the Run lists for an invalid-certificate exception (ADR 0042)
//! is terminated instead ([`terminate`]): the relay presents the browser a
//! leaf of the Run's in-memory [`authority`], which Chromium trusts by its
//! key's hash, and connects upstream through BoringSSL with the browser's
//! own ClientHello, under the Run's pins. Each host it terminated is
//! recorded once in the Run's Provenance with the Session's relay, the
//! exception it passed through and the key the host presented; a pin that
//! changed stops the host with `certificate_changed` before any byte of the
//! browser's goes up.
#![expect(
    clippy::disallowed_types,
    reason = "the egress relay opens its own loopback listener and its connections out, in this module only (ADR 0060)"
)]

pub(crate) mod answers;
pub(crate) mod application_settings;
pub(crate) mod authority;
pub(crate) mod capture;
pub(crate) mod client_hello;
pub(crate) mod cookies;
pub mod deadlines;
pub(crate) mod head;
pub(crate) mod leg;
pub(crate) mod message;
pub(crate) mod serve;
pub(crate) mod terminate;

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::OnceLock;

use crate::sync::{AtomicU64, Mutex, MutexGuard, Ordering};
use std::time::Duration;

use data_encoding::BASE64;
use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::dns::{Dns, HostMapping};
use goodfetch_engine::egress::{EndpointPolicy, Gate, Policy, Refused};
use goodfetch_engine::endpoint::{REFUSAL_TARGET, Refusals, new_token};
use goodfetch_engine::http_client::{self, LocalBinding};
use goodfetch_engine::known_certificates::ExceptionKind;
use goodfetch_engine::local_addresses::SessionAddresses;
use goodfetch_engine::net_error::NetError;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_trace::{RequestLog, RunTrace};
use goodfetch_engine::runs::outcome::record_outcome;
use goodfetch_engine::settings::{Resolved as ResolvedSettings, RunSettings};
use goodfetch_engine::tasks;
use goodfetch_engine::tls::{
    CertificateExceptions, CertificateInvalid, ClientCertificates, Examiner, ExceptionUsed, Trust,
};
use goodfetch_protocol::audit::{Listener, RefusalReason};
use goodfetch_protocol::jsonrpc::ErrorData;
use goodfetch_protocol::page::RequestFailed;
use goodfetch_protocol::security::SECURITY_RAW_CDP_EGRESS_PROXY;
use goodfetch_protocol::settings::TIMEOUT_NAVIGATION;
use serde_json::json;
use tokio::io::AsyncWriteExt as _;
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::{CancellationToken, DropGuard};

use self::answers::USERNAME;
use self::application_settings::ApplicationSettings;
use self::authority::Authority;
use self::client_hello::ClientHello;
use self::leg::Leg;
use self::serve::{Met, Network, Observe, ProxyRefused, Relaying, Resolved, Unreached, Upstream};
use self::terminate::{Stop, Terminating};

/// The most refusals a relay keeps for the calls that wait on them.
const KEPT_REFUSALS: usize = 64;

/// The most ClientHello messages a relay keeps, the latest of each
/// authority, for its own look at a certificate the browser refused.
const KEPT_CLIENT_HELLOS: usize = 64;

/// The relay of one Session: its loopback address and credentials, closed
/// with every connection it relays when dropped or when its Session ends,
/// with its Run or before.
pub(crate) struct EgressRelay {
    address: SocketAddr,
    password: String,
    authorization: String,
    record: Arc<Record>,
    /// What it terminates, when the Run lists a certificate exception.
    terminating: Option<Arc<Terminating>>,
    /// The authorities the Run trusts by domain.
    trust: Trust,
    /// The ALPS payload of the Run's browser build.
    application_settings: Arc<ApplicationSettings>,
    /// The per-host decision on a certificate the browser refused, made
    /// on its first use.
    examiner: OnceLock<Examiner>,
    /// The Run's Clock, at whose time the examiner judges a certificate.
    clock: Clock,
    /// The local addresses its connections leave from, when the Session
    /// has them.
    local: Option<SessionAddresses>,
    /// Primed once per Session's browser context when a clean page skips
    /// `Fetch.enable`, so the browser caches the relay's credentials (#1895).
    auth_primed: tokio::sync::OnceCell<()>,
    _closed_when_dropped: DropGuard,
}

/// A Session's local addresses at its relay (ADR 0044): the address of
/// each family its connections bind, the network device its sockets bind when
/// `egress.local_addresses` names an interface (resolved once on a blocking
/// thread), and the engine's resolution, whose queries the relay sends from
/// them.
pub(crate) struct Local {
    pub(crate) addresses: SessionAddresses,
    pub(crate) device: goodfetch_engine::local_addresses::Device,
    pub(crate) dns: Dns,
}

/// What a Session's relay takes of its Run's TLS settings (ADR 0042): the
/// Run's authority, when it lists an exception, trusted CA or client
/// certificate, its exceptions, the authorities its `tls.trusted_cas` trusts,
/// and the client certificates `tls.client_certificates` lists.
pub(crate) struct RelayTls {
    pub(crate) authority: Option<Arc<Authority>>,
    pub(crate) exceptions: CertificateExceptions,
    pub(crate) trust: Trust,
    pub(crate) client_certificates: ClientCertificates,
    /// The ALPS payload of the Run's browser build, captured when it was
    /// pinned, which the relay's own handshakes send.
    pub(crate) application_settings: Arc<ApplicationSettings>,
}

/// Chromium's network error name for a malformed HTTP response head
/// (ADRs 0067 and 0118).
pub(crate) const INVALID_HTTP_RESPONSE: &str = "net::ERR_INVALID_HTTP_RESPONSE";

/// A connection the relay refused or stopped before any byte of the
/// browser's left for its site, or whose malformed response head was rejected
/// before any byte reached the browser, kept for the call whose load it failed.
#[derive(Clone, Debug)]
pub(crate) enum Refusal {
    /// The egress policy refused it.
    Egress(Refused),
    /// The terminating mode stopped it on its certificate.
    Certificate(Stop),
    /// The site's HTTP/1.x response head was malformed (e.g. bare CR, NUL,
    /// missing colon, or conflicting `Content-Length`) and was rejected before
    /// any byte reached the browser (ADRs 0067 and 0118).
    InvalidResponse { url: String },
}

impl Refusal {
    /// The failure the call that waited for the load answers with.
    pub(crate) fn error(&self) -> CallError {
        match self {
            Self::Egress(refused) => refused.error(),
            Self::Certificate(Stop::Changed(changed)) => changed.error(),
            Self::Certificate(Stop::Invalid(invalid)) => invalid.error(),
            Self::Certificate(Stop::ClientCertificate(error)) => error.clone(),
            Self::InvalidResponse { url } => CallError::new(
                &goodfetch_protocol::page::NAVIGATION_FAILED,
                format!("the navigation to {url} failed: {INVALID_HTTP_RESPONSE}"),
                &goodfetch_protocol::page::NavigationFailedDetails {
                    url: Some(url.clone()),
                    error: Some(INVALID_HTTP_RESPONSE.to_owned()),
                },
            ),
        }
    }

    /// The failure as a request's event carries it.
    fn failure(&self) -> ErrorData {
        match self {
            Self::Egress(refused) => refused.failure(),
            Self::Certificate(_) | Self::InvalidResponse { .. } => {
                let error = self.error();
                ErrorData {
                    code: error.code().to_owned(),
                    retryable: error.retryable(),
                    details: error.details().cloned().unwrap_or_default(),
                }
            }
        }
    }
}

/// Why a browser path cannot enforce the raw HTTP/1.x response-head boundary
/// (rejecting bare CR before Chromium parses headers and mutates Session state;
/// ADRs 0067 and 0118, #4911).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnsupportedResponseBoundary {
    /// The page runs on a Borrowed browser that bypasses the engine's egress
    /// relay.
    BorrowedBrowser,
    /// The Session has no egress relay (`security.raw_cdp_egress_proxy: false`).
    NoEgressRelay,
    /// The URL uses `https:` on a host the egress relay passes through as an
    /// opaque TLS tunnel rather than terminating.
    NonTerminatedHttps,
}

impl UnsupportedResponseBoundary {
    /// Human-readable explanation of why the boundary cannot be enforced.
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::BorrowedBrowser => {
                "a Borrowed browser bypasses the egress relay and cannot reject bare CR before Chromium parses response headers"
            }
            Self::NoEgressRelay => {
                "security.raw_cdp_egress_proxy is off, so the Session has no egress relay to inspect raw HTTP response heads before Chromium"
            }
            Self::NonTerminatedHttps => {
                "a non-terminated HTTPS tunnel passes ciphertext directly to Chromium without inspecting raw HTTP/1.x response heads"
            }
        }
    }

    /// The typed `navigation_failed` refusal surfaced when the unsupported
    /// path is explicitly refused.
    pub(crate) fn error(self, url: &str) -> CallError {
        CallError::new(
            &goodfetch_protocol::page::NAVIGATION_FAILED,
            format!(
                "cannot enforce the received-header boundary for {url}: {}",
                self.reason()
            ),
            &goodfetch_protocol::page::NavigationFailedDetails {
                url: Some(url.to_owned()),
                error: Some(INVALID_HTTP_RESPONSE.to_owned()),
            },
        )
    }
}

/// Classifies whether a browser path with `relay` and `borrowed` can enforce
/// the raw HTTP/1.x response-head boundary for `url` before Chromium parses
/// response headers (ADRs 0067 and 0118, #4911).
pub(crate) fn response_head_boundary(
    relay: Option<&EgressRelay>,
    borrowed: bool,
    url: &str,
) -> Result<(), UnsupportedResponseBoundary> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(());
    };
    match parsed.scheme() {
        "http" => {
            if borrowed {
                return Err(UnsupportedResponseBoundary::BorrowedBrowser);
            }
            if relay.is_none() {
                return Err(UnsupportedResponseBoundary::NoEgressRelay);
            }
            Ok(())
        }
        "https" => {
            if borrowed {
                return Err(UnsupportedResponseBoundary::BorrowedBrowser);
            }
            let Some(relay) = relay else {
                return Err(UnsupportedResponseBoundary::NoEgressRelay);
            };
            let host = match parsed.host() {
                Some(url::Host::Ipv6(address)) => address.to_string(),
                Some(host) => host.to_string(),
                None => return Err(UnsupportedResponseBoundary::NonTerminatedHttps),
            };
            if relay.terminates(&host) {
                Ok(())
            } else {
                Err(UnsupportedResponseBoundary::NonTerminatedHttps)
            }
        }
        _ => Ok(()),
    }
}

/// `relay_for(session)`: where the Session's browser connects, and the
/// credentials it gives.
#[derive(Clone, Copy)]
pub(crate) struct RelayEndpoint<'a> {
    pub(crate) address: SocketAddr,
    pub(crate) username: &'a str,
    pub(crate) password: &'a str,
}

/// What tells the Session's upstream proxy what a connection for an
/// authority met.
pub(crate) type MetTold = Box<dyn Fn(&str, Met) + Send + Sync>;

/// How a Session's relay chains through its upstream proxy.
pub(crate) struct Chain {
    /// The protocol the relay speaks to the proxy.
    pub(crate) upstream: Upstream,
    /// The proxy's host and port, or those of the loopback relay that
    /// authenticates to it.
    pub(crate) address: (String, u16),
    /// Whether the relay speaks to the proxy inside TLS, to its host's
    /// name: an `https://` proxy's.
    pub(crate) tls: bool,
    /// Whether a URL goes around the proxy, as `proxy.bypass` says.
    pub(crate) bypasses: Box<dyn Fn(&str) -> bool + Send + Sync>,
    /// Tells the proxy what a connection to it met.
    pub(crate) met: MetTold,
    /// How the proxy's own addresses are judged before each connection to
    /// it, as an Operator-configured endpoint's (ADR 0017); none for the
    /// Session's loopback relay, which the Session's open judged the proxy
    /// behind.
    pub(crate) judged: Option<EndpointPolicy>,
}

/// The most authorities a relay keeps what its connections met for.
const KEPT_OUTCOMES: usize = 64;

/// The longest a relay waits for a connection it opens, to a site or to
/// the Session's upstream proxy, unless the Run's `timeout.navigation` is
/// shorter ([`connect_deadline`]).
const CONNECT_DEADLINE: Duration = Duration::from_secs(10);

/// How long a relay of the Run `run` names waits for a connection it
/// opens: [`CONNECT_DEADLINE`], or half the Run's `timeout.navigation` when
/// that is shorter, so a proxy that never answers fails as the proxy's,
/// with `proxy_unavailable`, before the navigation's own deadline (deep
/// review finding 577-4).
pub(crate) fn connect_deadline(run: &RunIdentity) -> Duration {
    let navigation = Deadline::of_resolved(
        run.settings().map(RunSettings::resolved),
        &TIMEOUT_NAVIGATION,
    )
    .duration();
    CONNECT_DEADLINE.min(navigation / 2)
}

/// The identity and the powers of a Run its Session's relay takes in place
/// of the handle (ADR 0145).
#[derive(Clone)]
pub(crate) struct RunPowers {
    /// The Run's identity, starting its tasks on its Session's owner, whose
    /// end stops them (ADR 0146).
    pub(crate) identity: RunIdentity,
    /// The Run trace, where its refusals and the hosts it terminated go.
    pub(crate) trace: RunTrace,
    /// The user's Audit log, where wrong credentials are recorded.
    pub(crate) refusals: Refusals,
}

/// The latest value of each authority a relay's connections asked for, at
/// most [`KEPT_OUTCOMES`], the oldest dropped first (STYLE.md: every buffer
/// is bounded).
pub(crate) struct ByAuthority<T>(Mutex<VecDeque<(String, T)>>);

impl<T> Default for ByAuthority<T> {
    fn default() -> Self {
        Self(Mutex::new(VecDeque::new()))
    }
}

impl<T: Clone> ByAuthority<T> {
    /// Keeps `value` as `authority`'s latest.
    pub(crate) fn keep(&self, authority: &str, value: T) {
        let mut kept = lock(&self.0);
        kept.retain(|(kept, _)| kept != authority);
        if kept.len() >= KEPT_OUTCOMES {
            kept.pop_front();
        }
        kept.push_back((authority.to_owned(), value));
    }

    /// Forgets `authority`'s value.
    pub(crate) fn forget(&self, authority: &str) {
        lock(&self.0).retain(|(kept, _)| kept != authority);
    }

    /// `authority`'s latest value.
    pub(crate) fn get(&self, authority: &str) -> Option<T> {
        lock(&self.0)
            .iter()
            .find(|(kept, _)| kept == authority)
            .map(|(_, value)| value.clone())
    }
}

/// What a Session's relays met on their connections to its upstream proxy,
/// by the authority each connection asked for: whether it reached no proxy,
/// whether the proxy refused the Session's credentials, and whether the
/// relay answered it itself, which a request's proxy failures are read
/// from (deep review finding 577-5).
#[derive(Default)]
pub(crate) struct Outcomes(ByAuthority<Met>);

impl Outcomes {
    /// Keeps `met`, the latest connection's to `authority`.
    pub(crate) fn record(&self, authority: &str, met: Met) {
        self.0.keep(authority, met);
    }

    /// What the latest connection for `url` met, none when no connection
    /// for its authority met the proxy.
    fn of(&self, url: &str) -> Option<Met> {
        self.0.get(&authority_of(url)?)
    }

    /// Whether the latest connection for `url` reached no proxy.
    pub(crate) fn unreachable(&self, url: &str) -> bool {
        self.of(url) == Some(Met::Unreachable)
    }

    /// Whether the proxy refused the credentials on the latest connection
    /// for `url`.
    pub(crate) fn refused(&self, url: &str) -> bool {
        self.of(url) == Some(Met::CredentialsRefused)
    }

    /// Whether the relay answered the latest connection for `url` itself:
    /// a proxy it could not reach, or one that refused what it asked.
    pub(crate) fn answered(&self, url: &str) -> bool {
        self.of(url).is_some_and(|met| met != Met::Reached)
    }
}

/// The egress policy of a Session whose Run resolved `settings`, every
/// host allowed for a Run with none.
///
/// # Errors
///
/// An entry of a domain or private-range setting that is none.
fn session_policy(settings: Option<&ResolvedSettings>) -> io::Result<Policy> {
    match settings {
        Some(settings) => Policy::of(settings).map_err(|invalid| {
            io::Error::other(format!("`{}` holds `{}`", invalid.setting, invalid.entry))
        }),
        None => Policy::new(&["*"], &[] as &[&str]).map_err(|_| io::Error::other("no policy")),
    }
}

/// Whether `settings`, a Session's, send its browser through the relay:
/// `security.raw_cdp_egress_proxy` on, its default.
pub(crate) fn relayed(settings: &ResolvedSettings) -> bool {
    settings.get(&SECURITY_RAW_CDP_EGRESS_PROXY)
}

struct UnpackedChain {
    upstream: Upstream,
    address: Option<(String, u16)>,
    bypasses: Box<dyn Fn(&str) -> bool + Send + Sync>,
    met: Option<MetTold>,
    judged: Option<EndpointPolicy>,
    upstream_in_tls: bool,
}

fn unpack_chain(chain: Option<Chain>) -> UnpackedChain {
    match chain {
        None => UnpackedChain {
            upstream: Upstream::Direct,
            address: None,
            bypasses: Box::new(|_| false),
            met: None,
            judged: None,
            upstream_in_tls: false,
        },
        Some(c) => UnpackedChain {
            upstream: c.upstream,
            address: Some(c.address),
            bypasses: c.bypasses,
            met: Some(c.met),
            judged: c.judged,
            upstream_in_tls: c.tls,
        },
    }
}

impl EgressRelay {
    /// Opens the relay of a Session of `run`'s Run, chained through `chain`
    /// when the Session has an upstream proxy, its connections leaving from
    /// `local`'s addresses when it has them, binding port 0 of loopback.
    /// Its tasks start on `run`'s identity's owner, its Session's, in its
    /// Run's span.
    ///
    /// # Errors
    ///
    /// The bind's failure, or the OS generator's.
    pub(crate) async fn open(
        run: RunPowers,
        chain: Option<Chain>,
        tls: RelayTls,
        local: Option<Local>,
    ) -> io::Result<Self> {
        let UnpackedChain {
            upstream,
            address,
            bypasses,
            met,
            judged,
            upstream_in_tls,
        } = unpack_chain(chain);
        let password = new_token().map_err(io::Error::other)?;
        let authorization = format!(
            "Basic {}",
            BASE64.encode(format!("{USERNAME}:{password}").as_bytes())
        );
        let clock = run.identity.clock();
        let settings = run.identity.settings().map(RunSettings::resolved);
        let policy = session_policy(settings)?;
        let mapping = settings.map(HostMapping::of).unwrap_or_default();
        let RelayTls {
            authority,
            exceptions,
            trust,
            client_certificates,
            application_settings,
        } = tls;
        let terminating = authority.map(|authority| {
            Arc::new(Terminating {
                authority,
                exceptions,
                examiner: Arc::new(trust.examiner(clock)),
                trust: trust.clone(),
                client_certificates,
                application_settings: Arc::clone(&application_settings),
                sessions: Arc::default(),
            })
        });
        let relaying = Relaying {
            policy,
            authorization: authorization.clone(),
            upstream,
            bypasses,
            terminating: terminating.clone(),
            clock,
            connect_deadline: connect_deadline(&run.identity),
        };
        let addresses = local.as_ref().map(|local| local.addresses);
        // An `https://` proxy is verified as an Operator-configured
        // endpoint is: Mozilla's roots and the CAs `tls.trusted_cas` lists
        // for its host (ADR 0042).
        let upstream_tls = upstream_in_tls.then(|| Arc::new(trust.client_config(clock, None)));
        let network = Tcp {
            mapping,
            upstream: address,
            upstream_tls,
            judged,
            local: local.map(|local| LocalBinding::new(local.addresses, local.device, &local.dns)),
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        let state_owner = run.identity.owner().state_owner();
        let record = Arc::new(Record {
            address,
            terminated: Mutex::owned(BTreeMap::new(), state_owner.clone()),
            log: Arc::new(RequestLog::new(&run.trace)),
            run,
            met,
            refusals: Mutex::owned(VecDeque::new(), state_owner.clone()),
            unreached: Mutex::owned(BTreeMap::new(), state_owner.clone()),
            client_hellos: Mutex::owned(VecDeque::new(), state_owner),
            sequence: AtomicU64::new(0),
        });
        let stop = CancellationToken::new();
        record.spawn(accept(
            listener,
            Arc::new((relaying, network)),
            Arc::clone(&record),
            stop.clone(),
        ));
        Ok(Self {
            address,
            password,
            authorization,
            record,
            terminating,
            trust,
            application_settings,
            examiner: OnceLock::new(),
            clock,
            local: addresses,
            auth_primed: tokio::sync::OnceCell::new(),
            _closed_when_dropped: stop.drop_guard(),
        })
    }

    /// Runs `prime` at most once (successfully) to prime this Session's
    /// browser context with relay authentication credentials (#1895).
    ///
    /// # Errors
    ///
    /// Propagates the error returned by `prime`.
    pub(crate) async fn ensure_auth_primed<F, Fut, E>(&self, prime: F) -> Result<(), E>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<(), E>>,
    {
        self.auth_primed.get_or_try_init(prime).await.map(|&()| ())
    }

    /// The local addresses its connections leave from, when the Session
    /// has them.
    pub(crate) fn local_addresses(&self) -> Option<SessionAddresses> {
        self.local
    }

    /// `relay_for(session)`: its loopback address and the Session's
    /// credentials.
    pub(crate) fn endpoint(&self) -> RelayEndpoint<'_> {
        RelayEndpoint {
            address: self.address,
            username: USERNAME,
            password: &self.password,
        }
    }

    /// The `proxyServer` the Session's browser context takes.
    pub(crate) fn browser_server(&self) -> String {
        format!("http://{}", self.endpoint().address)
    }

    /// Where the relay's refusals stand now, for [`Self::take_refusal`].
    pub(crate) fn mark(&self) -> u64 {
        self.record.sequence.load(Ordering::Acquire)
    }

    /// Takes the refusal that failed a load of `url`, once: with `mark`,
    /// where the refusals stood as a navigation to `url` began, the latest
    /// since then for `url`'s host and port, else the latest since then, as
    /// the navigation's later hops go elsewhere; without one, the latest
    /// for `url`'s host and port. Each refusal fails one load.
    pub(crate) fn take_refusal(&self, url: &str, mark: Option<u64>) -> Option<Refusal> {
        let authority = authority_of(url);
        let mut refusals = lock(&self.record.refusals);
        let matching =
            |entry: &(u64, String, Refusal)| authority.as_deref() == Some(entry.1.as_str());
        let at = match mark {
            Some(mark) => refusals
                .iter()
                .rposition(|entry| entry.0 > mark && matching(entry))
                .or_else(|| refusals.iter().rposition(|entry| entry.0 > mark)),
            None => refusals.iter().rposition(matching),
        }?;
        let (_, _, refusal) = refusals.remove(at)?;
        Some(match refusal {
            Refusal::Egress(refused) => Refusal::Egress(Refused {
                url: url.to_owned(),
                ..refused
            }),
            certificate @ Refusal::Certificate(_) => certificate,
            Refusal::InvalidResponse { url: refused_url } => {
                let resolved_url = if authority_of(&refused_url) == authority
                    && refused_url.ends_with('/')
                    && url.len() > refused_url.len()
                {
                    url.to_owned()
                } else {
                    refused_url
                };
                Refusal::InvalidResponse { url: resolved_url }
            }
        })
    }

    /// The invalid-certificate exception the relay terminated `host`'s
    /// connections under (ADR 0042): none for a host it never terminated,
    /// or one it terminated with no exception, such as a host of
    /// `tls.trusted_cas`.
    pub(crate) fn exception(&self, host: &str) -> Option<ExceptionUsed> {
        lock(&self.record.terminated).get(host).cloned().flatten()
    }

    /// Whether the relay has any TLS invalid-certificate exception configured,
    /// so callers can skip URL parsing and cookie checks on normal Sessions
    /// (ADR 0042, #1895).
    pub(crate) fn has_exceptions(&self) -> bool {
        self.terminating.is_some()
    }

    /// Whether the relay terminates `host`'s connections for an
    /// invalid-certificate exception, which its domain is listed for, as
    /// the relay's own Cookie check reads it (ADR 0042). A host it
    /// terminates only for `tls.trusted_cas` is not one: the engine
    /// verifies its chain under the user's own authority (#2653).
    pub(crate) fn excepts(&self, host: &str) -> bool {
        self.terminating
            .as_deref()
            .is_some_and(|terminating| terminating.exceptions.covers(host))
    }

    /// Whether the relay terminates `host`'s TLS connections (via certificate
    /// exception, `tls.trusted_cas`, or `tls.client_certificates`).
    pub(crate) fn terminates(&self, host: &str) -> bool {
        self.terminating
            .as_deref()
            .is_some_and(|terminating| terminating.terminates(host))
    }

    /// Whether the relay terminates `host`'s connections under a custom TLS
    /// policy (`tls.accept_invalid_certs` or `tls.trusted_cas`), whose
    /// responses the Response cache never stores (ADR 0046).
    pub(crate) fn custom_tls(&self, host: &str) -> bool {
        self.terminating.as_deref().is_some_and(|terminating| {
            terminating.exceptions.covers(host) || terminating.trust.scope_of(host).is_some()
        })
    }

    /// How the certificate of `url`'s host fails the engine's per-host
    /// decision, for a load the browser refused on it: the relay opens a
    /// handshake of its own to the host, through itself, so the same
    /// egress checks and upstream proxy hold, with the ClientHello the
    /// browser last sent that host through the relay, so the site sees the
    /// browser's fingerprint alone (ADR 0042), and sends nothing past it.
    /// None when the certificate passes, the relay saw no ClientHello of
    /// the browser's for the host or cannot send all of it again
    /// ([`terminate::mirrors`]), or no handshake opens: the browser's own
    /// name of the failure stands then.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes its connection.
    pub(crate) async fn examine(&self, url: &str) -> Option<CertificateInvalid> {
        let url = url::Url::parse(url).ok()?;
        let host = match url.host()? {
            url::Host::Ipv6(address) => address.to_string(),
            host => host.to_string(),
        };
        let authority = head::authority(&host, url.port_or_known_default()?);
        let hello = self
            .record
            .client_hello_of(&authority)
            .filter(terminate::mirrors)?;
        let mut stream = TcpStream::connect(self.address).await.ok()?;
        enable_nodelay(&stream);
        let request = format!(
            "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Authorization: {}\r\n\r\n",
            self.authorization
        );
        stream.write_all(request.as_bytes()).await.ok()?;
        let answer = head::answer(&mut stream).await.ok()?;
        if !(200..300).contains(&answer.status) {
            return None;
        }
        let examiner = self
            .examiner
            .get_or_init(|| self.trust.examiner(self.clock));
        let mirror = terminate::Mirror {
            hello: &hello,
            application_settings: &self.application_settings,
            sessions: None,
        };
        let chain = match terminate::upstream(stream, &host, Some(mirror)).await {
            Ok(upstream) => Some(upstream.chain),
            Err((chain, _)) => chain,
        }?;
        let failure = examiner.examine(&host, &chain).ok()?.failure?;
        Some(CertificateInvalid { host, failure })
    }
}

impl EgressRelay {
    /// The browser's own network error for the failure of a request to
    /// `url` that failed with `error`, when the relay could not reach its
    /// site itself: the browser sees only the relay's answer, such as
    /// [`NetError::TunnelRefused`] or [`NetError::EmptyResponse`], where it
    /// would name the site's failure, such as [`NetError::NameNotResolved`].
    /// With `mark`, where the relay stood as a navigation to `url` began,
    /// the latest such failure since then names a later hop's when `url`'s
    /// site was reached.
    pub(crate) fn net_error(
        &self,
        url: &str,
        error: &NetError,
        mark: Option<u64>,
    ) -> Option<NetError> {
        let relayed = matches!(
            error,
            NetError::TunnelRefused | NetError::EmptyResponse | NetError::Failed
        );
        if !relayed {
            return None;
        }
        let sites = lock(&self.record.unreached);
        let own = authority_of(url).and_then(|authority| sites.get(&authority).copied());
        let since = || {
            let mark = mark?;
            sites
                .values()
                .filter(|(sequence, _)| *sequence > mark)
                .max_by_key(|(sequence, _)| *sequence)
                .copied()
        };
        own.or_else(since)
            .map(|(_, unreached)| unreached.net_error())
    }
}

/// `url`'s host and port, as the relay keys its refusals.
pub(crate) fn authority_of(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    let host = match url.host()? {
        url::Host::Ipv6(address) => address.to_string(),
        host => host.to_string(),
    };
    Some(head::authority(&host, url.port_or_known_default()?))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock()
}

/// What a relay records of its connections.
struct Record {
    /// The relay's own address, which names its Session in Provenance.
    address: SocketAddr,
    /// The hosts it terminated, each recorded once with the
    /// invalid-certificate exception its first connection passed under.
    terminated: Mutex<BTreeMap<String, Option<ExceptionUsed>>>,
    /// Its Run's identity, on its Session's owner, and the powers it uses.
    run: RunPowers,
    log: Arc<RequestLog>,
    /// Tells the Session's upstream proxy what a connection to it met.
    met: Option<MetTold>,
    /// Its latest refusals, each with its number and authority.
    refusals: Mutex<VecDeque<(u64, String, Refusal)>>,
    /// The sites it could not reach itself since it last reached them,
    /// each with the number of the latest refusal then, by authority.
    unreached: Mutex<BTreeMap<String, (u64, Unreached)>>,
    /// The number of the latest refusal.
    sequence: AtomicU64,
    /// The latest ClientHello the browser sent on a tunnel the relay
    /// passed as it is, of each authority, the latest last.
    client_hellos: Mutex<VecDeque<(String, ClientHello)>>,
}

impl Record {
    /// Starts `task` on its Session's owner, in its Run's span: its
    /// Session's end stops it (ADR 0146).
    fn spawn<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.run.identity.spawn(task);
    }
}

impl Observe for Record {
    fn unreached(&self, authority: &str, unreached: Unreached) {
        let mut sites = lock(&self.unreached);
        if sites.len() >= KEPT_REFUSALS && !sites.contains_key(authority) {
            sites.pop_first();
        }
        let sequence = self.sequence.fetch_add(1, Ordering::AcqRel) + 1;
        sites.insert(authority.to_owned(), (sequence, unreached));
    }

    fn reached(&self, authority: &str) {
        lock(&self.unreached).remove(authority);
    }

    fn refused(&self, refused: &Refused, method: &str) {
        tracing::debug!(%refused, "the egress relay refused a connection");
        self.keep(&refused.url, method, Refusal::Egress(refused.clone()));
    }

    fn terminated(&self, host: &str, used: Option<&ExceptionUsed>) {
        {
            let mut terminated = lock(&self.terminated);
            if terminated.contains_key(host) {
                return;
            }
            terminated.insert(host.to_owned(), used.cloned());
        }
        let exception = used.map(|used| match used.kind {
            ExceptionKind::TrustOnFirstUse => "trust_on_first_use",
            ExceptionKind::Any => "any",
        });
        let entry = json!({
            "action": TLS_TERMINATED,
            "relay": self.address.to_string(),
            "host": host,
            "exception": exception,
            "spki_sha256": used.map(|used| used.certificate.to_string()),
        });
        let trace = self.run.trace.clone();
        self.spawn(async move {
            if let Err(error) = trace.provenance(entry).await {
                tracing::warn!(%error, "the Run's Provenance did not take a host the egress relay terminated");
            }
        });
    }

    fn client_hello(&self, authority: &str, hello: ClientHello) {
        let mut hellos = lock(&self.client_hellos);
        hellos.retain(|(kept, _)| kept != authority);
        hellos.push_back((authority.to_owned(), hello));
        if hellos.len() > KEPT_CLIENT_HELLOS {
            hellos.pop_front();
        }
    }

    fn stopped(&self, url: &str, method: &str, stop: &Stop) {
        tracing::debug!(?stop, "the egress relay stopped a terminated connection");
        self.keep(url, method, Refusal::Certificate(stop.clone()));
    }

    fn invalid_response(&self, url: &str, method: &str) {
        tracing::debug!(
            url,
            method,
            "the egress relay rejected a malformed HTTP response head before forwarding it"
        );
        self.keep(
            url,
            method,
            Refusal::InvalidResponse {
                url: url.to_owned(),
            },
        );
    }

    fn upstream(&self, authority: &str, met: Met) {
        if let Some(tell) = &self.met {
            tell(authority, met);
        }
    }

    async fn unauthenticated(&self, given: bool) {
        // Every client's first request, the browser's included, carries no
        // credentials until the relay asks for them: only wrong ones are a
        // refusal, recorded in the Audit log.
        if !given {
            tracing::debug!(
                target: REFUSAL_TARGET,
                listener = Listener::EgressRelay.as_str(),
                "a connection to a Session's egress relay gave no credentials and was asked for them"
            );
            return;
        }
        self.run
            .refusals
            .refused(Listener::EgressRelay, RefusalReason::TokenWrong)
            .await;
    }
}

/// What a Session's Provenance names a host its relay terminated by.
const TLS_TERMINATED: &str = "tls_terminated";

impl Record {
    /// The latest ClientHello the browser sent on a tunnel to `authority`
    /// that the relay passed as it is.
    fn client_hello_of(&self, authority: &str) -> Option<ClientHello> {
        lock(&self.client_hellos)
            .iter()
            .rev()
            .find(|(kept, _)| kept == authority)
            .map(|(_, hello)| hello.clone())
    }

    /// Keeps `refusal` of a load of `url` that `method` asked for, for the
    /// call it fails, and records it in the Run trace.
    fn keep(&self, url: &str, method: &str, refusal: Refusal) {
        let authority = authority_of(url).unwrap_or_default();
        let failure = refusal.failure();
        {
            let mut refusals = lock(&self.refusals);
            let sequence = self.sequence.fetch_add(1, Ordering::AcqRel) + 1;
            refusals.push_back((sequence, authority, refusal));
            if refusals.len() > KEPT_REFUSALS {
                refusals.pop_front();
            }
        }
        record_outcome(&self.run.identity, &failure.code);
        let failed = RequestFailed {
            url: url.to_owned(),
            method: method.to_owned(),
            failure,
        };
        // Its entry goes to the Run trace's writer with no task started,
        // unless it is the Run's first (`C5.spawns`).
        let counted = self.run.identity.metrics().counted_work().clone();
        tasks::counting_starts_now(counted, Row::InterceptedSpawns, || {
            self.log.request_failed(&failed);
        });
    }
}

/// The relay's network: TCP connections from this host, names resolved
/// through the Run's `network.resolve` mapping, then the system resolver;
/// with the Session's local addresses, each connection bound to its address
/// of the family and each name resolved by the engine's own resolver from
/// them (ADR 0044).
struct Tcp {
    mapping: HostMapping,
    /// The upstream proxy's host and port, when there is one.
    upstream: Option<(String, u16)>,
    /// The TLS the relay speaks to an `https://` upstream proxy, inside
    /// which it chains.
    upstream_tls: Option<Arc<rustls::ClientConfig>>,
    /// How the upstream proxy's own addresses are judged when the relay
    /// connects to the proxy itself.
    judged: Option<EndpointPolicy>,
    /// The Session's local addresses, when it has them.
    local: Option<LocalBinding>,
}

/// Enables `TCP_NODELAY` on a relay socket so Nagle + delayed-ACK never stalls
/// small HTTP/1.1 exchanges on loopback or upstream connections.
pub(crate) fn enable_nodelay(stream: &TcpStream) {
    if let Err(error) = stream.set_nodelay(true) {
        tracing::debug!(%error, "could not enable TCP_NODELAY on relay socket");
    }
}

impl Tcp {
    /// A TCP connection to `address`, from the Session's address of its
    /// family when it has local addresses.
    async fn tcp(&self, address: SocketAddr) -> io::Result<TcpStream> {
        let stream = match &self.local {
            Some(local) => local.connect(address).await,
            None => TcpStream::connect(address).await,
        }?;
        enable_nodelay(&stream);
        Ok(stream)
    }
}

impl Network for Tcp {
    type Stream = Leg;

    async fn resolve(&self, host: &str, port: u16) -> Option<Resolved> {
        let addresses = match &self.local {
            Some(local) => local.lookup(host, port, &self.mapping).await,
            None => http_client::lookup(host, port, &self.mapping).await,
        }
        .ok()?;
        Some(Resolved { addresses })
    }

    async fn connect(&self, address: SocketAddr) -> io::Result<Leg> {
        self.tcp(address).await.map(Leg::Plain)
    }

    async fn connect_upstream(&self) -> io::Result<Leg> {
        let Some((host, port)) = &self.upstream else {
            return Err(io::ErrorKind::NotConnected.into());
        };
        // The proxy's own addresses are judged as an Operator-configured
        // endpoint's before any connection, so an answer that changed since
        // the Session's open reaches nothing (ADR 0017).
        let resolved = self
            .resolve(host, *port)
            .await
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        if let Some(judged) = self.judged {
            let url = if host.contains(':') {
                format!("http://[{host}]:{port}")
            } else {
                format!("http://{host}:{port}")
            };
            Gate::Endpoint(judged)
                .judge_host(host, &url)
                .and_then(|judged| judged.addresses(&resolved.addresses))
                .map_err(|refused| {
                    io::Error::new(io::ErrorKind::PermissionDenied, ProxyRefused(refused))
                })?;
        }
        let mut last = io::Error::from(io::ErrorKind::NotFound);
        let mut connected = None;
        for address in resolved.addresses {
            match self.tcp(address).await {
                Ok(stream) => {
                    connected = Some(stream);
                    break;
                }
                Err(error) => last = error,
            }
        }
        let stream = connected.ok_or(last)?;
        let Some(config) = &self.upstream_tls else {
            return Ok(Leg::Plain(stream));
        };
        // A proxy whose certificate the Run does not trust is unreachable,
        // as one that refuses the connection is: nothing goes to it.
        Leg::tls(stream, host, Arc::clone(config))
            .await
            .inspect_err(|error| {
                tracing::warn!(
                    %error,
                    proxy = %host,
                    "the egress relay could not open TLS to the upstream proxy"
                );
            })
    }
}

/// Configures an accepted browser TCP socket (`TCP_NODELAY`) and serves it
/// through [`serve::serve`].
async fn serve_browser<N, O>(
    browser: TcpStream,
    relaying: &Relaying,
    network: &N,
    observe: &O,
) -> serve::Served
where
    N: Network,
    O: Observe,
{
    enable_nodelay(&browser);
    serve::serve(browser, relaying, network, observe).await
}

/// Accepts the browser's connections until `stop` or its Session's end, its
/// Run's among them, each served on a task of its own.
async fn accept(
    listener: TcpListener,
    relay: Arc<(Relaying, Tcp)>,
    record: Arc<Record>,
    stop: CancellationToken,
) {
    let ending = record.run.identity.owner().child_token();
    let clock = record.run.identity.clock();
    loop {
        let accepted = tokio::select! {
            () = stop.cancelled() => return,
            () = ending.cancelled() => return,
            accepted = listener.accept() => accepted,
        };
        let (browser, _) = match accepted {
            Ok(accepted) => accepted,
            Err(error) => {
                tracing::debug!(%error, "the egress relay could not accept a connection");
                tokio::select! {
                    () = stop.cancelled() => return,
                    () = ending.cancelled() => return,
                    () = clock.sleep(std::time::Duration::from_millis(50)) => {}
                }
                continue;
            }
        };
        let (relay, served, stop, ending) = (
            Arc::clone(&relay),
            Arc::clone(&record),
            stop.clone(),
            ending.clone(),
        );
        record.spawn(async move {
            let (relaying, network) = &*relay;
            tokio::select! {
                _ = serve_browser(browser, relaying, network, &*served) => {}
                () = stop.cancelled() => {}
                () = ending.cancelled() => {}
            }
        });
    }
}

/// The fuzz target of the relay's request heads (ADR 0067): any bytes, read
/// as a browser's head and forwarded, never panic.
pub fn fuzz_request_head(data: &[u8]) {
    if let Ok(Some((head, _))) = head::parse(data) {
        let _ = head.target.url();
        let _ = head.target.authority();
        let _ = head.as_sent(true, Some("Basic Z29vZGZldGNoOng="));
    }
}

/// The fuzz target of the ClientHello the relay mirrors (ADR 0067): any
/// bytes, read as the records of a browser's ClientHello, never panic.
pub fn fuzz_client_hello(data: &[u8]) {
    let _ = client_hello::parse(data);
}

#[cfg(test)]
mod terminate_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod request_head_fuzz {
    goodfetch_test_support::fuzz_replay!(
        crate::egress_relay::fuzz_request_head,
        "fuzz/relay_request_head"
    );
}

#[cfg(test)]
mod client_hello_fuzz {
    goodfetch_test_support::fuzz_replay!(
        crate::egress_relay::fuzz_client_hello,
        "fuzz/relay_client_hello"
    );
}
