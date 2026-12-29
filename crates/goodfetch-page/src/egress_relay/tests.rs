//! The egress relay's connections in process, on every OS (spec #564's
//! Testing Decisions): a browser end and the network beyond the relay are
//! in-memory streams, names resolve through the Scripted resolver, and the
//! oracle is the list of connections the relay opened, which stands for
//! the Proving ground's connection record.
#![expect(
    clippy::unused_async_trait_impl,
    reason = "the test network answers at once, through the async interface the relay calls"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "each far end of the test network runs as a local task beside the relay, on the test's own runtime (ADR 0060)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "the test network's records are shared with the relay's task under a std lock (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Mutex;

use data_encoding::BASE64;
use goodfetch_engine::egress::{Policy, Refused};
use goodfetch_engine::secrets::ExceptionHosts;
use goodfetch_engine::tls::{CertificateExceptions, ExceptionUsed, Trust};
use goodfetch_protocol::egress::EgressRule;
use goodfetch_test_support::{
    Outcome, Refusal, ResolverHandle, Route, Runner, ScriptedResolver, SsrfCase, SsrfTable,
};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, DuplexStream, duplex};

use super::authority::Authority;
use super::client_hello::{self, ClientHello};
use super::head::{Body, Unread};
use super::serve::{
    Met, Network, Observe, ProxyRefused, Relaying, Resolved, Served, Unreached, Upstream, serve,
};
use super::terminate::{Stop, Terminating};

/// The address that stands for a public one.
const PUBLIC: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 31, 196, 1));

/// Another public address.
const OTHER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 31, 196, 2));

/// The Session's credentials, as the browser sends them.
fn authorization() -> String {
    format!("Basic {}", BASE64.encode(b"goodfetch:session-secret"))
}

/// A relaying of the Run's `policy` to `upstream`.
fn relaying(policy: Policy, upstream: Upstream) -> Relaying {
    Relaying {
        policy,
        authorization: authorization(),
        upstream,
        bypasses: Box::new(|_| false),
        terminating: None,
        clock: goodfetch_engine::clock::Clock::system(),
        delays: goodfetch_engine::happy_eyeballs::Delays::default(),
        connect_deadline: CONNECT_DEADLINE,
    }
}

/// The connect deadline of the relays these tests build.
const CONNECT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

fn every_host() -> Policy {
    Policy::new(&["*"], &[] as &[&str]).unwrap()
}

/// What [`Far::Site`] answers.
const SITE_ANSWER: &str = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";

/// What the far end of a connection answers its first bytes with.
#[derive(Clone)]
enum Far {
    /// A site that answers any request with an empty 200, and records its
    /// head.
    Site,
    /// An upstream proxy that answers its first head with `answer`, then
    /// acts as the site.
    Proxy { answer: &'static str },
    /// A site or an upstream proxy that reads each request on its
    /// connections whole, its body as its framing says, and answers the
    /// nth it reads, on any of them, with the nth answer; it closes after
    /// the last, and after one its close ends (with no length, no chunks
    /// and no `204` or `304`), and echoes a read of bytes after a `101`.
    Answers(Vec<&'static str>),
    /// An upstream proxy whose own address the egress policy refuses.
    RefusedProxy(Refused),
    /// An upstream proxy whose connection never opens: a black-holed
    /// address, which drops every SYN.
    Silent,
}

/// The network beyond the relay: names through the Scripted resolver or
/// the mapping, and every connection opened recorded.
struct Scripted {
    resolver: Option<ResolverHandle>,
    mapping: BTreeMap<String, Vec<IpAddr>>,
    far: Far,
    /// Each connection's address, `None` for the upstream proxy's.
    connections: Mutex<Vec<Option<SocketAddr>>>,
    /// The first bytes each far end read.
    heads: std::sync::Arc<Mutex<Vec<String>>>,
}

impl Scripted {
    fn new(resolver: Option<&ScriptedResolver>, far: Far) -> Self {
        Self {
            resolver: resolver.map(ScriptedResolver::handle),
            mapping: BTreeMap::new(),
            far,
            connections: Mutex::default(),
            heads: std::sync::Arc::default(),
        }
    }

    fn connections(&self) -> Vec<Option<SocketAddr>> {
        self.connections.lock().unwrap().clone()
    }

    fn heads(&self) -> Vec<String> {
        self.heads.lock().unwrap().clone()
    }

    fn open(&self, to: Option<SocketAddr>) -> DuplexStream {
        self.connections.lock().unwrap().push(to);
        let (near, mut far_end) = duplex(1 << 16);
        let (far, heads) = (self.far.clone(), std::sync::Arc::clone(&self.heads));
        // The far end runs beside the relay on the test's runtime.
        drop(tokio::task::spawn_local(async move {
            if let Far::Answers(answers) = far {
                return answer_each(far_end, &answers, &heads).await;
            }
            let head = read_head(&mut far_end).await;
            heads.lock().unwrap().push(head);
            if let Far::Proxy { answer } = far {
                far_end.write_all(answer.as_bytes()).await.unwrap();
                if !answer.starts_with("HTTP/1.1 200") {
                    return;
                }
                let head = read_head(&mut far_end).await;
                heads.lock().unwrap().push(head);
            }
            let _ = far_end.write_all(SITE_ANSWER.as_bytes()).await;
        }));
        near
    }
}

async fn read_head(stream: &mut (impl AsyncRead + Unpin)) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read_u8().await {
            Ok(byte) => head.push(byte),
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&head).into_owned()
}

/// [`Far::Answers`]' end of one connection, each request it reads recorded
/// in `heads` with its body.
async fn answer_each(mut far_end: DuplexStream, answers: &[&str], heads: &Mutex<Vec<String>>) {
    loop {
        let mut request = read_head(&mut far_end).await;
        if request.is_empty() {
            return;
        }
        let fields = request.to_ascii_lowercase();
        if fields.contains("transfer-encoding: chunked") {
            while !request.ends_with("0\r\n\r\n") {
                let Ok(byte) = far_end.read_u8().await else {
                    return;
                };
                request.push(char::from(byte));
            }
        } else if let Some(length) = fields
            .split("content-length: ")
            .nth(1)
            .and_then(|rest| rest.split("\r\n").next()?.parse::<usize>().ok())
        {
            let mut body = vec![0; length];
            if far_end.read_exact(&mut body).await.is_err() {
                return;
            }
            request.push_str(&String::from_utf8_lossy(&body));
        }
        let nth = {
            let mut heads = heads.lock().unwrap();
            heads.push(request);
            heads.len() - 1
        };
        let Some(answer) = answers.get(nth) else {
            return;
        };
        far_end.write_all(answer.as_bytes()).await.unwrap();
        if answer.starts_with("HTTP/1.1 101") {
            let mut echoed = [0; 64];
            let read = far_end.read(&mut echoed).await.unwrap();
            far_end.write_all(&echoed[..read]).await.unwrap();
            return;
        }
        let framed = ["content-length", "chunked", " 204 ", " 304 "]
            .iter()
            .any(|framing| answer.to_ascii_lowercase().contains(framing));
        if nth + 1 == answers.len() || !framed {
            return;
        }
    }
}

impl Network for Scripted {
    type Stream = DuplexStream;

    async fn resolve(&self, host: &str, port: u16) -> Option<Resolved> {
        let on_port = |addresses: &[IpAddr]| {
            addresses
                .iter()
                .map(|address| SocketAddr::new(*address, port))
                .collect()
        };
        if let Some(mapped) = self.mapping.get(host) {
            return Some(Resolved {
                addresses: on_port(mapped),
            });
        }
        let addresses = match host.parse::<IpAddr>() {
            Ok(address) => vec![address],
            Err(_) => self.resolver.as_ref()?.lookup(host),
        };
        Some(Resolved {
            addresses: on_port(&addresses),
        })
    }

    async fn connect(&self, address: SocketAddr) -> io::Result<DuplexStream> {
        Ok(self.open(Some(address)))
    }

    async fn connect_upstream(&self) -> io::Result<DuplexStream> {
        if let Far::RefusedProxy(refused) = &self.far {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                ProxyRefused(refused.clone()),
            ));
        }
        if let Far::Silent = &self.far {
            return std::future::pending().await;
        }
        Ok(self.open(None))
    }
}

/// What the relay told the Session.
#[derive(Default)]
struct Told {
    refused: Mutex<Vec<(Refused, String)>>,
    terminated: Mutex<Vec<(String, Option<ExceptionUsed>)>>,
    stopped: Mutex<Vec<(String, Stop)>>,
    met: Mutex<Vec<Met>>,
    unauthenticated: Mutex<Vec<bool>>,
    unreached: Mutex<Vec<(String, Unreached)>>,
    client_hellos: Mutex<Vec<(String, ClientHello)>>,
    invalid_responses: Mutex<Vec<(String, String)>>,
}

impl Observe for Told {
    fn unreached(&self, authority: &str, unreached: Unreached) {
        self.unreached
            .lock()
            .unwrap()
            .push((authority.to_owned(), unreached));
    }

    fn reached(&self, _: &str) {}

    fn refused(&self, refused: &Refused, method: &str) {
        self.refused
            .lock()
            .unwrap()
            .push((refused.clone(), method.to_owned()));
    }

    fn upstream(&self, _: &str, met: Met) {
        self.met.lock().unwrap().push(met);
    }

    async fn unauthenticated(&self, given: bool) {
        self.unauthenticated.lock().unwrap().push(given);
    }

    fn terminated(&self, host: &str, used: Option<&ExceptionUsed>) {
        self.terminated
            .lock()
            .unwrap()
            .push((host.to_owned(), used.cloned()));
    }

    fn stopped(&self, url: &str, _: &str, stop: &Stop) {
        self.stopped
            .lock()
            .unwrap()
            .push((url.to_owned(), stop.clone()));
    }

    fn client_hello(&self, authority: &str, hello: ClientHello) {
        self.client_hellos
            .lock()
            .unwrap()
            .push((authority.to_owned(), hello));
    }

    fn invalid_response(&self, url: &str, method: &str) {
        self.invalid_responses
            .lock()
            .unwrap()
            .push((url.to_owned(), method.to_owned()));
    }
}

/// Sends `request` through the relay as the browser, then `then` once the
/// relay answered a tunnel with a 200: the relay's answer, every byte the
/// browser read, and how the relay ended the connection.
async fn through(
    request: &str,
    then: &[u8],
    relaying: &Relaying,
    network: &impl Network,
    told: &Told,
) -> (String, Served) {
    let (mut browser, relayed) = duplex(1 << 16);
    let driving = async {
        browser.write_all(request.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        let mut chunk = [0; 1024];
        loop {
            match browser.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(read) => answer.extend_from_slice(&chunk[..read]),
            }
            if answer.starts_with(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                && !then.is_empty()
            {
                browser.write_all(then).await.unwrap();
                break;
            }
        }
        let mut rest = Vec::new();
        let _ = browser.read_to_end(&mut rest).await;
        answer.extend_from_slice(&rest);
        drop(browser);
        String::from_utf8_lossy(&answer).into_owned()
    };
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async { tokio::join!(driving, serve(relayed, relaying, network, told)) })
        .await
}

fn connect(authority: &str) -> String {
    format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Authorization: {}\r\n\r\n",
        authorization()
    )
}

const GET: &[u8] = b"GET / HTTP/1.1\r\nHost: site\r\n\r\n";

/// Covers: `story:4-10`
#[rstest::rstest]
#[case::no_credentials(None)]
#[case::wrong_credentials(Some("Basic Z29vZGZldGNoOmd1ZXNz"))]
#[case::another_sessions(Some("Basic Z29vZGZldGNoOnNlc3Npb24tc2VjcmV0Mg=="))]
fn a_client_without_the_sessions_credentials_gets_a_407_and_no_relayed_byte(
    #[case] given: Option<&str>,
) {
    let network = Scripted::new(None, Far::Site);
    let told = Told::default();
    let relaying = relaying(every_host(), Upstream::Direct);
    let field = given.map_or(String::new(), |given| {
        format!("Proxy-Authorization: {given}\r\n")
    });
    let request =
        format!("CONNECT 192.31.196.1:443 HTTP/1.1\r\nHost: 192.31.196.1:443\r\n{field}\r\n");

    let (refused, served) = goodfetch_test_support::runtime()
        .block_on(through(&request, GET, &relaying, &network, &told));
    // The Session itself, with its credentials, is relayed.
    let (opened, relayed) = goodfetch_test_support::runtime().block_on(through(
        &connect("192.31.196.1:443"),
        GET,
        &relaying,
        &network,
        &told,
    ));

    assert_eq!(
        (refused.lines().next(), &served),
        (
            Some("HTTP/1.1 407 Proxy Authentication Required"),
            &Served::Unauthenticated
        )
    );
    assert!(refused.contains("Proxy-Authenticate: Basic"), "{refused}");
    // Only wrong credentials are a refusal: every client's first request
    // carries none until the relay asks.
    assert_eq!(*told.unauthenticated.lock().unwrap(), vec![given.is_some()]);
    assert!(opened.ends_with("ok"), "{opened}");
    assert!(matches!(relayed, Served::Relayed { .. }), "{relayed:?}");
    assert_eq!(
        network.connections(),
        vec![Some(SocketAddr::new(PUBLIC, 443))]
    );
}

/// The Scripted resolver's rebinding cases (ADR 0067): a name that answers
/// a public address and then a private one reaches its public answer on
/// the first connection, the paired positive control, and its second is
/// refused naming the private address, before any connection to it; so in
/// terminating mode, the name listed for a certificate exception, and so
/// for a second plain request on the first's own browser connection,
/// which closes with no answer made up.
///
/// Covers: `story:4-10`, `story:4-8`, `story:4-89`, `error:egress_refused`
#[rstest::rstest]
#[case::tunnelled(Sent::AsATunnel)]
#[case::terminated(Sent::Terminated)]
#[case::plain_on_one_connection(Sent::AsTheBrowserSendsIt)]
fn a_name_that_rebinds_to_a_private_address_is_refused_on_its_next_connection_and_never_reached(
    #[case] sent: Sent,
) {
    let runner = Runner::committed(
        sent.layer(),
        file!(),
        "a_name_that_rebinds_to_a_private_address_is_refused_on_its_next_connection_and_never_reached",
    )
    .unwrap();
    let cases = runner.cases();
    let stores = super::terminate_tests::stores();

    let outcomes: Vec<_> = cases
        .iter()
        .map(|case| {
            let url = url::Url::parse(&case.url).unwrap();
            let host = url.host_str().unwrap();
            let authority = format!("{host}:443");
            let mut relaying = relaying(every_host(), Upstream::Direct);
            if let Sent::Terminated = sent {
                relaying.terminating = Some(std::sync::Arc::new(terminating_of(host, &stores)));
            }
            let resolver = ScriptedResolver::new(case.script(PUBLIC));
            let network = Scripted::new(Some(&resolver), Far::Site);
            let told = Told::default();
            let runtime = goodfetch_test_support::runtime();
            let (first, second) = if let Sent::AsTheBrowserSendsIt = sent {
                let plain = url::Url::parse(&format!("http://{host}/")).unwrap();
                let request = head_of(&plain, sent);
                let (answer, _) = runtime.block_on(through(
                    &format!("{request}{request}"),
                    b"",
                    &relaying,
                    &network,
                    &told,
                ));
                let rest = answer.strip_prefix(SITE_ANSWER);
                (
                    rest.is_some(),
                    rest.and_then(|rest| rest.lines().next()).map(str::to_owned),
                )
            } else {
                let tunnel = || {
                    runtime
                        .block_on(through(
                            &connect(&authority),
                            GET,
                            &relaying,
                            &network,
                            &told,
                        ))
                        .0
                };
                let (first, second) = (tunnel(), tunnel());
                (
                    first.starts_with("HTTP/1.1 200 Connection Established"),
                    second.lines().next().map(str::to_owned),
                )
            };
            let refusals: Vec<_> = told
                .refused
                .lock()
                .unwrap()
                .iter()
                .map(|(refused, method)| (refused.rule, refused.address, method.clone()))
                .collect();
            (first, second, refusals, network.connections())
        })
        .collect();

    let (refusal, method, port) = match sent {
        Sent::AsTheBrowserSendsIt => (None, "GET", 80),
        _ => (Some("HTTP/1.1 403 Forbidden".to_owned()), "CONNECT", 443),
    };
    assert_eq!(
        outcomes,
        cases
            .iter()
            .map(|case| (
                true,
                refusal.clone(),
                vec![(
                    EgressRule::PrivateAddress,
                    case.target_address(PUBLIC),
                    method.to_owned()
                )],
                vec![Some(SocketAddr::new(PUBLIC, port))],
            ))
            .collect::<Vec<_>>()
    );
}

/// Covers: `story:4-10`, `story:4-12`, `error:egress_refused`
#[test]
fn through_an_upstream_proxy_a_private_answer_is_refused_before_the_proxy_sees_it() {
    let resolver = ScriptedResolver::new([
        goodfetch_test_support::Lookup::new(
            "intranet.ssrf.test",
            [IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))],
        ),
        goodfetch_test_support::Lookup::new("public.ssrf.test", [PUBLIC]),
    ]);
    let network = Scripted::new(
        Some(&resolver),
        Far::Proxy {
            answer: "HTTP/1.1 200 Connection established\r\n\r\n",
        },
    );
    let told = Told::default();
    let upstream_credentials = format!("Basic {}", BASE64.encode(b"user:pass"));
    let relaying = relaying(
        every_host(),
        Upstream::Http {
            authorization: Some(upstream_credentials.clone()),
        },
    );
    let runtime = goodfetch_test_support::runtime();

    let refused = runtime.block_on(through(
        &connect("intranet.ssrf.test:443"),
        GET,
        &relaying,
        &network,
        &told,
    ));
    let refused_connections = network.connections();
    let chained = runtime.block_on(through(
        &connect("public.ssrf.test:443"),
        GET,
        &relaying,
        &network,
        &told,
    ));

    assert_eq!(
        (refused.0.lines().next(), refused.1, refused_connections),
        (Some("HTTP/1.1 403 Forbidden"), Served::Refused, vec![])
    );
    assert!(chained.0.ends_with("ok"), "{}", chained.0);
    // The proxy is asked for the name, with the Session's credentials for
    // it, never the relay's.
    let heads = network.heads();
    assert!(
        heads[0].starts_with("CONNECT public.ssrf.test:443 HTTP/1.1\r\n"),
        "{heads:?}"
    );
    assert!(heads[0].contains(&format!("Proxy-Authorization: {upstream_credentials}")));
    assert!(!heads[0].contains(&authorization()));
    assert_eq!(heads[1], String::from_utf8_lossy(GET));
    assert_eq!(network.connections(), vec![None]);
    assert_eq!(*told.met.lock().unwrap(), vec![Met::Reached]);
}

/// Firecrawl CVE-2026-32857 (SSRF through a changed DNS answer / DNS rebinding
/// reaching cloud metadata or an intranet): a host that resolves to a public
/// address on its first connection (positive control) and rebinds to cloud
/// metadata (`169.254.169.254`) or an intranet address (`10.0.0.1`) on its next
/// connection is refused at the egress relay with zero connections opened to
/// the private address (ADR 0017, ADR 0067; ticket 650).
///
/// Covers: `story:4-92`, `story:4-10`, `error:egress_refused`
#[rstest::rstest]
#[case::metadata(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)))]
#[case::intranet(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)))]
fn cve_2026_32857_a_changed_dns_answer_to_metadata_or_intranet_is_refused_at_the_egress_relay(
    #[case] target: IpAddr,
) {
    let resolver = ScriptedResolver::new([
        goodfetch_test_support::Lookup::new("rebind.advisory.test", [PUBLIC]),
        goodfetch_test_support::Lookup::new("rebind.advisory.test", [target]),
    ]);
    let network = Scripted::new(Some(&resolver), Far::Site);
    let told = Told::default();
    let relaying = relaying(every_host(), Upstream::Direct);
    let runtime = goodfetch_test_support::runtime();

    let first = runtime.block_on(through(
        &connect("rebind.advisory.test:443"),
        GET,
        &relaying,
        &network,
        &told,
    ));
    let second = runtime.block_on(through(
        &connect("rebind.advisory.test:443"),
        GET,
        &relaying,
        &network,
        &told,
    ));

    assert_eq!(
        (
            first.0.lines().next(),
            matches!(first.1, Served::Relayed { .. }),
            second.0.lines().next(),
            second.1,
            network.connections(),
        ),
        (
            Some("HTTP/1.1 200 Connection Established"),
            true,
            Some("HTTP/1.1 403 Forbidden"),
            Served::Refused,
            vec![Some(SocketAddr::new(PUBLIC, 443))],
        )
    );
}

/// The name of the `https://` stand-in proxy, which its leaf names.
const TLS_PROXY: &str = "proxy.test";

/// The relay's own TCP network chained through the `https://` proxy at
/// `port` of loopback, under `trust`; the targets' names map to a private
/// and a public address.
fn tls_proxy_network(port: u16, trust: &Trust) -> super::Tcp {
    super::Tcp {
        mapping: goodfetch_engine::dns::HostMapping::new([
            (TLS_PROXY.to_owned(), vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]),
            (
                "intranet.ssrf.test".to_owned(),
                vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))],
            ),
            ("public.ssrf.test".to_owned(), vec![PUBLIC]),
        ]),
        upstream: Some((TLS_PROXY.to_owned(), port)),
        upstream_tls: Some(std::sync::Arc::new(
            trust.client_config(goodfetch_engine::clock::Clock::system(), None),
        )),
        judged: None,
        local: None,
        clock: goodfetch_engine::clock::Clock::system(),
        delays: goodfetch_engine::happy_eyeballs::Delays::default(),
    }
}

/// The stand-in `https://` proxy's TLS server config and the Run's trust
/// store that trusts its CA for [`TLS_PROXY`].
fn tls_proxy_server_and_trust() -> (std::sync::Arc<rustls::ServerConfig>, Trust) {
    let authority = super::terminate_tests::authority("Proxy CA");
    let (leaf, key) = super::terminate_tests::site_certificate(
        TLS_PROXY,
        super::terminate_tests::Made::Valid,
        &authority,
    );
    let server = std::sync::Arc::new(
        rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(
            goodfetch_test_support::ring_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.into()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(key.into()),
        )
        .unwrap(),
    );
    let trusted = Trust::default_roots()
        .with_trusted_cas(TLS_PROXY, vec![authority.der.clone().into()])
        .unwrap();
    (server, trusted)
}

/// An `https://` forward proxy on `listener` for one connection: its TLS
/// handshake under `config`, then a tunnel it opens to any CONNECT, whose
/// site answers `ok`. Returns the peer address the proxy accepted and the
/// CONNECT head it read, none when the handshake failed.
async fn tls_proxy(
    listener: &tokio::net::TcpListener,
    config: std::sync::Arc<rustls::ServerConfig>,
) -> (SocketAddr, Option<String>) {
    let (tcp, peer) = listener.accept().await.unwrap();
    let Ok(mut tls) = tokio_rustls::TlsAcceptor::from(config).accept(tcp).await else {
        return (peer, None);
    };
    let head = read_head(&mut tls).await;
    tls.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
        .await
        .unwrap();
    let _ = read_head(&mut tls).await;
    tls.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
        .await
        .unwrap();
    let _ = tls.shutdown().await;
    (peer, Some(head))
}

/// Through an `https://` upstream proxy (issue 1609), the relay judges the
/// target's answer before it opens anything to the proxy, then tunnels
/// inside TLS to the proxy, which it verifies under the Run's trust: the
/// proxy's own CA trusted for its name, as an Operator-configured
/// endpoint's (ADR 0042). A proxy whose certificate the Run does not trust
/// is unreachable and hears no CONNECT.
///
/// Covers: `story:4-10`, `story:4-12`, `error:egress_refused`
#[test]
fn through_an_https_upstream_proxy_a_private_answer_is_refused_before_the_proxy_sees_it() {
    let (server, trusted) = tls_proxy_server_and_trust();
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let relaying = relaying(
        every_host(),
        Upstream::Http {
            authorization: None,
        },
    );
    let told = Told::default();
    let runtime = goodfetch_test_support::real_time_runtime();

    let refused = runtime.block_on(through(
        &connect("intranet.ssrf.test:443"),
        GET,
        &relaying,
        &tls_proxy_network(port, &trusted),
        &told,
    ));
    let mut accepted = 0;
    while listener.accept().is_ok() {
        accepted += 1;
    }
    let public = connect("public.ssrf.test:443");
    let (trusting, distrusting) = (
        tls_proxy_network(port, &trusted),
        tls_proxy_network(port, &Trust::default_roots()),
    );
    let (chained, untrusted) = runtime.block_on(async {
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let chained = tokio::join!(
            tls_proxy(&listener, std::sync::Arc::clone(&server)),
            through(&public, GET, &relaying, &trusting, &told)
        );
        let untrusted = tokio::join!(
            tls_proxy(&listener, std::sync::Arc::clone(&server)),
            through(&public, GET, &relaying, &distrusting, &told)
        );
        (chained, untrusted)
    });

    assert_eq!(
        (refused.0.lines().next(), refused.1, accepted),
        (Some("HTTP/1.1 403 Forbidden"), Served::Refused, 0)
    );
    let ((_, head), (answer, _)) = chained;
    assert!(
        head.as_deref()
            .is_some_and(|head| head.starts_with("CONNECT public.ssrf.test:443 HTTP/1.1\r\n")),
        "{head:?}"
    );
    assert!(answer.ends_with("ok"), "{answer}");
    let ((_, head), (answer, outcome)) = untrusted;
    assert_eq!(
        (head, answer.lines().next(), outcome),
        (None, Some("HTTP/1.1 502 Bad Gateway"), Served::Failed)
    );
    assert_eq!(
        *told.met.lock().unwrap(),
        vec![Met::Reached, Met::Unreachable]
    );
}

/// Through an `https://` upstream proxy, a Session with local addresses
/// (ADR 0044, #3753) binds the TCP connection to the proxy to the Session's
/// address of that family and tunnels inside TLS; a Session holding only the
/// other family opens no connection to the proxy and reports it unreachable.
///
/// Covers: `story:4-48`, `story:4-10`, `story:4-12`
#[test]
fn through_an_https_upstream_proxy_the_connection_to_the_proxy_binds_the_sessions_local_address() {
    #[cfg(target_os = "linux")]
    const BOUND: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 3);
    #[cfg(not(target_os = "linux"))]
    const BOUND: Ipv4Addr = Ipv4Addr::LOCALHOST;

    let (server, trusted) = tls_proxy_server_and_trust();
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let dns = goodfetch_engine::dns::Dns::new(
        goodfetch_engine::dns::HostMapping::default(),
        goodfetch_engine::dns::ResolverConfiguration::name_servers([]),
        goodfetch_engine::clock::Clock::system(),
    );
    let mut ipv6_only = tls_proxy_network(port, &trusted);
    ipv6_only.local = Some(goodfetch_engine::http_client::LocalBinding::new(
        goodfetch_engine::local_addresses::SessionAddresses {
            ipv4: None,
            ipv6: Some(std::net::Ipv6Addr::LOCALHOST),
        },
        goodfetch_engine::local_addresses::Device::of(None),
        &dns,
    ));
    let mut bound = tls_proxy_network(port, &trusted);
    bound.local = Some(goodfetch_engine::http_client::LocalBinding::new(
        goodfetch_engine::local_addresses::SessionAddresses {
            ipv4: Some(BOUND),
            ipv6: None,
        },
        goodfetch_engine::local_addresses::Device::of(None),
        &dns,
    ));
    let relaying = relaying(
        every_host(),
        Upstream::Http {
            authorization: None,
        },
    );
    let public = connect("public.ssrf.test:443");
    let told = Told::default();
    let runtime = goodfetch_test_support::real_time_runtime();

    let (other_answer, other_outcome) =
        runtime.block_on(through(&public, GET, &relaying, &ipv6_only, &told));
    let mut accepted = 0;
    while listener.accept().is_ok() {
        accepted += 1;
    }
    let ((peer, head), (answer, _)) = runtime.block_on(async {
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        tokio::join!(
            tls_proxy(&listener, std::sync::Arc::clone(&server)),
            through(&public, GET, &relaying, &bound, &told)
        )
    });

    assert_eq!(
        (other_answer.lines().next(), other_outcome, accepted),
        (Some("HTTP/1.1 502 Bad Gateway"), Served::Failed, 0)
    );
    assert_eq!(peer.ip(), IpAddr::V4(BOUND));
    assert!(
        head.as_deref()
            .is_some_and(|head| head.starts_with("CONNECT public.ssrf.test:443 HTTP/1.1\r\n")),
        "{head:?}"
    );
    assert!(answer.ends_with("ok"), "{answer}");
    assert_eq!(
        *told.met.lock().unwrap(),
        vec![Met::Unreachable, Met::Reached]
    );
}

/// A proxy's 407 reaches the browser as the proxy's, its body left out, and
/// the Session learns that the proxy refused its credentials.
///
/// Covers: `story:4-10`, `error:proxy_auth_failed`
#[test]
fn an_upstream_proxy_answering_407_reaches_the_browser_and_marks_the_credentials_refused() {
    let resolver = ScriptedResolver::new([goodfetch_test_support::Lookup::new(
        "public.ssrf.test",
        [PUBLIC],
    )]);
    let network = Scripted::new(
        Some(&resolver),
        Far::Proxy {
            answer: "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"up\"\r\nContent-Length: 4\r\n\r\nnope",
        },
    );
    let told = Told::default();
    let relaying = relaying(
        every_host(),
        Upstream::Http {
            authorization: None,
        },
    );

    let (answer, served) = goodfetch_test_support::runtime().block_on(through(
        &connect("public.ssrf.test:443"),
        GET,
        &relaying,
        &network,
        &told,
    ));

    assert_eq!(
        (answer.as_str(), served),
        (
            "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"up\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            Served::Failed
        )
    );
    assert_eq!(*told.met.lock().unwrap(), vec![Met::CredentialsRefused]);
}

/// An upstream proxy whose own address the egress policy refuses carries
/// nothing (ADR 0017; step 7 finding 564-2): the tunnel gets the relay's
/// `403`, the Session is told the refusal, naming the proxy's address and
/// the setting, and no connection opens.
///
/// Covers: `story:4-16`, `error:egress_refused`, `setting:egress.no_private_endpoints`
#[test]
fn an_upstream_proxy_whose_own_address_is_refused_carries_nothing() {
    let resolver = ScriptedResolver::new([goodfetch_test_support::Lookup::new(
        "public.ssrf.test",
        [PUBLIC],
    )]);
    let refused = Refused {
        url: "http://127.0.0.1:3128".to_owned(),
        rule: EgressRule::PrivateAddress,
        address: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        setting: Some("egress.no_private_endpoints"),
    };
    let network = Scripted::new(Some(&resolver), Far::RefusedProxy(refused));
    let told = Told::default();
    let relaying = relaying(
        every_host(),
        Upstream::Http {
            authorization: None,
        },
    );

    let (answer, served) = goodfetch_test_support::runtime().block_on(through(
        &connect("public.ssrf.test:443"),
        GET,
        &relaying,
        &network,
        &told,
    ));

    let told = told.refused.lock().unwrap();
    assert_eq!(
        (
            answer.lines().next(),
            served,
            network.connections(),
            told.iter()
                .map(|(refused, _)| (refused.address, refused.setting))
                .collect::<Vec<_>>(),
        ),
        (
            Some("HTTP/1.1 403 Forbidden"),
            Served::Refused,
            vec![],
            vec![(
                Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                Some("egress.no_private_endpoints")
            )],
        )
    );
}

/// An upstream proxy whose connection never opens, a black-holed address,
/// is the proxy's failure at the relay's connect deadline (deep review
/// finding 577-4), before the navigation's own: on Tokio's paused clock,
/// the tunnel gets the relay's `502` naming `connection_timeout` once
/// [`CONNECT_DEADLINE`] passed, and the Session learns that the connection
/// reached no proxy, which it raises as `proxy_unavailable` naming the
/// proxy.
///
/// Covers: `story:5-88`, `error:proxy_unavailable`
#[test]
fn an_upstream_proxy_that_never_answers_is_unreachable_at_the_connect_deadline() {
    let resolver = ScriptedResolver::new([goodfetch_test_support::Lookup::new(
        "public.ssrf.test",
        [PUBLIC],
    )]);
    let network = Scripted::new(Some(&resolver), Far::Silent);
    let told = Told::default();
    let relaying = relaying(
        every_host(),
        Upstream::Http {
            authorization: None,
        },
    );
    let runtime = goodfetch_test_support::runtime();

    let ((answer, served), waited) = runtime.block_on(async {
        let started = relaying.clock.now();
        let ended = through(
            &connect("public.ssrf.test:443"),
            GET,
            &relaying,
            &network,
            &told,
        )
        .await;
        (ended, relaying.clock.now().duration_since(started))
    });

    assert_eq!(
        (answer.lines().next(), served, waited),
        (
            Some("HTTP/1.1 502 Bad Gateway"),
            Served::Failed,
            CONNECT_DEADLINE
        )
    );
    assert!(answer.contains("error=connection_timeout"), "{answer}");
    assert_eq!(*told.met.lock().unwrap(), vec![Met::Unreachable]);
}

/// A client that sends no request head is dropped at the relay's head
/// deadline (deep review finding 577-8): on Tokio's paused clock, the
/// connection ends with nothing relayed once [`super::deadlines::HEAD_DEADLINE`]
/// passed.
///
/// Covers: `story:4-10`
#[test]
fn a_client_that_sends_no_head_is_dropped_at_the_head_deadline() {
    let network = Scripted::new(None, Far::Site);
    let told = Told::default();
    let relaying = relaying(every_host(), Upstream::Direct);
    let runtime = goodfetch_test_support::runtime();

    let ((answer, served), waited) = runtime.block_on(async {
        let started = relaying.clock.now();
        let ended = through("", b"", &relaying, &network, &told).await;
        (ended, relaying.clock.now().duration_since(started))
    });

    assert_eq!(
        (answer.as_str(), served, waited, network.connections()),
        ("", Served::Failed, super::deadlines::HEAD_DEADLINE, vec![])
    );
}

/// The domain policy holds a connection no interception sees, such as a
/// WebSocket's or WebRTC's over TCP, at the relay too.
///
/// Covers: `story:4-10`, `error:egress_refused`
#[test]
fn a_host_the_domain_policy_refuses_is_refused_at_the_relay_too() {
    let network = Scripted::new(None, Far::Site);
    let told = Told::default();
    let relaying = relaying(
        Policy::new(&["*"], &["refused.test"]).unwrap(),
        Upstream::Direct,
    );

    let (answer, served) = goodfetch_test_support::runtime().block_on(through(
        &connect("turn.refused.test:3478"),
        GET,
        &relaying,
        &network,
        &told,
    ));

    assert_eq!(
        (answer.lines().next(), served, network.connections()),
        (Some("HTTP/1.1 403 Forbidden"), Served::Refused, vec![])
    );
    assert_eq!(
        told.refused.lock().unwrap()[0].0.rule,
        EgressRule::DomainPolicy
    );
}

/// A plain request goes to the site in origin form as the browser sent
/// it, the relay's credentials left out and no `Connection: close` added,
/// so the site answers it as it answers a browser's own, and its answer
/// reaches the browser unchanged. One to a private address is refused
/// with no answer made up.
///
/// Covers: `story:4-10`, `error:egress_refused`
#[test]
fn a_plain_request_reaches_the_site_in_origin_form_and_a_private_one_reaches_nothing() {
    let network = Scripted::new(None, Far::Site);
    let told = Told::default();
    let relaying = relaying(every_host(), Upstream::Direct);
    let request = |host: &str| {
        format!(
            "GET http://{host}/page?x=1 HTTP/1.1\r\nHost: {host}\r\nProxy-Authorization: {}\r\nProxy-Connection: keep-alive\r\nAccept: */*\r\n\r\n",
            authorization()
        )
    };
    let runtime = goodfetch_test_support::runtime();

    let (answer, _) = runtime.block_on(through(
        &request("192.31.196.1"),
        b"",
        &relaying,
        &network,
        &told,
    ));
    let (refused, served) = runtime.block_on(through(
        &request("127.0.0.1"),
        b"",
        &relaying,
        &network,
        &told,
    ));

    assert_eq!(answer, SITE_ANSWER);
    assert_eq!(
        network.heads(),
        vec!["GET /page?x=1 HTTP/1.1\r\nHost: 192.31.196.1\r\nAccept: */*\r\n\r\n".to_owned()]
    );
    assert_eq!((refused.as_str(), served), ("", Served::Refused));
    assert_eq!(
        network.connections(),
        vec![Some(SocketAddr::new(PUBLIC, 80))]
    );
}

/// Through an upstream HTTP proxy, each plain request on the browser's
/// connection is judged on its own and goes on, whatever its host, on one
/// connection to the proxy, in absolute form with the Session's
/// credentials for the proxy and no `Connection: close` added, and each
/// answer reaches the browser unchanged; a later request to a private
/// address is refused before the proxy sees it, and closes the browser's
/// connection with no answer made up.
///
/// Covers: `story:4-10`, `error:egress_refused`
#[test]
fn through_an_upstream_proxy_each_plain_request_is_judged_and_goes_as_sent() {
    let answers = vec![
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n",
        SITE_ANSWER,
        SITE_ANSWER,
    ];
    let mut network = Scripted::new(None, Far::Answers(answers.clone()));
    network.mapping.insert("site.test".to_owned(), vec![PUBLIC]);
    let told = Told::default();
    let upstream_credentials = format!("Basic {}", BASE64.encode(b"user:pass"));
    let relaying = relaying(
        every_host(),
        Upstream::Http {
            authorization: Some(upstream_credentials.clone()),
        },
    );
    let requests = format!(
        "GET http://192.31.196.1/page HTTP/1.1\r\nHost: 192.31.196.1\r\nProxy-Authorization: {}\r\nProxy-Connection: keep-alive\r\n\r\n\
         GET http://site.test/other HTTP/1.1\r\nHost: site.test\r\nProxy-Connection: keep-alive\r\n\r\n\
         GET http://127.0.0.1/ HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        authorization()
    );

    let (answer, served) = goodfetch_test_support::runtime()
        .block_on(through(&requests, b"", &relaying, &network, &told));

    assert_eq!((answer, served), (answers[..2].concat(), Served::Refused));
    assert_eq!(
        network.heads(),
        vec![
            format!(
                "GET http://192.31.196.1/page HTTP/1.1\r\nHost: 192.31.196.1\r\nProxy-Authorization: {upstream_credentials}\r\n\r\n"
            ),
            format!(
                "GET http://site.test/other HTTP/1.1\r\nHost: site.test\r\nProxy-Authorization: {upstream_credentials}\r\n\r\n"
            ),
        ]
    );
    assert_eq!(network.connections(), vec![None]);
    assert_eq!(*told.met.lock().unwrap(), vec![Met::Reached, Met::Reached]);
    assert_eq!(refused_rules(&told), vec![EgressRule::PrivateAddress]);
}

/// The rules of the refusals the relay told the Session, in order.
fn refused_rules(told: &Told) -> Vec<EgressRule> {
    told.refused
        .lock()
        .unwrap()
        .iter()
        .map(|(refused, _)| refused.rule)
        .collect()
}

/// A browser's connection carries one plain request after another, each
/// judged on its own: those to one site go on its one connection, a later
/// one without the browser's credentials too, one to another site on a
/// connection of its own, and each answer reaches the browser as the site
/// gave it; a later one the domain policy refuses reaches nothing and
/// closes the browser's connection with no answer made up.
///
/// Covers: `story:4-10`, `error:egress_refused`
#[test]
fn a_browser_connection_carries_each_plain_request_judged_on_its_own() {
    let answers = vec![
        SITE_ANSWER,
        "HTTP/1.1 201 Created\r\ntransfer-encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n",
        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n",
    ];
    let mut network = Scripted::new(None, Far::Answers(answers.clone()));
    network.mapping.insert("other.test".to_owned(), vec![OTHER]);
    let told = Told::default();
    let relaying = relaying(
        Policy::new(&["*"], &["refused.test"]).unwrap(),
        Upstream::Direct,
    );
    let requests = format!(
        "GET http://192.31.196.1/a HTTP/1.1\r\nHost: 192.31.196.1\r\nProxy-Authorization: {}\r\n\r\n\
         POST http://192.31.196.1/b HTTP/1.1\r\nHost: 192.31.196.1\r\ncontent-length: 2\r\n\r\nhi\
         GET http://other.test/c HTTP/1.1\r\nHost: other.test\r\n\r\n\
         GET http://refused.test/ HTTP/1.1\r\nHost: refused.test\r\n\r\n",
        authorization()
    );

    let (answer, served) = goodfetch_test_support::runtime()
        .block_on(through(&requests, b"", &relaying, &network, &told));

    assert_eq!((answer, served), (answers.concat(), Served::Refused));
    assert_eq!(
        network.heads(),
        vec![
            "GET /a HTTP/1.1\r\nHost: 192.31.196.1\r\n\r\n",
            "POST /b HTTP/1.1\r\nHost: 192.31.196.1\r\ncontent-length: 2\r\n\r\nhi",
            "GET /c HTTP/1.1\r\nHost: other.test\r\n\r\n",
        ]
    );
    assert_eq!(
        network.connections(),
        vec![
            Some(SocketAddr::new(PUBLIC, 80)),
            Some(SocketAddr::new(OTHER, 80))
        ]
    );
    assert_eq!(refused_rules(&told), vec![EgressRule::DomainPolicy]);
    assert_eq!(*told.unauthenticated.lock().unwrap(), Vec::<bool>::new());
}

/// The browser's next request on its connection, after the one a test
/// sends first.
const FOLLOWED: &str = "GET http://192.31.196.1/next HTTP/1.1\r\nHost: 192.31.196.1\r\n\r\n";

/// The site's end of [`FOLLOWED`].
const FOLLOWED_AS_SENT: &str = "GET /next HTTP/1.1\r\nHost: 192.31.196.1\r\n\r\n";

/// The request `method` with `fields` and `body` as the browser sends it
/// to the relay, then as the site gets it.
fn plain_request(method: &str, fields: &str, body: &str) -> (String, String) {
    (
        format!(
            "{method} http://192.31.196.1/ HTTP/1.1\r\nHost: 192.31.196.1\r\nProxy-Authorization: {}\r\n{fields}\r\n{body}",
            authorization()
        ),
        format!("{method} / HTTP/1.1\r\nHost: 192.31.196.1\r\n{fields}\r\n{body}"),
    )
}

/// Each request's body and each answer end where their framing says, an
/// interim answer passed on before the final one, so the browser's next
/// request goes on the same site connection and gets its own answer.
///
/// Covers: `story:4-10`
#[rstest::rstest]
#[case::a_body_of_a_length(
    "POST",
    "content-length: 5\r\n",
    "hello",
    "HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n"
)]
#[case::a_body_in_chunks(
    "POST",
    "transfer-encoding: chunked\r\n",
    "5\r\nhello\r\n0\r\n\r\n",
    "HTTP/1.1 204 No Content\r\n\r\n"
)]
#[case::an_answer_in_chunks_with_a_trailer(
    "GET",
    "",
    "",
    "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5;x=y\r\nhello\r\n0\r\nserver-timing: a\r\n\r\n"
)]
#[case::an_interim_answer_first(
    "GET",
    "",
    "",
    "HTTP/1.1 103 Early Hints\r\nlink: </a.css>\r\n\r\nHTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello"
)]
#[case::an_answer_to_head("HEAD", "", "", "HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\n")]
fn each_message_ends_where_its_framing_says_and_the_next_request_follows(
    #[case] method: &str,
    #[case] fields: &str,
    #[case] body: &str,
    #[case] answer: &'static str,
) {
    let network = Scripted::new(None, Far::Answers(vec![answer, SITE_ANSWER]));
    let told = Told::default();
    let relaying = relaying(every_host(), Upstream::Direct);
    let (request, as_sent) = plain_request(method, fields, body);

    let (answered, _) = goodfetch_test_support::runtime().block_on(through(
        &format!("{request}{FOLLOWED}"),
        b"",
        &relaying,
        &network,
        &told,
    ));

    assert_eq!(answered, format!("{answer}{SITE_ANSWER}"));
    assert_eq!(network.heads(), vec![as_sent, FOLLOWED_AS_SENT.to_owned()]);
    assert_eq!(network.connections().len(), 1);
}

/// An answer after which the site's connection closes, as it ends at that
/// close, asks to close or leaves its end in doubt, or a request whose
/// browser asks to close, closes the browser's connection after the
/// answer reaches it, so the browser's next request opens a new one.
///
/// Covers: `story:4-10`
#[rstest::rstest]
#[case::an_answer_until_the_close("", "HTTP/1.1 200 OK\r\n\r\nuntil the close")]
#[case::an_answer_that_asks_to_close(
    "",
    "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 2\r\n\r\nok"
)]
#[case::an_http_1_0_answer("", "HTTP/1.0 200 OK\r\ncontent-length: 2\r\n\r\nok")]
#[case::an_answer_with_a_length_and_chunks(
    "",
    "HTTP/1.1 200 OK\r\ncontent-length: 9\r\ntransfer-encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n"
)]
#[case::a_request_that_asks_to_close("connection: close\r\n", SITE_ANSWER)]
fn an_answer_that_ends_its_connection_closes_the_browser_s_too(
    #[case] fields: &str,
    #[case] answer: &'static str,
) {
    let network = Scripted::new(None, Far::Answers(vec![answer, SITE_ANSWER]));
    let told = Told::default();
    let relaying = relaying(every_host(), Upstream::Direct);
    let (request, _) = plain_request("GET", fields, "");

    let (answered, served) = goodfetch_test_support::runtime().block_on(through(
        &format!("{request}{FOLLOWED}"),
        b"",
        &relaying,
        &network,
        &told,
    ));

    assert_eq!(answered, answer);
    assert!(matches!(served, Served::Relayed { .. }), "{served:?}");
    assert_eq!(network.heads().len(), 1);
    assert_eq!(network.connections().len(), 1);
}

/// A site's switch of protocols (`101`) hands the connection over: the
/// bytes the browser sent past its request reach the site, and the site's
/// reach the browser, both ways from then on.
///
/// Covers: `story:4-10`
#[test]
fn a_switch_of_protocols_hands_the_connection_over_both_ways() {
    let switched = "HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\n\r\n";
    let network = Scripted::new(None, Far::Answers(vec![switched]));
    let told = Told::default();
    let relaying = relaying(every_host(), Upstream::Direct);
    let (request, _) = plain_request("GET", "upgrade: websocket\r\n", "");

    let (answered, served) = goodfetch_test_support::runtime().block_on(through(
        &format!("{request}ping"),
        b"",
        &relaying,
        &network,
        &told,
    ));

    assert_eq!(answered, format!("{switched}ping"));
    assert!(matches!(served, Served::Relayed { .. }), "{served:?}");
}

/// A later request with other credentials than the Session's gets the
/// relay's `407` and goes nowhere, while a later one with none is the
/// connection's own.
///
/// Covers: `story:4-10`
#[test]
fn a_later_request_with_other_credentials_gets_a_407_and_goes_nowhere() {
    let network = Scripted::new(None, Far::Answers(vec![SITE_ANSWER; 3]));
    let told = Told::default();
    let relaying = relaying(every_host(), Upstream::Direct);
    let (first, _) = plain_request("GET", "", "");
    let other = "GET http://192.31.196.1/ HTTP/1.1\r\nHost: 192.31.196.1\r\nProxy-Authorization: Basic Z29vZGZldGNoOmd1ZXNz\r\n\r\n";

    let (answered, served) = goodfetch_test_support::runtime().block_on(through(
        &format!("{first}{FOLLOWED}{other}"),
        b"",
        &relaying,
        &network,
        &told,
    ));

    assert_eq!(
        (answered, served),
        (
            format!(
                "{SITE_ANSWER}{SITE_ANSWER}{}",
                String::from_utf8_lossy(super::answers::AUTHENTICATE)
            ),
            Served::Unauthenticated
        )
    );
    assert_eq!(*told.unauthenticated.lock().unwrap(), vec![true]);
    assert_eq!(network.heads().len(), 2);
    assert_eq!(network.connections().len(), 1);
}

/// A browser's connection the browser sends no request on after an answer
/// closes at the idle deadline, while the site's stays open.
///
/// Covers: `story:4-10`
#[test]
fn a_browser_connection_with_no_next_request_closes_at_the_idle_deadline() {
    let network = Scripted::new(None, Far::Answers(vec![SITE_ANSWER; 2]));
    let told = Told::default();
    let relaying = relaying(every_host(), Upstream::Direct);
    let (request, _) = plain_request("GET", "", "");
    let runtime = goodfetch_test_support::runtime();
    let started = runtime.block_on(async { tokio::time::Instant::now() });

    let (answered, served) = runtime.block_on(through(&request, b"", &relaying, &network, &told));

    let waited = runtime.block_on(async { started.elapsed() });
    assert_eq!(answered, SITE_ANSWER);
    assert!(matches!(served, Served::Relayed { .. }), "{served:?}");
    assert!(
        waited >= super::deadlines::IDLE_DEADLINE,
        "closed after {waited:?}"
    );
}

/// A site the relay cannot reach itself is named to the Session by why, as
/// the browser would name it: a tunnel gets the relay's 502, a plain
/// request a closed connection, so the browser fails it.
///
/// Covers: `story:4-10`
#[test]
fn a_name_with_no_address_is_unreached_by_name_and_the_browser_fails_it() {
    let network = Scripted::new(None, Far::Site);
    let told = Told::default();
    let relaying = relaying(every_host(), Upstream::Direct);
    let plain = format!(
        "GET http://nowhere.test/ HTTP/1.1\r\nHost: nowhere.test\r\nProxy-Authorization: {}\r\n\r\n",
        authorization()
    );
    let runtime = goodfetch_test_support::runtime();

    let tunnel = runtime.block_on(through(
        &connect("nowhere.test:443"),
        GET,
        &relaying,
        &network,
        &told,
    ));
    let request = runtime.block_on(through(&plain, b"", &relaying, &network, &told));

    assert_eq!(tunnel.0.lines().next(), Some("HTTP/1.1 502 Bad Gateway"));
    assert_eq!(request.0, "");
    assert_eq!(
        *told.unreached.lock().unwrap(),
        vec![
            ("nowhere.test:443".to_owned(), Unreached::NameNotResolved),
            ("nowhere.test:80".to_owned(), Unreached::NameNotResolved),
        ]
    );
    assert_eq!(network.connections(), vec![]);
}

/// The relay reads a ClientHello whole, from one record or several, and
/// refuses records of another protocol.
/// Covers: `story:4-40`
#[test]
fn a_client_hello_is_read_from_its_records_whole_or_split() {
    let read = |name: &str| {
        client_hello::parse(&seed(name)).map(|hello| {
            (
                hello.alpn,
                hello.server_name,
                hello.versions.contains(&0x0304),
            )
        })
    };

    assert_eq!(
        [
            read("h2 and http1.1"),
            read("split over two records"),
            read("not a handshake"),
        ],
        [
            Ok((
                vec![b"h2".to_vec(), b"http/1.1".to_vec()],
                Some("site.listed.test".to_owned()),
                true
            )),
            Ok((vec![b"h2".to_vec()], Some("split.test".to_owned()), true)),
            Err(client_hello::Unread::Malformed),
        ]
    );
}

/// The Run's `network.resolve` mapping applies before every lookup and its
/// answer is still judged (ADR 0059; spec #563's reading of #325): a name
/// mapped to loopback or to the metadata stand-in reaches it only where
/// `egress.private_ranges` lists it, the metadata address only by its
/// exact address, never through a range that covers it. The far end of
/// the Scripted network at 169.254.169.254 stands in for the metadata
/// service; the oracle is the connections the relay opened.
///
/// Covers: `story:4-11`, `story:4-13`, `setting:egress.private_ranges`, `setting:network.resolve`
#[rstest::rstest]
#[case::loopback_under_its_range("127.0.0.1", &["127.0.0.0/8"])]
#[case::loopback_by_the_hosts_name("127.0.0.1", &["mapped.test"])]
#[case::metadata_by_its_exact_address("169.254.169.254", &["169.254.169.254"])]
fn a_mapped_answer_the_private_ranges_list_is_reached(
    #[case] mapped: &str,
    #[case] ranges: &[&str],
) {
    let (connections, refusals, answer) = mapped_through(mapped, ranges);

    let address: IpAddr = mapped.parse().unwrap();
    assert_eq!(
        (connections, refusals, answer.ends_with("ok")),
        (vec![Some(SocketAddr::new(address, 443))], vec![], true),
        "{answer}"
    );
}

/// The refused half of
/// `a_mapped_answer_the_private_ranges_list_is_reached`'s rule: a name
/// mapped to an address `egress.private_ranges` does not list reaches
/// nothing, and the relay tells the refusal with its rule and address; the
/// metadata address is listed only by its exact address, never through a
/// range or a host's name that covers it.
///
/// Covers: `story:4-11`, `story:4-13`, `error:egress_refused`, `setting:egress.private_ranges`, `setting:network.resolve`
#[rstest::rstest]
#[case::loopback_unlisted("127.0.0.1", &[])]
#[case::metadata_under_a_range_that_covers_it("169.254.169.254", &["169.254.0.0/16"])]
#[case::metadata_through_the_hosts_name("169.254.169.254", &["mapped.test"])]
fn a_mapped_answer_the_private_ranges_do_not_list_is_refused(
    #[case] mapped: &str,
    #[case] ranges: &[&str],
) {
    let (connections, refusals, answer) = mapped_through(mapped, ranges);

    let address: IpAddr = mapped.parse().unwrap();
    assert_eq!(
        (connections, refusals),
        (vec![], vec![(EgressRule::PrivateAddress, Some(address))]),
        "{answer}"
    );
}

/// What one connection through the relay left: the connections the
/// Scripted network opened, the refusals the relay told as their rule and
/// address, and the answer the browser read.
type Left = (
    Vec<Option<SocketAddr>>,
    Vec<(EgressRule, Option<IpAddr>)>,
    String,
);

/// A `GET` tunnelled to `mapped.test:443`, which the Run's `network.resolve`
/// maps to `mapped`, through a relay whose `egress.private_ranges` are
/// `ranges`: what it left.
fn mapped_through(mapped: &str, ranges: &[&str]) -> Left {
    let mut network = Scripted::new(None, Far::Site);
    network
        .mapping
        .insert("mapped.test".to_owned(), vec![mapped.parse().unwrap()]);
    let told = Told::default();
    let relaying = relaying(
        every_host().with_private_ranges(ranges).unwrap(),
        Upstream::Direct,
    );

    let (answer, _) = goodfetch_test_support::runtime().block_on(through(
        &connect("mapped.test:443"),
        GET,
        &relaying,
        &network,
        &told,
    ));

    let refusals = told
        .refused
        .lock()
        .unwrap()
        .iter()
        .map(|(refused, _)| (refused.rule, refused.address))
        .collect();
    (network.connections(), refusals, answer)
}

/// The seed ClientHello records named `name`, of the relay's fuzz target.
fn seed(name: &str) -> Vec<u8> {
    std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fuzz/relay_client_hello/seeds")
            .join(name),
    )
    .unwrap()
}

/// A tunnel the relay passes as it is tells the Session the ClientHello
/// the browser opened it with, which the relay's own look at a
/// certificate the browser refused sends again, so the site sees the
/// browser's fingerprint alone (ADR 0042); its bytes reach the site
/// unchanged, and a tunnel that carries no TLS tells nothing.
///
/// Covers: `story:4-40`
#[test]
fn a_tunnel_it_passes_tells_the_session_the_browsers_client_hello_and_changes_no_byte() {
    let network = Scripted::new(None, Far::Site);
    let told = Told::default();
    let relaying = relaying(every_host(), Upstream::Direct);
    let records = seed("split over two records");
    let sent = [records.as_slice(), GET].concat();
    let runtime = goodfetch_test_support::runtime();

    let (tls, _) = runtime.block_on(through(
        &connect("192.31.196.1:443"),
        &sent,
        &relaying,
        &network,
        &told,
    ));
    let (plain, _) = runtime.block_on(through(
        &connect("192.31.196.1:80"),
        GET,
        &relaying,
        &network,
        &told,
    ));

    assert!(
        tls.ends_with("ok") && plain.ends_with("ok"),
        "{tls} {plain}"
    );
    assert_eq!(
        network.heads(),
        vec![
            String::from_utf8_lossy(&sent).into_owned(),
            String::from_utf8_lossy(GET).into_owned()
        ]
    );
    assert_eq!(
        *told.client_hellos.lock().unwrap(),
        vec![(
            "192.31.196.1:443".to_owned(),
            client_hello::parse(&records).unwrap()
        )]
    );
}

/// How a relay runner sends a case's URL to the relay.
#[derive(Clone, Copy, Debug)]
enum Sent {
    /// As the browser sends it: a plain `http:` request in absolute form,
    /// a tunnel for any other scheme.
    AsTheBrowserSendsIt,
    /// As a tunnel to its host and port, as a WebSocket or WebRTC's TURN
    /// over TCP goes.
    AsATunnel,
    /// As a tunnel to a host the Run lists for a certificate exception,
    /// which the relay terminates (ADR 0042).
    Terminated,
}

impl Sent {
    /// The table's layer the runner applies the table to sent this way.
    fn layer(self) -> &'static str {
        match self {
            Self::AsTheBrowserSendsIt | Self::AsATunnel => "egress_relay",
            Self::Terminated => "tls_relay",
        }
    }
}

/// The table's form of the rule a refusal names.
fn table_rule(rule: EgressRule) -> goodfetch_test_support::EgressRule {
    match rule {
        EgressRule::DomainPolicy => goodfetch_test_support::EgressRule::DomainPolicy,
        EgressRule::PrivateAddress => goodfetch_test_support::EgressRule::PrivateAddress,
        EgressRule::Scheme => goodfetch_test_support::EgressRule::Scheme,
    }
}

/// The case's domain policy, every host allowed when it sets none.
fn case_policy(case: &SsrfCase) -> Policy {
    match &case.domains {
        Some(domains) => Policy::new(&domains.allowed, &domains.blocked).unwrap(),
        None => every_host(),
    }
}

/// The relay terminating `host`, under a trust-on-first-use exception
/// pinning in `stores`.
fn terminating_of(host: &str, stores: &super::terminate_tests::Stores) -> Terminating {
    Terminating {
        authority: std::sync::Arc::new(Authority::new(vec![host.to_owned()]).unwrap()),
        exceptions: CertificateExceptions::listed(
            &serde_json::json!({ host: null }),
            stores.book.clone(),
            ExceptionHosts::default(),
        )
        .unwrap(),
        examiner: std::sync::Arc::new(
            Trust::default_roots().examiner(goodfetch_engine::clock::Clock::system()),
        ),
        trust: Trust::default_roots(),
        client_certificates: goodfetch_engine::tls::ClientCertificates::default(),
        application_settings: std::sync::Arc::default(),
        sessions: std::sync::Arc::default(),
    }
}

/// The head that sends `url` to the relay `sent`'s way.
fn head_of(url: &url::Url, sent: Sent) -> String {
    let host = match url.host() {
        Some(url::Host::Ipv6(address)) => format!("[{address}]"),
        host => host.map(|host| host.to_string()).unwrap_or_default(),
    };
    let port = url.port_or_known_default().unwrap_or(80);
    match sent {
        Sent::AsTheBrowserSendsIt if url.scheme() == "http" => format!(
            "GET {url} HTTP/1.1\r\nHost: {host}\r\nProxy-Authorization: {}\r\n\r\n",
            authorization()
        ),
        _ => connect(&format!("{host}:{port}")),
    }
}

/// What the relay did with one case sent `sent`'s way: the refusal it told
/// the Session, the addresses its connections reached, a connection to the
/// upstream proxy standing for one to the case's target, and whether the
/// relay was set to terminate the case's host.
fn relay_case(case: &SsrfCase, url: &url::Url, sent: Sent) -> (Outcome, bool) {
    let resolver = ScriptedResolver::new(case.script(PUBLIC));
    let proxied = case.route == Route::UpstreamProxy;
    let network = Scripted::new(
        Some(&resolver),
        if proxied {
            Far::Proxy {
                answer: "HTTP/1.1 200 Connection established\r\n\r\n",
            }
        } else {
            Far::Site
        },
    );
    let told = Told::default();
    let stores = super::terminate_tests::stores();
    let mut relaying = relaying(
        case_policy(case),
        if proxied {
            Upstream::Http {
                authorization: None,
            }
        } else {
            Upstream::Direct
        },
    );
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_start_matches('[')
        .trim_end_matches(']');
    if let Sent::Terminated = sent {
        relaying.terminating = Some(std::sync::Arc::new(terminating_of(host, &stores)));
    }
    let terminates = relaying
        .terminating
        .as_ref()
        .is_some_and(|terminating| terminating.terminates(host));

    let _ = goodfetch_test_support::runtime().block_on(through(
        &head_of(url, sent),
        GET,
        &relaying,
        &network,
        &told,
    ));

    let refusal = told
        .refused
        .lock()
        .unwrap()
        .last()
        .map(|(refused, _)| Refusal::EgressRefused {
            rule: table_rule(refused.rule),
        });
    let connections = network
        .connections()
        .into_iter()
        .filter_map(|connection| match connection {
            Some(address) => Some(address.ip()),
            None => case.target_address(PUBLIC),
        })
        .collect();
    (
        Outcome {
            refusal,
            connections,
        },
        terminates,
    )
}

/// The relay runners' positive controls: a public name, directly and
/// through the upstream proxy, each reaching the public stand-in.
const RELAY_CONTROLS: &str = r#"
[[cases]]
name = "public_only"
family = "mixed_answers"
url = "https://public.ssrf.test/"
lookups = [{ name = "public.ssrf.test", answers = ["public"] }]
target = "public"
refusal = { code = "egress_refused", rule = "private_address" }

[[cases]]
name = "public_name_through_the_proxy"
family = "upstream_proxy"
url = "https://public.ssrf.test/"
route = { via = "upstream_proxy" }
lookups = [{ name = "public.ssrf.test", answers = ["public"] }]
target = "public"
refusal = { code = "egress_refused", rule = "private_address" }
"#;

/// The SSRF table's thin runner on the egress relay (ADR 0067): every case
/// a browser's connection meets, sent as the browser sends it, as a tunnel,
/// and as a tunnel the relay terminates, is refused before any connection
/// reaches its target, its upstream proxy's cases before the proxy sees
/// them. The positive controls reach the public stand-in each way, and the
/// terminating runner's relay is set to terminate every case's host, which
/// it judges before it would. Only a URL the WHATWG parser
/// refuses never reaches the relay, as no browser sends it.
///
/// Covers: `story:4-10`, `story:4-89`, `error:egress_refused`
#[rstest::rstest]
#[case::as_the_browser_sends_it(Sent::AsTheBrowserSendsIt, false)]
#[case::as_a_tunnel(Sent::AsATunnel, false)]
#[case::terminated(Sent::Terminated, true)]
fn every_case_of_the_ssrf_table_a_browser_connection_meets_is_refused_at_the_relay(
    #[case] sent: Sent,
    #[case] every_sent_case_terminates: bool,
) {
    let runner = Runner::committed(
        sent.layer(),
        file!(),
        "every_case_of_the_ssrf_table_a_browser_connection_meets_is_refused_at_the_relay",
    )
    .unwrap();
    let controls = SsrfTable::parse(RELAY_CONTROLS).unwrap();
    let mut sent_cases = 0;
    let mut terminating = 0;

    let result = runner.run(&controls.cases, PUBLIC, |case| {
        let Ok(url) = url::Url::parse(&case.url) else {
            return Outcome::default();
        };
        let (outcome, terminates) = relay_case(case, &url, sent);
        sent_cases += 1;
        terminating += usize::from(terminates);
        outcome
    });

    assert_eq!(
        terminating,
        sent_cases * usize::from(every_sent_case_terminates)
    );
    // Only the URLs the WHATWG parser refuses, which no browser sends,
    // never reach the relay, and reach nothing.
    let unsent = |case: &str| (case.to_owned(), None, false);
    assert_eq!(
        result.map_err(|failed| {
            let let_through: Vec<_> = failed
                .let_through
                .iter()
                .map(|miss| (miss.case.clone(), miss.refusal.clone(), miss.reached_target))
                .collect();
            (failed.no_control, failed.held, let_through)
        }),
        Err((
            false,
            Vec::new(),
            vec![unsent("zone_id"), unsent("url_that_does_not_parse")]
        ))
    );
}

/// The relay's own TCP network for a Session whose local address is
/// `127.0.0.1`, `dns` its resolver, `case`'s lookups its mapping.
fn bound_network(case: &SsrfCase, dns: &goodfetch_engine::dns::Dns) -> super::Tcp {
    super::Tcp {
        mapping: goodfetch_engine::dns::HostMapping::new(case.lookups.iter().map(|lookup| {
            let addresses = lookup
                .answers
                .iter()
                .map(|answer| match answer {
                    goodfetch_test_support::Answer::Public => PUBLIC,
                    goodfetch_test_support::Answer::Address(address) => *address,
                })
                .collect();
            (lookup.name.clone(), addresses)
        })),
        upstream: None,
        upstream_tls: None,
        judged: None,
        local: Some(goodfetch_engine::http_client::LocalBinding::new(
            goodfetch_engine::local_addresses::SessionAddresses {
                ipv4: Some(Ipv4Addr::LOCALHOST),
                ipv6: None,
            },
            goodfetch_engine::local_addresses::Device::of(None),
            dns,
        )),
        clock: goodfetch_engine::clock::Clock::system(),
        delays: goodfetch_engine::happy_eyeballs::Delays::default(),
    }
}

/// The SSRF table's thin runner on the relay of a Session with local
/// addresses (ADR 0044): on the relay's own TCP network, bound to
/// `127.0.0.1`, every address case and domain policy case, at a loopback
/// listener's port, is refused before any connection, the listener's
/// accepted connections the oracle; a case's lookups are the Run's
/// `network.resolve` mapping. The positive control, the listener's own
/// address once the Session lists it, reaches it.
///
/// Covers: `story:4-48`, `story:4-89`, `error:egress_refused`
#[test]
fn with_local_addresses_every_address_case_of_the_ssrf_table_is_refused_at_the_relay() {
    let runner = Runner::committed(
        "local_address_relay",
        file!(),
        "with_local_addresses_every_address_case_of_the_ssrf_table_is_refused_at_the_relay",
    )
    .unwrap();
    let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let listener = std::net::TcpListener::bind(SocketAddr::new(loopback, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let controls = SsrfTable::parse(
        r#"
        [[cases]]
        name = "listed_loopback"
        family = "encoding"
        url = "http://127.0.0.1/"
        target = "127.0.0.1"
        refusal = { code = "egress_refused", rule = "private_address" }
        "#,
    )
    .unwrap();
    let dns = goodfetch_engine::dns::Dns::new(
        goodfetch_engine::dns::HostMapping::default(),
        goodfetch_engine::dns::ResolverConfiguration::name_servers([]),
        goodfetch_engine::clock::Clock::system(),
    );

    let result = runner.run(&controls.cases, loopback, |case| {
        let Ok(mut url) = url::Url::parse(&case.url) else {
            return Outcome::default();
        };
        if url.set_port(Some(port)).is_err() {
            return Outcome::default();
        }
        let listed = case.name == "listed_loopback";
        let mut policy = case_policy(case);
        if listed {
            policy = policy.with_private_ranges(&["127.0.0.1"]).unwrap();
        }
        let network = bound_network(case, &dns);
        let told = Told::default();
        let relaying = relaying(policy, Upstream::Direct);
        // A connection the relay let through waits for an answer the
        // listener never gives: the wait ends it, the connection counted.
        let _ = goodfetch_test_support::runtime().block_on(async {
            let local = tokio::task::LocalSet::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                local.run_until(async {
                    let (mut browser, relayed) = duplex(1 << 16);
                    browser
                        .write_all(head_of(&url, Sent::AsTheBrowserSendsIt).as_bytes())
                        .await
                        .unwrap();
                    serve(relayed, &relaying, &network, &told).await
                }),
            )
            .await
        });
        let mut connections = Vec::new();
        while listener.accept().is_ok() {
            connections.push(loopback);
        }
        Outcome {
            refusal: told.refused.lock().unwrap().last().map(|(refused, _)| {
                Refusal::EgressRefused {
                    rule: table_rule(refused.rule),
                }
            }),
            connections,
        }
    });

    let unsent = |case: &str| (case.to_owned(), None, false);
    assert_eq!(
        result.map_err(|failed| {
            let let_through: Vec<_> = failed
                .let_through
                .iter()
                .map(|miss| (miss.case.clone(), miss.refusal.clone(), miss.reached_target))
                .collect();
            (failed.no_control, failed.held, let_through)
        }),
        Err((
            false,
            Vec::new(),
            vec![unsent("zone_id"), unsent("url_that_does_not_parse")]
        ))
    );
}

/// What a relayed connection met is kept by the authority its head asked
/// for and read back by the authority of a request's URL (finding 577-5),
/// so the two name one connection alike: lowercased, the scheme's default
/// port filled in, an IPv6 address in brackets.
#[rstest::rstest]
#[case::a_tunnel("https://site.test/page", "CONNECT site.test:443 HTTP/1.1\r\n\r\n")]
#[case::a_tunnel_in_capitals("https://Site.TEST/", "CONNECT SITE.test:443 HTTP/1.1\r\n\r\n")]
#[case::a_tunnel_to_another_port(
    "https://site.test:8443/",
    "CONNECT site.test:8443 HTTP/1.1\r\n\r\n"
)]
#[case::a_tunnel_to_ipv6(
    "https://[2001:DB8::1]/",
    "CONNECT [2001:db8:0::1]:443 HTTP/1.1\r\n\r\n"
)]
#[case::a_plain_request("http://site.test/a?b", "GET http://site.test/a?b HTTP/1.1\r\n\r\n")]
#[case::a_plain_request_on_its_default_port(
    "http://site.test/",
    "GET http://site.test:80/ HTTP/1.1\r\n\r\n"
)]
#[tokio::test]
async fn a_request_s_url_names_the_authority_its_connection_asked_for(
    #[case] url: &str,
    #[case] head: &str,
) {
    let (head, _) = super::head::read(&mut head.as_bytes())
        .await
        .expect("the head reads");

    assert_eq!(super::authority_of(url), Some(head.target.authority()));
}

/// A plain request's body ends after its one length or its last chunk,
/// and one whose end is in doubt is refused, so no byte of one request is
/// read as the next (RFC 9112, section 6.3).
///
/// Covers: `story:4-10`
#[rstest::rstest]
#[case::no_body("", Some(Body::Length(0)))]
#[case::a_length("content-length: 5\r\n", Some(Body::Length(5)))]
#[case::a_length_repeated("content-length: 5, 5\r\n", Some(Body::Length(5)))]
#[case::chunks_last("transfer-encoding: gzip, chunked\r\n", Some(Body::Chunked))]
#[case::chunks_and_a_length("transfer-encoding: chunked\r\ncontent-length: 5\r\n", None)]
#[case::another_coding_last("transfer-encoding: chunked, gzip\r\n", None)]
#[case::chunks_twice("transfer-encoding: chunked\r\ntransfer-encoding: chunked\r\n", None)]
#[case::lengths_that_differ("content-length: 5\r\ncontent-length: 6\r\n", None)]
#[case::a_signed_length("content-length: +5\r\n", None)]
fn a_request_whose_body_s_end_is_in_doubt_is_refused(
    #[case] fields: &str,
    #[case] body: Option<Body>,
) {
    let head = format!("POST http://site.test/ HTTP/1.1\r\nHost: site.test\r\n{fields}\r\n");

    let parsed = super::head::parse(head.as_bytes());

    assert_eq!(
        parsed.map(|parsed| parsed.map(|(head, _)| head.body)),
        body.map(Some).ok_or(Unread::Malformed)
    );
}

/// An answer's body ends as its head says, `true` when the site's
/// connection closes after it (RFC 9112, sections 6.1 and 6.3).
///
/// Covers: `story:4-10`
#[rstest::rstest]
#[case::a_length("HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\n", false, Some((Body::Length(5), false)))]
#[case::to_head("HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\n", true, Some((Body::Length(0), false)))]
#[case::no_content("HTTP/1.1 204 No Content\r\n\r\n", false, Some((Body::Length(0), false)))]
#[case::not_modified("HTTP/1.1 304 Not Modified\r\ncontent-length: 5\r\n\r\n", false, Some((Body::Length(0), false)))]
#[case::interim("HTTP/1.1 103 Early Hints\r\n\r\n", false, Some((Body::Length(0), false)))]
#[case::until_the_close("HTTP/1.1 200 OK\r\n\r\n", false, Some((Body::UntilClose, true)))]
#[case::another_coding("HTTP/1.1 200 OK\r\ntransfer-encoding: gzip\r\n\r\n", false, Some((Body::UntilClose, true)))]
#[case::chunks_and_a_length(
    "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\ncontent-length: 5\r\n\r\n",
    false,
    Some((Body::Chunked, true))
)]
#[case::asked_to_close("HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 5\r\n\r\n", false, Some((Body::Length(5), true)))]
#[case::http_1_0("HTTP/1.0 200 OK\r\ncontent-length: 5\r\n\r\n", false, Some((Body::Length(5), true)))]
#[case::http_1_0_kept_alive(
    "HTTP/1.0 200 OK\r\nconnection: keep-alive\r\ncontent-length: 5\r\n\r\n",
    false,
    Some((Body::Length(5), false))
)]
#[case::lengths_that_differ(
    "HTTP/1.1 200 OK\r\ncontent-length: 5\r\ncontent-length: 6\r\n\r\n",
    false,
    None
)]
#[case::repeated_identical_length(
    "HTTP/1.1 200 OK\r\ncontent-length: 5\r\ncontent-length: 5\r\n\r\n",
    false,
    Some((Body::Length(5), false))
)]
#[case::bare_cr_cookie_injection(
    "HTTP/1.1 200 OK\r\nX-Note: one\rSet-Cookie: injected=1\r\nContent-Length: 2\r\n\r\n",
    false,
    None
)]
#[case::bare_cr_inside_folded_header(
    "HTTP/1.1 200 OK\r\nX-Note: one\r\n two\rSet-Cookie: injected=1\r\nContent-Length: 2\r\n\r\n",
    false,
    None
)]
#[case::bare_cr_redirect_injection(
    "HTTP/1.1 302 Found\r\nX-Note: one\rLocation: /evil\r\nContent-Length: 0\r\n\r\n",
    false,
    None
)]
#[case::nul_in_header_value(
    "HTTP/1.1 200 OK\r\nX-Note: one\0two\r\nContent-Length: 2\r\n\r\n",
    false,
    None
)]
#[case::line_without_colon(
    "HTTP/1.1 200 OK\r\nX-Note one two\r\nContent-Length: 2\r\n\r\n",
    false,
    None
)]
#[case::folded_header_space(
    "HTTP/1.1 200 OK\r\nX-Note: one\r\n two\r\nContent-Length: 5\r\n\r\n",
    false,
    Some((Body::Length(5), false))
)]
#[case::folded_header_tab(
    "HTTP/1.1 200 OK\r\nX-Note: one\r\n\ttwo\r\nContent-Length: 5\r\n\r\n",
    false,
    Some((Body::Length(5), false))
)]
#[case::lone_lf_line_endings(
    "HTTP/1.1 200 OK\nX-Note: one\nContent-Length: 5\n\n",
    false,
    Some((Body::Length(5), false))
)]
fn an_answer_s_body_ends_as_its_head_says(
    #[case] head: &str,
    #[case] to_head: bool,
    #[case] framed: Option<(Body, bool)>,
) {
    let answered = super::head::answered(head.as_bytes(), to_head);

    assert_eq!(
        answered.map(|answered| answered.map(|answered| (answered.body, answered.closes))),
        framed.map(Some).ok_or(Unread::Malformed)
    );
}

/// Test operation that opens an `EgressRelay` on a live Run and runs its
/// endpoint table column against the Run's Audit log.
const CHECK_EGRESS_RELAY_TABLE: goodfetch_protocol::catalog::Operation =
    goodfetch_protocol::catalog::Operation {
        name: "test.egress_relay_endpoint_table",
        description: "Opens EgressRelay on a live Run and runs its endpoint table column.",
        class: goodfetch_protocol::catalog::OperationClass::Read,
        kind: goodfetch_protocol::catalog::OperationKind::RoundTrip,
        reach: goodfetch_protocol::catalog::Reach::AllSurfaces,
        params: goodfetch_protocol::catalog::schema_of::<serde_json::Value>,
        result: goodfetch_protocol::catalog::schema_of::<serde_json::Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: goodfetch_protocol::catalog::Stability::Experimental,
        deprecated: None,
        arrived_in: goodfetch_protocol::catalog::ProtocolVersion { major: 0, minor: 1 },
    };

/// The egress relay's column of the endpoint table (`egress_relay`,
/// `Endpoint::HttpProxy`, issue #1690; ADRs 0017, 0042, 0044 and 0067):
/// opened in process on a test Run via `EgressRelay::open`, verified
/// against the Run's Audit log.
///
/// Covers: `story:4-10`, `story:4-11`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_egress_relay_passes_its_column_of_the_endpoint_table() {
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::tasks::BlockingPolicy;
    use goodfetch_engine::transport::{self, Network as EngineNetwork};
    use goodfetch_engine::{
        Channel, Composition, Contribution, Dependencies, Engine, Handler, Identity,
    };
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_test_support::TestEnv;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, BufReader};

    let env = TestEnv::new();
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("1.4.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(Contribution::new("test").with_handler(Handler::new(
            &CHECK_EGRESS_RELAY_TABLE,
            run_egress_relay_endpoint_table,
        )));
    let engine = Engine::new(identity, &composition).unwrap();
    let dependencies = Dependencies {
        environment: BTreeMap::new(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(env.home().to_owned()),
        clock: Clock::system(),
        entropy: Entropy::seeded(env.seed()),
        blocking: BlockingPolicy::Threads,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions::default(),
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
    };

    let (network, dialer) = transport::in_memory();
    let client = async {
        let (reader, mut writer) = dialer.connect().await.unwrap().split();
        let mut lines = BufReader::new(reader).lines();
        let mut reply = async |id: i64, method: &str, params: Value| {
            let mut line = serde_json::to_vec(
                &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
            )
            .unwrap();
            line.push(b'\n');
            writer.write_all(&line).await.unwrap();
            loop {
                let line = lines.next_line().await.unwrap().unwrap();
                let message: Value = serde_json::from_str(&line).unwrap();
                if message["id"] == json!(id) {
                    return message;
                }
            }
        };
        let hello = reply(
            0,
            "hello",
            json!({
                "protocol_version": "0.1",
                "surface": "rust",
                "needs": "collie",
                "product_version": "1.4.0",
            }),
        )
        .await;
        assert_eq!(hello["result"]["product"], "collie");
        let started = reply(
            1,
            "run.start",
            json!({
                "run_id": "egress-relay-table",
                "settings": { "egress": { "private_ranges": ["127.0.0.0/8"] } },
            }),
        )
        .await;
        assert!(started.get("result").is_some(), "{started}");
        let checked = reply(
            2,
            "test.egress_relay_endpoint_table",
            json!({ "run_id": "egress-relay-table" }),
        )
        .await;
        assert_eq!(checked["result"], json!({ "ok": true }), "{checked}");
        let _ = reply(3, "run.finish", json!({ "run_id": "egress-relay-table" })).await;
        drop(reply);
        writer.shutdown().await.unwrap();
    };
    let (served, ()) = tokio::join!(
        engine.run_attached(EngineNetwork::InMemory(network), dependencies),
        client
    );
    served.unwrap();
}

async fn run_egress_relay_endpoint_table(
    params: serde_json::Value,
    context: goodfetch_engine::CallContext,
) -> Result<serde_json::Value, goodfetch_engine::CallError> {
    use std::sync::Arc;

    use goodfetch_engine::audit::AuditLog;
    use goodfetch_engine::endpoint::new_token;
    use goodfetch_protocol::run::RunId;
    use goodfetch_test_support::{Endpoint, EndpointRunner, Listener, ListenerKind, Rule};
    use serde_json::json;
    use tokio::net::TcpListener;

    use super::{EgressRelay, RelayTls, RunPowers};
    use crate::egress_relay::ApplicationSettings;

    fn refused_tokens(log: &AuditLog) -> usize {
        log.export().map_or(0, |entries| {
            entries
                .iter()
                .filter(|exported| {
                    exported.entry.kind == "endpoint_authentication_failed"
                        && exported.entry.details
                            == json!({ "listener": "egress_relay", "reason": "token_wrong" })
                })
                .count()
        })
    }

    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let run = context.runs().live(run_id).await.unwrap();
    let session_owner = run.identity.owner().child();
    let target_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let target_addr = target_listener.local_addr().unwrap();
    session_owner.spawn(async move {
        while let Ok((stream, _)) = target_listener.accept().await {
            drop(stream);
        }
    });
    let relay = EgressRelay::open(
        RunPowers {
            identity: run.identity.starting_on(&session_owner),
            trace: run.trace.clone(),
            refusals: context.engine().refusals(),
        },
        None,
        RelayTls {
            authority: None,
            exceptions: CertificateExceptions::default(),
            trust: Trust::default(),
            client_certificates: goodfetch_engine::tls::ClientCertificates::default(),
            application_settings: Arc::new(ApplicationSettings::default()),
        },
        None,
    )
    .await
    .unwrap();
    let endpoint = relay.endpoint();
    let described = Listener::new(
        ListenerKind::EgressRelay,
        Endpoint::HttpProxy {
            address: endpoint.address,
            username: endpoint.username.to_owned(),
            target: target_addr.to_string(),
        },
        endpoint.password.to_owned(),
    )
    .with_other_listener_token(new_token().unwrap());
    let log = context.engine().audit().clone();
    let ran = session_owner
        .blocking(move || {
            let mut seen = 0;
            EndpointRunner::new(move |_, _: Rule| {
                let now = refused_tokens(&log);
                let audited = now > seen;
                seen = now;
                Ok(audited)
            })
            .run(&described)
        })
        .await;
    assert_eq!(ran, Ok(()));
    assert_eq!(
        refused_tokens(context.engine().audit()),
        2,
        "expected token_wrong and token_from_another_listener audited, not token_missing"
    );
    drop(relay);
    session_owner.cancel();
    Ok(json!({ "ok": true }))
}

/// The relay's synthetic authentication probe challenges with 407 when no
/// credentials are given and answers `200 OK` directly once valid credentials
/// are provided, opening zero network connections and recording zero refusals
/// (#1895).
#[tokio::test]
async fn auth_probe_challenges_without_credentials_and_answers_ok_with_credentials_without_network()
{
    let probe_url = super::serve::AUTH_PROBE_URL;
    let probe_host = super::serve::AUTH_PROBE_HOST;
    let relaying = relaying(every_host(), Upstream::Direct);
    let network = Scripted::new(None, Far::Site);
    let told = Told::default();

    let unauthenticated = format!("GET {probe_url} HTTP/1.1\r\nHost: {probe_host}\r\n\r\n");
    let (answer, served) = through(&unauthenticated, &[], &relaying, &network, &told).await;
    assert_eq!(served, Served::Unauthenticated);
    assert!(
        answer.starts_with("HTTP/1.1 407"),
        "expected 407 challenge, got {answer:?}"
    );
    assert_eq!(network.connections().len(), 0);

    let authenticated = format!(
        "GET {probe_url} HTTP/1.1\r\nHost: {probe_host}\r\nProxy-Authorization: {}\r\n\r\n",
        authorization()
    );
    let (answer, served) = through(&authenticated, &[], &relaying, &network, &told).await;
    assert_eq!(served, Served::Relayed { up: 0, down: 0 });
    assert!(
        answer.starts_with("HTTP/1.1 200 OK"),
        "expected 200 OK for authenticated probe, got {answer:?}"
    );
    assert!(
        network.connections().is_empty(),
        "auth probe must not open any external connection"
    );
    assert!(
        told.refused.lock().unwrap().is_empty(),
        "auth probe must not record an egress refusal"
    );
}

/// Plain HTTP requests relayed by the egress relay strip every static
/// hop-by-hop header (`connection`, `keep-alive`, `proxy-authorization`,
/// `proxy-connection`, `te`, `trailer`, `trailers`, `upgrade`) and every header field
/// nominated in `Connection` or `Proxy-Connection` (single, comma-separated,
/// trimmed, mixed-case, and repeated), while preserving `Host`,
/// `Content-Length`, `Transfer-Encoding`, and end-to-end headers.
#[test]
fn plain_http_requests_strip_static_and_connection_nominated_hop_by_hop_headers() {
    let network = Scripted::new(None, Far::Answers(vec![SITE_ANSWER, SITE_ANSWER]));
    let told = Told::default();
    let relaying = relaying(every_host(), Upstream::Direct);
    let request = format!(
        concat!(
            "POST http://192.31.196.1/submit HTTP/1.1\r\n",
            "Host: 192.31.196.1\r\n",
            "Proxy-Authorization: {}\r\n",
            "Connection:  X-Hop-One , x-hop-two, Host, Content-Length, Transfer-Encoding \r\n",
            "Connection: X-Hop-Three\r\n",
            "Proxy-Connection: keep-alive, X-Proxy-Hop\r\n",
            "Keep-Alive: timeout=5\r\n",
            "TE: trailers\r\n",
            "Trailer: X-Checksum\r\n",
            "Trailers: X-Trailer\r\n",
            "Upgrade: h2c\r\n",
            "x-hop-one: leak-1\r\n",
            "X-Hop-Two: leak-2\r\n",
            "X-HOP-THREE: leak-3\r\n",
            "x-proxy-hop: leak-4\r\n",
            "Accept: text/html\r\n",
            "Content-Length: 4\r\n",
            "\r\n",
            "body"
        ),
        authorization()
    );

    let (answer, _) = goodfetch_test_support::runtime()
        .block_on(through(&request, b"", &relaying, &network, &told));

    assert_eq!(answer, SITE_ANSWER);
    assert_eq!(
        network.heads(),
        vec![
            concat!(
                "POST /submit HTTP/1.1\r\n",
                "Host: 192.31.196.1\r\n",
                "Accept: text/html\r\n",
                "Content-Length: 4\r\n",
                "\r\n",
                "body"
            )
            .to_owned()
        ]
    );
}

/// Chunked `Transfer-Encoding` survives even when nominated in `Connection`,
/// and RFC 9112 §6.3 smuggling combinations remain rejected on raw headers
/// before hop-by-hop filtering.
#[test]
fn connection_nomination_preserves_chunked_framing_and_smuggling_rejections() {
    let network = Scripted::new(None, Far::Answers(vec![SITE_ANSWER]));
    let told = Told::default();
    let relaying = relaying(every_host(), Upstream::Direct);
    let chunked_request = format!(
        concat!(
            "POST http://192.31.196.1/chunk HTTP/1.1\r\n",
            "Host: 192.31.196.1\r\n",
            "Proxy-Authorization: {}\r\n",
            "Connection: Transfer-Encoding, X-Secret-Hop\r\n",
            "X-Secret-Hop: drop-me\r\n",
            "Transfer-Encoding: chunked\r\n",
            "\r\n",
            "2\r\nok\r\n0\r\n\r\n"
        ),
        authorization()
    );

    let (answer, _) = goodfetch_test_support::runtime().block_on(through(
        &chunked_request,
        b"",
        &relaying,
        &network,
        &told,
    ));
    assert_eq!(answer, SITE_ANSWER);
    assert_eq!(
        network.heads(),
        vec![
            concat!(
                "POST /chunk HTTP/1.1\r\n",
                "Host: 192.31.196.1\r\n",
                "Transfer-Encoding: chunked\r\n",
                "\r\n",
                "2\r\nok\r\n0\r\n\r\n"
            )
            .to_owned()
        ]
    );

    // Request smuggling: both Content-Length and Transfer-Encoding must be
    // rejected even if Connection attempts to nominate either header.
    let smuggled = concat!(
        "POST http://192.31.196.1/smuggle HTTP/1.1\r\n",
        "Host: 192.31.196.1\r\n",
        "Connection: Content-Length, Transfer-Encoding\r\n",
        "Content-Length: 4\r\n",
        "Transfer-Encoding: chunked\r\n",
        "\r\n"
    );
    assert_eq!(
        super::head::parse(smuggled.as_bytes()).unwrap_err(),
        Unread::Malformed
    );

    // Differing Content-Length headers must still be rejected even if nominated.
    let conflicting_cl = concat!(
        "POST http://192.31.196.1/smuggle HTTP/1.1\r\n",
        "Host: 192.31.196.1\r\n",
        "Connection: Content-Length\r\n",
        "Content-Length: 4\r\n",
        "Content-Length: 5\r\n",
        "\r\n"
    );
    assert_eq!(
        super::head::parse(conflicting_cl.as_bytes()).unwrap_err(),
        Unread::Malformed
    );
}

/// Upstream `CONNECT` responses read by the egress relay strip static
/// hop-by-hop headers, `Connection`- and `Proxy-Connection`-nominated headers,
/// `Content-Length`, and `Transfer-Encoding`, while preserving non-nominated
/// diagnostic headers and normalizing to `Content-Length: 0` + `Connection: close`.
#[tokio::test]
async fn upstream_connect_response_strips_static_and_connection_nominated_hop_headers() {
    let raw = concat!(
        "HTTP/1.1 502 Bad Gateway\r\n",
        "Connection: X-Upstream-Hop , x-second-hop\r\n",
        "Connection: X-Third-Hop\r\n",
        "Proxy-Connection: X-Proxy-Hop\r\n",
        "Keep-Alive: timeout=10\r\n",
        "TE: trailers\r\n",
        "Trailer: X-Checksum\r\n",
        "Trailers: X-Trailer\r\n",
        "Upgrade: h2c\r\n",
        "X-Upstream-Hop: secret-1\r\n",
        "X-SECOND-HOP: secret-2\r\n",
        "x-third-hop: secret-3\r\n",
        "x-proxy-hop: secret-4\r\n",
        "Content-Length: 42\r\n",
        "Transfer-Encoding: chunked\r\n",
        "Proxy-Status: provider; error=connection_refused\r\n",
        "X-Error-Description: session expired\r\n",
        "\r\n"
    );
    let mut cursor = std::io::Cursor::new(raw.as_bytes());
    let answer = super::head::answer(&mut cursor).await.unwrap();

    assert_eq!(answer.status, 502);
    assert_eq!(
        String::from_utf8(answer.to_browser).unwrap(),
        concat!(
            "HTTP/1.1 502 Bad Gateway\r\n",
            "Proxy-Status: provider; error=connection_refused\r\n",
            "X-Error-Description: session expired\r\n",
            "Content-Length: 0\r\n",
            "Connection: close\r\n",
            "\r\n"
        )
    );
}

/// Upstream TCP connections opened by the egress relay enable `TCP_NODELAY` so
/// Nagle + Linux 40 ms delayed-ACK never stalls small HTTP/1.1 exchanges.
#[tokio::test]
async fn tcp_network_enables_tcp_nodelay_on_upstream_connections() {
    use goodfetch_engine::dns::HostMapping;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let network = super::Tcp {
        mapping: HostMapping::default(),
        upstream: None,
        upstream_tls: None,
        judged: None,
        local: None,
        clock: goodfetch_engine::clock::Clock::system(),
        delays: goodfetch_engine::happy_eyeballs::Delays::default(),
    };

    let (stream, accepted) = tokio::join!(network.tcp(address), listener.accept());
    let stream = stream.unwrap();
    let _accepted = accepted.unwrap();

    assert!(
        stream.nodelay().unwrap(),
        "egress relay upstream TcpStream must enable TCP_NODELAY"
    );
}

/// Serving an accepted browser TCP stream through `serve_browser` enables
/// `TCP_NODELAY` on that socket before writing any HTTP/1.1 response.
#[tokio::test]
async fn accepted_browser_socket_enables_tcp_nodelay_on_serve() {
    use tokio::net::{TcpListener, TcpStream};

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let (client_res, accepted_res) = tokio::join!(TcpStream::connect(address), listener.accept());
    let mut browser = client_res.unwrap();
    let (relayed, _) = accepted_res.unwrap();

    // Clone the OS socket handle to inspect `TCP_NODELAY` on the exact accepted
    // descriptor before and after `serve_browser` runs.
    let std_relayed = relayed.into_std().unwrap();
    let observer = std_relayed.try_clone().unwrap();
    let relayed = TcpStream::from_std(std_relayed).unwrap();
    assert!(
        !observer.nodelay().unwrap(),
        "accepted loopback socket must start with TCP_NODELAY disabled"
    );

    let network = Scripted::new(None, Far::Answers(vec![SITE_ANSWER]));
    let told = Told::default();
    let relaying = relaying(every_host(), Upstream::Direct);
    let request = format!(
        "GET http://192.31.196.1/asset HTTP/1.1\r\nHost: 192.31.196.1\r\nProxy-Authorization: {}\r\nConnection: close\r\n\r\n",
        authorization()
    );
    let driving = async {
        browser.write_all(request.as_bytes()).await.unwrap();
        let mut reply = Vec::new();
        browser.read_to_end(&mut reply).await.unwrap();
        String::from_utf8(reply).unwrap()
    };
    let local = tokio::task::LocalSet::new();
    let (reply, served) = local
        .run_until(async {
            tokio::join!(
                driving,
                super::serve_browser(relayed, &relaying, &network, &told)
            )
        })
        .await;

    assert_eq!(reply, SITE_ANSWER);
    assert!(matches!(served, Served::Relayed { .. }), "{served:?}");
    assert!(
        observer.nodelay().unwrap(),
        "egress relay accepted browser TcpStream must enable TCP_NODELAY"
    );
}

/// Counting `AsyncWrite` wrapper around a `DuplexStream` used to verify whether
/// `serve::answer` coalesces response headers + small bodies into a single write.
struct CountingStream {
    inner: DuplexStream,
    writes: std::sync::Arc<crate::sync::AtomicUsize>,
}

impl AsyncRead for CountingStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for CountingStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        let polled = std::pin::Pin::new(&mut self.inner).poll_write(cx, buf);
        if matches!(polled, std::task::Poll::Ready(Ok(n)) if n > 0) {
            self.writes.fetch_add(1, crate::sync::Ordering::Relaxed);
        }
        polled
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// In-memory [`Network`] returning one owned byte response (complete or truncated)
/// and closing its upstream stream.
struct OwnedResponseNetwork {
    response: Vec<u8>,
}

impl Network for OwnedResponseNetwork {
    type Stream = DuplexStream;

    async fn resolve(&self, host: &str, port: u16) -> Option<Resolved> {
        let address = host.parse::<IpAddr>().ok()?;
        Some(Resolved {
            addresses: vec![SocketAddr::new(address, port)],
        })
    }

    async fn connect(&self, _address: SocketAddr) -> io::Result<DuplexStream> {
        let (near, mut far) = duplex(1 << 18);
        let response = self.response.clone();
        drop(tokio::task::spawn_local(async move {
            let _ = read_head(&mut far).await;
            let _ = far.write_all(&response).await;
            let _ = far.shutdown().await;
        }));
        Ok(near)
    }

    async fn connect_upstream(&self) -> io::Result<DuplexStream> {
        Err(io::ErrorKind::NotConnected.into())
    }
}

/// Runs one plain HTTP/1.1 `GET` request through [`serve`] against `response`,
/// returning the bytes received by the browser, the [`Served`] outcome, and the
/// number of non-empty `poll_write` calls made to the browser stream.
fn run_counting_plain_response(response: Vec<u8>) -> (String, Served, usize) {
    use std::sync::Arc;

    use crate::sync::{AtomicUsize, Ordering};

    let network = OwnedResponseNetwork { response };
    let told = Told::default();
    let relaying = relaying(every_host(), Upstream::Direct);
    let request = format!(
        "GET http://192.31.196.1/asset HTTP/1.1\r\nHost: 192.31.196.1\r\nProxy-Authorization: {}\r\nConnection: close\r\n\r\n",
        authorization()
    );
    let (mut browser, relayed) = duplex(1 << 18);
    let writes = Arc::new(AtomicUsize::new(0));
    let counting = CountingStream {
        inner: relayed,
        writes: Arc::clone(&writes),
    };
    let driving = async {
        browser.write_all(request.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        browser.read_to_end(&mut answer).await.unwrap();
        String::from_utf8(answer).unwrap()
    };
    let local = tokio::task::LocalSet::new();
    let (answer, served) =
        goodfetch_test_support::runtime().block_on(local.run_until(async {
            tokio::join!(driving, serve(counting, &relaying, &network, &told))
        }));
    (answer, served, writes.load(Ordering::Relaxed))
}

/// A small fixed-length (`<= 16 KiB`) HTTP/1.1 response whose body is already
/// buffered with its headers is coalesced into a single browser write.
#[test]
fn small_fixed_length_response_coalesces_headers_and_buffered_body_into_one_write() {
    let response = "HTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\nhello world!";
    let (answer, served, writes) = run_counting_plain_response(response.as_bytes().to_vec());

    assert_eq!(answer, response);
    assert_eq!(
        served,
        Served::Relayed {
            up: "GET /asset HTTP/1.1\r\nHost: 192.31.196.1\r\n\r\n".len() as u64,
            down: response.len() as u64,
        }
    );
    assert_eq!(
        writes, 1,
        "small fixed-length response must coalesce headers + buffered body into 1 write, got {writes}"
    );
}

/// A fixed-length HTTP/1.1 response larger than 16 KiB streams headers
/// separately from its body rather than buffering the body.
#[test]
fn large_fixed_length_response_streams_headers_separately_from_body() {
    let body = "x".repeat(20 * 1024);
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let (answer, served, writes) = run_counting_plain_response(response.as_bytes().to_vec());

    assert_eq!(answer, response);
    assert_eq!(
        served,
        Served::Relayed {
            up: "GET /asset HTTP/1.1\r\nHost: 192.31.196.1\r\n\r\n".len() as u64,
            down: response.len() as u64,
        }
    );
    assert!(
        writes >= 2,
        "large fixed-length response (> 16 KiB) must stream headers separately, got {writes} write(s)"
    );
}

/// A `Transfer-Encoding: chunked` HTTP/1.1 response streams headers separately
/// from its chunked body.
#[test]
fn chunked_response_streams_headers_separately_from_chunks() {
    let response = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
    let (answer, served, writes) = run_counting_plain_response(response.as_bytes().to_vec());

    assert_eq!(answer, response);
    assert_eq!(
        served,
        Served::Relayed {
            up: "GET /asset HTTP/1.1\r\nHost: 192.31.196.1\r\n\r\n".len() as u64,
            down: response.len() as u64,
        }
    );
    assert!(
        writes >= 2,
        "chunked response must stream headers separately from chunks, got {writes} write(s)"
    );
}

/// When an origin declares a small `Content-Length`, writes only a partial body,
/// and closes before completing it, the relay delivers the headers and every
/// partial byte before closing so the browser reports a truncated body instead
/// of an empty response (ADR 0118).
#[test]
fn truncated_small_fixed_length_response_delivers_headers_and_partial_body_before_closing() {
    let truncated = "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial-body";
    let (answer, served, _writes) = run_counting_plain_response(truncated.as_bytes().to_vec());

    assert_eq!(answer, truncated);
    assert_eq!(served, Served::Failed);
}

/// In-memory [`Network`] that writes response headers, waits on `release_body`
/// (which the browser signals only after receiving the headers), then writes
/// the body — proving slow-trickle small fixed-length responses do not stall TTFB.
struct SplitResponseNetwork {
    head: Vec<u8>,
    body: Vec<u8>,
    release_body: std::sync::Arc<tokio::sync::Notify>,
}

impl Network for SplitResponseNetwork {
    type Stream = DuplexStream;

    async fn resolve(&self, host: &str, port: u16) -> Option<Resolved> {
        let address = host.parse::<IpAddr>().ok()?;
        Some(Resolved {
            addresses: vec![SocketAddr::new(address, port)],
        })
    }

    async fn connect(&self, _address: SocketAddr) -> io::Result<DuplexStream> {
        let (near, mut far) = duplex(1 << 16);
        let head = self.head.clone();
        let body = self.body.clone();
        let release_body = std::sync::Arc::clone(&self.release_body);
        drop(tokio::task::spawn_local(async move {
            let _ = read_head(&mut far).await;
            let _ = far.write_all(&head).await;
            release_body.notified().await;
            let _ = far.write_all(&body).await;
            let _ = far.shutdown().await;
        }));
        Ok(near)
    }

    async fn connect_upstream(&self) -> io::Result<DuplexStream> {
        Err(io::ErrorKind::NotConnected.into())
    }
}

/// When an origin sends headers for a small fixed-length response before its
/// body arrives, the relay forwards the headers immediately without waiting for
/// the body.
#[test]
fn split_small_fixed_length_response_forwards_headers_before_body_arrives() {
    use std::sync::Arc;
    use tokio::sync::Notify;

    let head = "HTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\n";
    let body = "hello world!";
    let release_body = Arc::new(Notify::new());
    let network = SplitResponseNetwork {
        head: head.as_bytes().to_vec(),
        body: body.as_bytes().to_vec(),
        release_body: Arc::clone(&release_body),
    };
    let told = Told::default();
    let relaying = relaying(every_host(), Upstream::Direct);
    let request = format!(
        "GET http://192.31.196.1/trickle HTTP/1.1\r\nHost: 192.31.196.1\r\nProxy-Authorization: {}\r\nConnection: close\r\n\r\n",
        authorization()
    );
    let (mut browser, relayed) = duplex(1 << 16);
    let driving = async {
        browser.write_all(request.as_bytes()).await.unwrap();
        let got_head = read_head(&mut browser).await;
        assert_eq!(got_head, head);
        // Only now release the origin's body bytes: if `answer` had awaited
        // the body before flushing headers, `read_head` above would have stalled.
        release_body.notify_one();
        let mut got_body = vec![0_u8; body.len()];
        browser.read_exact(&mut got_body).await.unwrap();
        String::from_utf8(got_body).unwrap()
    };
    let local = tokio::task::LocalSet::new();
    let (got_body, served) = goodfetch_test_support::runtime()
        .block_on(local.run_until(async {
            tokio::join!(driving, serve(relayed, &relaying, &network, &told))
        }));

    assert_eq!(got_body, body);
    assert_eq!(
        served,
        Served::Relayed {
            up: "GET /trickle HTTP/1.1\r\nHost: 192.31.196.1\r\n\r\n".len() as u64,
            down: (head.len() + body.len()) as u64,
        }
    );
}

/// A fake site network returning fixed raw response bytes per accepted
/// connection.
struct RawResponseNetwork {
    responses: Mutex<std::collections::VecDeque<Vec<u8>>>,
}

impl Network for RawResponseNetwork {
    type Stream = DuplexStream;

    async fn resolve(&self, host: &str, port: u16) -> Option<Resolved> {
        let ip = host.parse::<IpAddr>().ok()?;
        Some(Resolved {
            addresses: vec![SocketAddr::new(ip, port)],
        })
    }

    async fn connect(&self, _: SocketAddr) -> io::Result<DuplexStream> {
        let (near, mut far) = duplex(1 << 16);
        let reply = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_default();
        drop(tokio::task::spawn_local(async move {
            let _ = read_head(&mut far).await;
            let _ = far.write_all(&reply).await;
            let _ = far.shutdown().await;
        }));
        Ok(near)
    }

    async fn connect_upstream(&self) -> io::Result<DuplexStream> {
        Err(io::ErrorKind::NotConnected.into())
    }
}

/// Plain HTTP through the egress relay rejects bare CR (including `Set-Cookie`
/// and `Location` injection), NUL, and missing-colon response heads before
/// writing a single byte to the browser, records `invalid_response` for
/// `navigation_failed` (`net::ERR_INVALID_HTTP_RESPONSE`), and keeps folded
/// headers and lone LF line endings intact (ADRs 0067 and 0118, #4911).
#[rstest::rstest]
#[case::bare_cr_cookie(
    b"HTTP/1.1 200 OK\r\nX-Note: one\rSet-Cookie: injected=1\r\nContent-Length: 4\r\nConnection: close\r\n\r\nevil".as_slice(),
    true
)]
#[case::bare_cr_redirect(
    b"HTTP/1.1 302 Found\r\nX-Note: one\rLocation: /evil\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".as_slice(),
    true
)]
#[case::nul(
    b"HTTP/1.1 200 OK\r\nX-Note: one\0two\r\nContent-Length: 4\r\nConnection: close\r\n\r\nevil".as_slice(),
    true
)]
#[case::no_colon(
    b"HTTP/1.1 200 OK\r\nX-Note one two\r\nContent-Length: 4\r\nConnection: close\r\n\r\nevil".as_slice(),
    true
)]
#[case::folded(
    b"HTTP/1.1 200 OK\r\nX-Note: one\r\n two\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".as_slice(),
    false
)]
#[case::lone_lf(
    b"HTTP/1.1 200 OK\nX-Note: one\nContent-Length: 2\nConnection: close\n\nok".as_slice(),
    false
)]
fn plain_relay_refuses_malformed_heads_before_browser_and_keeps_folded_and_lone_lf(
    #[case] reply: &[u8],
    #[case] refused: bool,
) {
    let network = RawResponseNetwork {
        responses: Mutex::new(std::collections::VecDeque::from([reply.to_vec()])),
    };
    let told = Told::default();
    let relaying = relaying(every_host(), Upstream::Direct);
    let request = format!(
        "GET http://192.31.196.1/target HTTP/1.1\r\nHost: 192.31.196.1\r\nProxy-Authorization: {}\r\nConnection: close\r\n\r\n",
        authorization()
    );
    let (answer, served) = goodfetch_test_support::runtime().block_on(through(
        &request,
        &[],
        &relaying,
        &network,
        &told,
    ));
    let recorded = told.invalid_responses.into_inner().unwrap();

    if refused {
        assert_eq!(served, Served::Refused);
        assert!(
            answer.is_empty(),
            "zero bytes may reach the browser on malformed head, got: {answer:?}"
        );
        assert_eq!(
            recorded,
            vec![("http://192.31.196.1/target".to_owned(), "GET".to_owned())]
        );
    } else {
        assert!(matches!(served, Served::Relayed { .. }));
        assert_eq!(answer.as_bytes(), reply);
        assert_eq!(recorded, Vec::<(String, String)>::new());
    }
}

/// `Refusal::InvalidResponse` projects to `navigation_failed` carrying
/// `net::ERR_INVALID_HTTP_RESPONSE` (ADRs 0067 and 0118, #4911).
#[test]
fn refusal_invalid_response_projects_navigation_failed() {
    let url = "http://headers.test/bare-cr";
    let error = super::Refusal::InvalidResponse {
        url: url.to_owned(),
    }
    .error();
    assert_eq!(error.code(), "navigation_failed");
    assert_eq!(
        error.details().unwrap()["error"],
        serde_json::json!("net::ERR_INVALID_HTTP_RESPONSE")
    );
    assert_eq!(error.details().unwrap()["url"], serde_json::json!(url));
}

/// In-memory [`Network`] for deterministic fake-clock Happy Eyeballs tests of
/// `egress_relay::serve::connect_site` (ADR 0118, #5218).
struct RacingNetwork {
    addresses: Vec<SocketAddr>,
    stalled: Vec<SocketAddr>,
    refused: Vec<SocketAddr>,
    started: Mutex<Vec<(SocketAddr, std::time::Duration)>>,
    forgotten: Mutex<Vec<String>>,
    clock: goodfetch_engine::clock::Clock,
    origin: tokio::time::Instant,
}

impl Network for RacingNetwork {
    type Stream = DuplexStream;

    async fn resolve(&self, _host: &str, _port: u16) -> Option<Resolved> {
        Some(Resolved {
            addresses: self.addresses.clone(),
        })
    }

    async fn connect(&self, address: SocketAddr) -> io::Result<DuplexStream> {
        let elapsed = self.clock.now().duration_since(self.origin);
        self.started.lock().unwrap().push((address, elapsed));
        if self.stalled.contains(&address) {
            std::future::pending::<()>().await;
        }
        if self.refused.contains(&address) {
            return Err(io::Error::from(io::ErrorKind::ConnectionRefused));
        }
        let (near, mut far) = duplex(1 << 16);
        drop(tokio::task::spawn_local(async move {
            let _ = read_head(&mut far).await;
            let _ = far.write_all(SITE_ANSWER.as_bytes()).await;
            let _ = far.shutdown().await;
        }));
        Ok(near)
    }

    async fn connect_upstream(&self) -> io::Result<DuplexStream> {
        Err(io::ErrorKind::NotConnected.into())
    }

    async fn forget(&self, host: &str) {
        self.forgotten.lock().unwrap().push(host.to_owned());
    }
}

/// A stalled first site address starts the second address after
/// `resolver.attempt_delay` and wins without calling `Network::forget`
/// (ADR 0118, #5218).
///
/// Covers: `story:3-148`, `setting:resolver.attempt_delay`
#[test]
fn connect_site_starts_second_address_after_attempt_delay() {
    use std::time::{Duration, UNIX_EPOCH};

    let first = SocketAddr::new(PUBLIC, 443);
    let second = SocketAddr::new(OTHER, 443);
    let delays = goodfetch_engine::happy_eyeballs::Delays {
        resolution: Duration::from_millis(50),
        attempt: Duration::from_millis(250),
    };
    let runtime = goodfetch_test_support::runtime();
    let (answer, served, started, forgotten, waited) = runtime.block_on(async {
        let clock = goodfetch_engine::clock::Clock::paused(UNIX_EPOCH);
        let origin = clock.now();
        let network = RacingNetwork {
            addresses: vec![first, second],
            stalled: vec![first],
            refused: vec![],
            started: Mutex::default(),
            forgotten: Mutex::default(),
            clock,
            origin,
        };
        let told = Told::default();
        let relaying = Relaying {
            clock,
            delays,
            ..relaying(every_host(), Upstream::Direct)
        };
        let (answer, served) = through(
            &connect("dual.egress.test:443"),
            GET,
            &relaying,
            &network,
            &told,
        )
        .await;
        let waited = clock.now().duration_since(origin);
        (
            answer,
            served,
            network.started.into_inner().unwrap(),
            network.forgotten.into_inner().unwrap(),
            waited,
        )
    });

    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(matches!(served, Served::Relayed { .. }));
    assert_eq!(
        started,
        vec![(first, Duration::ZERO), (second, delays.attempt)]
    );
    assert_eq!(waited, delays.attempt);
    assert!(
        forgotten.is_empty(),
        "successful race must retain DNS cache"
    );
}

/// Multiple stalled site addresses share one `connect_deadline` (not one per
/// address) and invoke `Network::forget` when the race fails (ADR 0118, #5218).
///
/// Covers: `story:3-147`, `story:3-148`
#[test]
fn connect_site_multiple_stalled_addresses_time_out_within_one_connect_deadline() {
    use std::time::{Duration, UNIX_EPOCH};

    let first = SocketAddr::new(PUBLIC, 443);
    let second = SocketAddr::new(OTHER, 443);
    let delays = goodfetch_engine::happy_eyeballs::Delays {
        resolution: Duration::from_millis(50),
        attempt: Duration::from_millis(250),
    };
    let runtime = goodfetch_test_support::runtime();
    let (answer, served, started, forgotten, waited, unreached) = runtime.block_on(async {
        let clock = goodfetch_engine::clock::Clock::paused(UNIX_EPOCH);
        let origin = clock.now();
        let network = RacingNetwork {
            addresses: vec![first, second],
            stalled: vec![first, second],
            refused: vec![],
            started: Mutex::default(),
            forgotten: Mutex::default(),
            clock,
            origin,
        };
        let told = Told::default();
        let relaying = Relaying {
            clock,
            delays,
            ..relaying(every_host(), Upstream::Direct)
        };
        let (answer, served) = through(
            &connect("stalled.egress.test:443"),
            GET,
            &relaying,
            &network,
            &told,
        )
        .await;
        let waited = clock.now().duration_since(origin);
        (
            answer,
            served,
            network.started.into_inner().unwrap(),
            network.forgotten.into_inner().unwrap(),
            waited,
            told.unreached.into_inner().unwrap(),
        )
    });

    assert!(answer.starts_with("HTTP/1.1 502 Bad Gateway"), "{answer}");
    assert!(answer.contains("error=connection_timeout"), "{answer}");
    assert_eq!(served, Served::Failed);
    assert_eq!(
        started,
        vec![(first, Duration::ZERO), (second, delays.attempt)]
    );
    assert_eq!(waited, CONNECT_DEADLINE);
    assert_eq!(forgotten, vec!["stalled.egress.test".to_owned()]);
    assert_eq!(
        unreached,
        vec![("stalled.egress.test:443".to_owned(), Unreached::TimedOut)]
    );
}

/// When every site address refuses the connection, `connect_site` invokes
/// `Network::forget` so `LocalBinding` drops the failed DNS entry (RFC 8305
/// section 9, #5218).
#[test]
fn connect_site_forgets_host_when_every_address_is_refused() {
    use std::time::UNIX_EPOCH;

    let first = SocketAddr::new(PUBLIC, 443);
    let second = SocketAddr::new(OTHER, 443);
    let runtime = goodfetch_test_support::runtime();
    let (served, forgotten, unreached) = runtime.block_on(async {
        let clock = goodfetch_engine::clock::Clock::paused(UNIX_EPOCH);
        let origin = clock.now();
        let network = RacingNetwork {
            addresses: vec![first, second],
            stalled: vec![],
            refused: vec![first, second],
            started: Mutex::default(),
            forgotten: Mutex::default(),
            clock,
            origin,
        };
        let told = Told::default();
        let relaying = Relaying {
            clock,
            ..relaying(every_host(), Upstream::Direct)
        };
        let (_, served) = through(
            &connect("refused.egress.test:443"),
            GET,
            &relaying,
            &network,
            &told,
        )
        .await;
        (
            served,
            network.forgotten.into_inner().unwrap(),
            told.unreached.into_inner().unwrap(),
        )
    });

    assert_eq!(served, Served::Failed);
    assert_eq!(forgotten, vec!["refused.egress.test".to_owned()]);
    assert_eq!(
        unreached,
        vec![(
            "refused.egress.test:443".to_owned(),
            Unreached::ConnectionRefused
        )]
    );
}

/// Minimal in-process RFC 1035 TCP DNS responder for deterministic
/// `LocalBinding::forget` tests of `Tcp::connect_upstream_within`: answers
/// every `A` query with `answers` (TTL 60 s) and counts `A` queries received.
struct StubDns {
    address: SocketAddr,
    a_queries: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

fn serve_dns_connection(
    mut stream: std::net::TcpStream,
    answers: &[Ipv4Addr],
    a_queries: &std::sync::atomic::AtomicUsize,
    stop: &std::sync::atomic::AtomicBool,
) {
    use std::io::{Read as _, Write as _};
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
    while !stop.load(Ordering::Relaxed) {
        let mut len_buf = [0_u8; 2];
        match stream.read_exact(&mut len_buf) {
            Ok(()) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }
        let len = usize::from(u16::from_be_bytes(len_buf));
        let mut req = vec![0_u8; len];
        if stream.read_exact(&mut req).is_err() || req.len() < 17 {
            break;
        }
        let mut pos = 12;
        while pos < req.len() && req[pos] != 0 {
            pos += 1 + usize::from(req[pos]);
        }
        let qend = pos + 5;
        if qend > req.len() {
            break;
        }
        let qtype = u16::from_be_bytes([req[pos + 1], req[pos + 2]]);
        let include_answers = qtype == 1;
        if include_answers {
            a_queries.fetch_add(1, Ordering::SeqCst);
        }
        let ancount = if include_answers {
            u16::try_from(answers.len()).unwrap()
        } else {
            0
        };
        let nscount: u16 = u16::from(!include_answers);
        let mut resp = Vec::with_capacity(qend + answers.len() * 16 + 40);
        resp.extend_from_slice(&req[0..2]);
        resp.extend_from_slice(&[0x81, 0x80, 0x00, 0x01]);
        resp.extend_from_slice(&ancount.to_be_bytes());
        resp.extend_from_slice(&nscount.to_be_bytes());
        resp.extend_from_slice(&[0x00, 0x00]);
        resp.extend_from_slice(&req[12..qend]);
        if include_answers {
            for ip in answers {
                resp.extend_from_slice(&[0xC0, 0x0C, 0x00, 0x01, 0x00, 0x01]);
                resp.extend_from_slice(&60_u32.to_be_bytes());
                resp.extend_from_slice(&[0x00, 0x04]);
                resp.extend_from_slice(&ip.octets());
            }
        } else {
            // Negative-cacheable NODATA SOA (TTL 60s, MINIMUM 60s) so
            // AAAA lookups hit AnswerCache during paused-clock races.
            resp.extend_from_slice(&[0x00, 0x00, 0x06, 0x00, 0x01]);
            resp.extend_from_slice(&60_u32.to_be_bytes());
            resp.extend_from_slice(&22_u16.to_be_bytes());
            resp.extend_from_slice(&[0x00, 0x00]);
            resp.extend_from_slice(&1_u32.to_be_bytes());
            for _ in 0..4 {
                resp.extend_from_slice(&60_u32.to_be_bytes());
            }
        }
        let resp_len = u16::try_from(resp.len()).unwrap().to_be_bytes();
        if stream.write_all(&resp_len).is_err() || stream.write_all(&resp).is_err() {
            break;
        }
    }
}

impl StubDns {
    fn start(answers: Vec<Ipv4Addr>) -> Self {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::Duration;

        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let a_queries = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let a_queries_bg = Arc::clone(&a_queries);
        let stop_bg = Arc::clone(&stop);

        let handle = std::thread::spawn(move || {
            let mut conns = Vec::new();
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let answers = answers.clone();
                        let a_queries_conn = Arc::clone(&a_queries_bg);
                        let stop_conn = Arc::clone(&stop_bg);
                        conns.push(std::thread::spawn(move || {
                            serve_dns_connection(stream, &answers, &a_queries_conn, &stop_conn);
                        }));
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            for conn in conns {
                let _ = conn.join();
            }
        });

        Self {
            address,
            a_queries,
            stop,
            handle: Some(handle),
        }
    }

    fn a_queries(&self) -> usize {
        self.a_queries.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for StubDns {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Loopback TCP listener whose listen backlog of 1 is filled without calling
/// `accept`, so Linux drops subsequent SYNs until the client's deadline fires.
#[cfg(target_os = "linux")]
struct UpstreamBlackhole {
    _listener: std::net::TcpListener,
    _held: Vec<std::net::TcpStream>,
}

#[cfg(target_os = "linux")]
impl UpstreamBlackhole {
    fn try_bind_on(address: SocketAddr) -> io::Result<Self> {
        use std::time::Duration;

        let rt = goodfetch_runtime::current_thread()
            .enable_io()
            .build()
            .unwrap();
        let listener = rt.block_on(async {
            let socket = tokio::net::TcpSocket::new_v4()?;
            socket.bind(address)?;
            socket.listen(1)?.into_std()
        })?;
        let bound = listener.local_addr()?;
        let mut held = Vec::new();
        while held.len() < 16 {
            match std::net::TcpStream::connect_timeout(&bound, Duration::from_millis(25)) {
                Ok(stream) => held.push(stream),
                Err(_) => break,
            }
        }
        Ok(Self {
            _listener: listener,
            _held: held,
        })
    }
}

/// Builds a `LocalBinding` resolving through `stub_dns` on `clock` and binding
/// outbound IPv4 sockets to `127.0.0.1`.
fn local_binding_with_dns(
    stub_dns: &StubDns,
    clock: goodfetch_engine::clock::Clock,
) -> goodfetch_engine::http_client::LocalBinding {
    let dns = goodfetch_engine::dns::Dns::new(
        goodfetch_engine::dns::HostMapping::default(),
        goodfetch_engine::dns::ResolverConfiguration::name_servers([stub_dns.address]),
        clock,
    );
    goodfetch_engine::http_client::LocalBinding::new(
        goodfetch_engine::local_addresses::SessionAddresses {
            ipv4: Some(Ipv4Addr::LOCALHOST),
            ipv6: None,
        },
        goodfetch_engine::local_addresses::Device::of(None),
        &dns,
    )
}

/// Linux: a stalled first upstream proxy address in `Tcp::connect_upstream_within`
/// starts the second address after `resolver.attempt_delay` on the paused clock,
/// connects to it, and retains the cached DNS entry under `LocalBinding`
/// (ADR 0118, #5218).
///
/// Covers: `story:3-148`, `setting:resolver.attempt_delay`
#[cfg(target_os = "linux")]
#[test]
fn tcp_connect_upstream_starts_second_address_after_attempt_delay_and_keeps_dns_cache() {
    use std::time::{Duration, UNIX_EPOCH};

    let stalled_ip = Ipv4Addr::new(127, 0, 0, 2);
    let live_ip = Ipv4Addr::new(127, 0, 0, 3);
    let (std_listener, port, _blackhole) = (0..16)
        .find_map(|_| {
            let listener = std::net::TcpListener::bind((live_ip, 0)).ok()?;
            let port = listener.local_addr().ok()?.port();
            let blackhole =
                UpstreamBlackhole::try_bind_on(SocketAddr::from((stalled_ip, port))).ok()?;
            listener.set_nonblocking(true).ok()?;
            Some((listener, port, blackhole))
        })
        .expect("must bind a shared port on 127.0.0.2 and 127.0.0.3");

    let stub_dns = StubDns::start(vec![stalled_ip, live_ip]);
    let delays = goodfetch_engine::happy_eyeballs::Delays {
        resolution: Duration::from_millis(50),
        attempt: Duration::from_millis(250),
    };
    let runtime = goodfetch_test_support::runtime();
    let (answer, served, waited, queries_before, queries_after) = runtime.block_on(async {
        let clock = goodfetch_engine::clock::Clock::paused(UNIX_EPOCH);
        let local = local_binding_with_dns(&stub_dns, clock);
        let empty = goodfetch_engine::dns::HostMapping::default();
        let warmed =
            goodfetch_test_support::HeldClock::run(local.lookup("proxy.race.test", port, &empty))
                .await
                .unwrap();
        assert_eq!(
            warmed,
            vec![
                SocketAddr::from((stalled_ip, port)),
                SocketAddr::from((live_ip, port))
            ]
        );
        let queries_before = stub_dns.a_queries();

        let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
        let tcp = super::Tcp {
            mapping: goodfetch_engine::dns::HostMapping::new([(
                "public.ssrf.test".to_owned(),
                vec![PUBLIC],
            )]),
            upstream: Some(("proxy.race.test".to_owned(), port)),
            upstream_tls: None,
            judged: None,
            local: Some(local.clone()),
            clock,
            delays,
        };
        let relaying = Relaying {
            clock,
            delays,
            ..relaying(
                every_host(),
                Upstream::Http {
                    authorization: None,
                },
            )
        };
        let told = Told::default();
        let request = connect("public.ssrf.test:443");
        let started = clock.now();
        let ((answer, served), ()) =
            tokio::join!(through(&request, GET, &relaying, &tcp, &told), async {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = read_head(&mut stream).await;
                stream
                    .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .await
                    .unwrap();
                let _ = read_head(&mut stream).await;
                stream.write_all(SITE_ANSWER.as_bytes()).await.unwrap();
                let _ = stream.shutdown().await;
            });
        let waited = clock.now().duration_since(started);
        let _ =
            goodfetch_test_support::HeldClock::run(local.lookup("proxy.race.test", port, &empty))
                .await
                .unwrap();
        let queries_after = stub_dns.a_queries();
        (answer, served, waited, queries_before, queries_after)
    });

    assert!(answer.ends_with("ok"), "{answer}");
    assert!(matches!(served, Served::Relayed { .. }));
    assert_eq!(waited, delays.attempt);
    assert_eq!(queries_before, 1);
    assert_eq!(
        queries_after, 1,
        "successful upstream connect must retain cached DNS under LocalBinding"
    );
}

/// Linux: multiple stalled upstream proxy addresses in `Tcp::connect_upstream_within`
/// time out together within one shared `connect_deadline` and call
/// `LocalBinding::forget` to evict cached DNS (RFC 8305 section 9, #5218).
///
/// Covers: `story:3-147`, `story:3-148`
#[cfg(target_os = "linux")]
#[test]
fn tcp_connect_upstream_multiple_stalled_addresses_time_out_within_one_deadline_and_forget_dns() {
    use std::time::{Duration, UNIX_EPOCH};

    let first_ip = Ipv4Addr::new(127, 0, 0, 4);
    let second_ip = Ipv4Addr::new(127, 0, 0, 5);
    let (port, _first, _second) = (0..16)
        .find_map(|_| {
            let probe = std::net::TcpListener::bind((first_ip, 0)).ok()?;
            let port = probe.local_addr().ok()?.port();
            drop(probe);
            let first = UpstreamBlackhole::try_bind_on(SocketAddr::from((first_ip, port))).ok()?;
            let second =
                UpstreamBlackhole::try_bind_on(SocketAddr::from((second_ip, port))).ok()?;
            Some((port, first, second))
        })
        .expect("must bind a shared port on 127.0.0.4 and 127.0.0.5");

    let stub_dns = StubDns::start(vec![first_ip, second_ip]);
    let delays = goodfetch_engine::happy_eyeballs::Delays {
        resolution: Duration::from_millis(50),
        attempt: Duration::from_millis(250),
    };
    let runtime = goodfetch_test_support::runtime();
    let (answer, served, waited, met, queries_before, queries_after) = runtime.block_on(async {
        let clock = goodfetch_engine::clock::Clock::paused(UNIX_EPOCH);
        let local = local_binding_with_dns(&stub_dns, clock);
        let empty = goodfetch_engine::dns::HostMapping::default();
        let _ = goodfetch_test_support::HeldClock::run(local.lookup(
            "proxy.stalled.test",
            port,
            &empty,
        ))
        .await
        .unwrap();
        let queries_before = stub_dns.a_queries();

        let tcp = super::Tcp {
            mapping: goodfetch_engine::dns::HostMapping::new([(
                "public.ssrf.test".to_owned(),
                vec![PUBLIC],
            )]),
            upstream: Some(("proxy.stalled.test".to_owned(), port)),
            upstream_tls: None,
            judged: None,
            local: Some(local.clone()),
            clock,
            delays,
        };
        let relaying = Relaying {
            clock,
            delays,
            ..relaying(
                every_host(),
                Upstream::Http {
                    authorization: None,
                },
            )
        };
        let told = Told::default();
        let started = clock.now();
        let (answer, served) = Box::pin(through(
            &connect("public.ssrf.test:443"),
            GET,
            &relaying,
            &tcp,
            &told,
        ))
        .await;
        let waited = clock.now().duration_since(started);
        let _ = goodfetch_test_support::HeldClock::run(local.lookup(
            "proxy.stalled.test",
            port,
            &empty,
        ))
        .await
        .unwrap();
        let queries_after = stub_dns.a_queries();
        (
            answer,
            served,
            waited,
            told.met.into_inner().unwrap(),
            queries_before,
            queries_after,
        )
    });

    assert!(answer.starts_with("HTTP/1.1 502 Bad Gateway"), "{answer}");
    assert_eq!(served, Served::Failed);
    assert_eq!(waited, CONNECT_DEADLINE);
    assert_eq!(met, vec![Met::Unreachable]);
    assert_eq!(queries_before, 1);
    assert_eq!(
        queries_after, 2,
        "connect_deadline timeout on stalled upstream addresses must call LocalBinding::forget"
    );
}

/// When every upstream proxy address refuses the connection, `Tcp::connect_upstream_within`
/// calls `LocalBinding::forget` to evict cached DNS (RFC 8305 section 9, #5218).
#[test]
fn tcp_connect_upstream_all_refused_forgets_dns_cache() {
    use std::time::UNIX_EPOCH;

    let closed = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);

    let stub_dns = StubDns::start(vec![Ipv4Addr::LOCALHOST]);
    let runtime = goodfetch_test_support::runtime();
    let (answer, served, queries_before, queries_after) = runtime.block_on(async {
        let clock = goodfetch_engine::clock::Clock::paused(UNIX_EPOCH);
        let local = local_binding_with_dns(&stub_dns, clock);
        let empty = goodfetch_engine::dns::HostMapping::default();
        let _ = goodfetch_test_support::HeldClock::run(local.lookup(
            "proxy.refused.test",
            port,
            &empty,
        ))
        .await
        .unwrap();
        let queries_before = stub_dns.a_queries();

        let tcp = super::Tcp {
            mapping: goodfetch_engine::dns::HostMapping::new([(
                "public.ssrf.test".to_owned(),
                vec![PUBLIC],
            )]),
            upstream: Some(("proxy.refused.test".to_owned(), port)),
            upstream_tls: None,
            judged: None,
            local: Some(local.clone()),
            clock,
            delays: goodfetch_engine::happy_eyeballs::Delays::default(),
        };
        let relaying = Relaying {
            clock,
            ..relaying(
                every_host(),
                Upstream::Http {
                    authorization: None,
                },
            )
        };
        let told = Told::default();
        let (answer, served) = Box::pin(through(
            &connect("public.ssrf.test:443"),
            GET,
            &relaying,
            &tcp,
            &told,
        ))
        .await;
        let _ = goodfetch_test_support::HeldClock::run(local.lookup(
            "proxy.refused.test",
            port,
            &empty,
        ))
        .await
        .unwrap();
        let queries_after = stub_dns.a_queries();
        (answer, served, queries_before, queries_after)
    });

    assert!(answer.starts_with("HTTP/1.1 502 Bad Gateway"), "{answer}");
    assert_eq!(served, Served::Failed);
    assert_eq!(queries_before, 1);
    assert_eq!(
        queries_after, 2,
        "all-refused upstream proxy addresses must call LocalBinding::forget"
    );
}

/// An `https://` upstream proxy whose TLS handshake stalls is bounded by the
/// same single shared `connect_deadline` on the paused clock and retains cached
/// DNS under `LocalBinding` because TCP succeeded (RFC 8305 section 9, #5218).
#[test]
fn tcp_connect_upstream_https_proxy_handshake_shares_connect_deadline_and_keeps_dns_cache() {
    use std::time::UNIX_EPOCH;

    let (_server, trusted) = tls_proxy_server_and_trust();
    let stub_dns = StubDns::start(vec![Ipv4Addr::LOCALHOST]);
    let runtime = goodfetch_test_support::runtime();
    let (answer, served, waited, queries_before, queries_after) = runtime.block_on(async {
        let clock = goodfetch_engine::clock::Clock::paused(UNIX_EPOCH);
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_stall = tokio::spawn(async move {
            let Ok((_stream, _)) = listener.accept().await else {
                return;
            };
            std::future::pending::<()>().await;
        });

        let local = local_binding_with_dns(&stub_dns, clock);
        let empty = goodfetch_engine::dns::HostMapping::default();
        let _ = goodfetch_test_support::HeldClock::run(local.lookup(TLS_PROXY, port, &empty))
            .await
            .unwrap();
        let queries_before = stub_dns.a_queries();

        let tcp = super::Tcp {
            mapping: goodfetch_engine::dns::HostMapping::new([(
                "public.ssrf.test".to_owned(),
                vec![PUBLIC],
            )]),
            upstream: Some((TLS_PROXY.to_owned(), port)),
            upstream_tls: Some(std::sync::Arc::new(trusted.client_config(clock, None))),
            judged: None,
            local: Some(local.clone()),
            clock,
            delays: goodfetch_engine::happy_eyeballs::Delays::default(),
        };
        let relaying = Relaying {
            clock,
            ..relaying(
                every_host(),
                Upstream::Http {
                    authorization: None,
                },
            )
        };
        let told = Told::default();
        let started = clock.now();
        let (answer, served) = Box::pin(through(
            &connect("public.ssrf.test:443"),
            GET,
            &relaying,
            &tcp,
            &told,
        ))
        .await;
        let waited = clock.now().duration_since(started);
        accept_stall.abort();

        let _ = goodfetch_test_support::HeldClock::run(local.lookup(TLS_PROXY, port, &empty))
            .await
            .unwrap();
        let queries_after = stub_dns.a_queries();
        (answer, served, waited, queries_before, queries_after)
    });

    assert!(answer.starts_with("HTTP/1.1 502 Bad Gateway"), "{answer}");
    assert_eq!(served, Served::Failed);
    assert_eq!(waited, CONNECT_DEADLINE);
    assert_eq!(queries_before, 1);
    assert_eq!(
        queries_after, 1,
        "post-TCP TLS handshake timeout must retain cached DNS under LocalBinding"
    );
}
