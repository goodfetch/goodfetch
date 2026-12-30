//! Benchmark scenarios for `benches/instructions.rs` and `benches/heap.rs`
//! (ADR 0071), exposed privately behind `#[doc(hidden)]` so benchmark targets
//! link against the library crate instead of compiling internal source files
//! via `#[path]`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_cdp::generated::{fetch, network};
use goodfetch_cdp::{Command, Connection, Framer};
use goodfetch_clean_up_rules::matching::{Choices, ResourceKind};
use goodfetch_clean_up_rules::never_block::NeverBlock;
use goodfetch_clean_up_rules::rules::FilterLists;
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::egress::{Policy, RequestKind};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream};

use crate::cdp::driver::world;
use crate::cdp::{PausedId, RequestHeaders};
use crate::egress_relay::{authority, client_hello, serve, terminate};
use crate::guard::check;
use crate::interception::steps;
use crate::url_pattern::UrlPattern;

/// How long the guard's check may wait in the page.
const SLICE: Duration = Duration::from_secs(1);

/// Opaque wrapper around the interception pipeline's step-4 blocking state for
/// benchmark setup.
#[derive(Clone)]
pub struct Blocking(steps::Blocking);

/// Opaque wrapper around the terminating egress-relay fixture built outside
/// the measured loop.
pub struct Terminated {
    relaying: serve::Relaying,
    certificate: (Vec<u8>, Vec<u8>),
}

/// What the browser end answers the one-time guard bundle install with:
/// a kept remote-object handle (`objectId`).
fn installed_handle(id: &Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(&json!({
        "id": id,
        "result": { "result": { "type": "object", "objectId": "guard-bundle-1" } },
    }))
    .expect("invariant: an answer encodes");
    bytes.push(0);
    bytes
}

/// What the browser end answers each check with: a ready, armed target.
fn ready(id: &Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(&json!({
        "id": id,
        "result": { "result": { "type": "object", "value": { "state": "armed", "x": 180.5, "y": 120.0 } } },
    }))
    .expect("invariant: an answer encodes");
    bytes.push(0);
    bytes
}

/// A browser end that answers `Runtime.evaluate` with [`installed_handle`] and
/// every check command with [`ready`], until the client closes its end.
async fn browser(mut stream: DuplexStream) {
    let mut framer = Framer::default();
    let mut buffer = vec![0; 1 << 16];
    loop {
        while let Some(frame) = framer.next_frame().expect("invariant: the client frames") {
            let command: Value =
                serde_json::from_slice(&frame).expect("invariant: a command is JSON");
            let answer = if command["method"] == "Runtime.evaluate" {
                installed_handle(&command["id"])
            } else {
                ready(&command["id"])
            };
            if stream.write_all(&answer).await.is_err() {
                return;
            }
        }
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(count) => framer.push(&buffer[..count]),
        }
    }
}

/// Runs `count` guard check-and-arm round trips over an in-memory CDP duplex
/// stream; returns how many found the target ready.
///
/// # Cancel safety
///
/// Dropping the future drops the in-memory duplex stream and cancels all work.
///
/// # Panics
///
/// Panics if the in-process fake browser violates the benchmark's protocol
/// invariants.
pub async fn check_and_arm(count: usize) -> usize {
    let (client, end) = tokio::io::duplex(1 << 16);
    let (reader, writer) = tokio::io::split(client);
    let (connection, driver) = Connection::new(reader, writer, CountedWork::default(), None);
    let (_, ready, ()) = tokio::join!(
        driver.run(),
        async {
            let install = world::evaluate_handle(&check::GUARD_BUNDLE, 1);
            let installed = connection
                .send(None, &install, Duration::from_secs(30))
                .await
                .expect("invariant: the browser end installs the guard bundle");
            let bundle_id = installed
                .result
                .object_id
                .expect("invariant: the browser end answers a kept bundle handle");
            let mut ready = 0;
            for _ in 0..count {
                let command = world::call_handle_typed::<_, check::Seen>(
                    &bundle_id,
                    check::CALL_CHECK,
                    check::argument(
                        check::Target::Locator("#target", None, &[]),
                        "pointer",
                        SLICE,
                        false,
                        goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
                        check::CheckExtras::default(),
                    ),
                    true,
                );
                let returned = connection
                    .send(None, &command, Duration::from_secs(30))
                    .await
                    .expect("invariant: the browser end answers every check");
                let seen = returned
                    .result
                    .value
                    .expect("invariant: the browser end answers a ready target");
                if matches!(seen, check::Seen::Armed { .. }) {
                    ready += 1;
                }
            }
            drop(connection);
            ready
        },
        browser(end)
    );
    ready
}

/// The page routes of the interception scenario: globs a program arms,
/// none matching the scenario's requests.
const ROUTES: [&str; 8] = [
    "**/api/**",
    "**/*.{png,jpg,webp}",
    "**/analytics.js",
    "https://cdn.example.test/**",
    "**/login*",
    "**/graphql",
    "**/*.woff2",
    "**/ads/**",
];

/// Maps a main-frame CDP resource type into the Filter lists' [`ResourceKind`].
fn main_frame_resource_kind(resource_type: network::ResourceType) -> ResourceKind {
    match resource_type {
        network::ResourceType::Document => ResourceKind::Document,
        network::ResourceType::Stylesheet => ResourceKind::Stylesheet,
        network::ResourceType::Image => ResourceKind::Image,
        network::ResourceType::Media => ResourceKind::Media,
        network::ResourceType::Font => ResourceKind::Font,
        network::ResourceType::Script => ResourceKind::Script,
        network::ResourceType::Xhr
        | network::ResourceType::Fetch
        | network::ResourceType::EventSource => ResourceKind::Xhr,
        network::ResourceType::WebSocket => ResourceKind::WebSocket,
        network::ResourceType::Ping => ResourceKind::Ping,
        network::ResourceType::CspViolationReport => ResourceKind::CspReport,
        _ => ResourceKind::Other,
    }
}

/// The `index`th request the browser end pauses, as a page's requests mix.
fn paused(index: usize) -> Vec<u8> {
    let site = format!("site-{}.example.test", index % 100);
    let (url, resource_type) = match index % 10 {
        0 => (
            format!("https://tracker.example.test/shelf/{index}/items?page=2"),
            "Document",
        ),
        1 | 2 => (
            format!("https://{site}/shelf/{index}/items?page=2"),
            "Document",
        ),
        3 => (format!("https://{site}/js/adobe-analytics.js"), "Script"),
        4 => (format!("https://{site}/img/top-ad-sidebar.gif"), "Image"),
        5 | 6 => (format!("https://{site}/static/{index}/app.js"), "Script"),
        7 => (format!("https://{site}/static/site.css"), "Stylesheet"),
        _ => (format!("https://{site}/media/{index}/photo.avif"), "Image"),
    };
    let mut bytes = serde_json::to_vec(&json!({
        "method": "Fetch.requestPaused",
        "params": {
            "requestId": format!("interception-job-{index}.0"),
            "request": {
                "url": url,
                "method": "GET",
                "headers": {
                    "Accept": "text/html,application/xhtml+xml",
                    "Referer": format!("https://{site}/"),
                    "User-Agent": "Mozilla/5.0 (X11; Linux x86_64) Chrome/156.0.0.0",
                    "Upgrade-Insecure-Requests": "1",
                },
                "initialPriority": "VeryHigh",
                "referrerPolicy": "strict-origin-when-cross-origin",
            },
            "frameId": "8D5B4C2A9E1F",
            "resourceType": resource_type,
        },
    }))
    .expect("invariant: an event encodes");
    bytes.push(0);
    bytes
}

/// A browser end that answers every command with an empty result and,
/// after each, pauses the next of `count` requests.
async fn pausing_browser(mut stream: DuplexStream, count: usize) {
    let mut paused_so_far = 0;
    let mut framer = Framer::default();
    let mut buffer = vec![0; 1 << 16];
    loop {
        while let Some(frame) = framer.next_frame().expect("invariant: the client frames") {
            let command: Value =
                serde_json::from_slice(&frame).expect("invariant: a command is JSON");
            let mut answer = serde_json::to_vec(&json!({ "id": command["id"], "result": {} }))
                .expect("invariant: an answer encodes");
            answer.push(0);
            if stream.write_all(&answer).await.is_err() {
                return;
            }
            if paused_so_far < count {
                if stream.write_all(&paused(paused_so_far)).await.is_err() {
                    return;
                }
                paused_so_far += 1;
            }
        }
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(count) => framer.push(&buffer[..count]),
        }
    }
}

/// The domain policy of the interception scenario: a hundred hosts allowed.
fn policy() -> Policy {
    let allowed: Vec<String> = (0..100)
        .map(|entry| format!("site-{entry}.example.test"))
        .collect();
    Policy::new(&allowed, &[] as &[&str]).expect("invariant: every entry is a host")
}

/// Sends `command` and reads the browser end's answer.
async fn sent<C: Command>(connection: &Connection, command: &C) {
    connection
        .send(None, command, Duration::from_secs(30))
        .await
        .expect("invariant: the browser end answers every command");
}

/// Builds the interception scenario's step-4 blocking state outside the
/// measured work: the embedded Filter lists loaded once and every list on.
///
/// # Panics
///
/// Panics if the embedded Filter lists fail to load.
#[must_use]
pub fn filter_lists() -> Blocking {
    let lists = FilterLists::embedded().expect("invariant: the embedded Filter lists load");
    Blocking(steps::Blocking {
        never_block: Arc::new(NeverBlock::new()),
        lists: Some(Arc::new(lists)),
        choices: Choices {
            ads: true,
            trackers: true,
            annoyances: true,
            ..Choices::default()
        },
        work: CountedWork::default(),
    })
}

/// Runs `count` paused requests through the interception pipeline under
/// `blocking`'s step 4; returns how many it sent on.
///
/// # Cancel safety
///
/// Dropping the future drops the in-memory duplex stream and cancels all work.
///
/// # Panics
///
/// Panics if the in-process fake browser violates the benchmark's protocol
/// invariants.
pub async fn intercept(count: usize, blocking: &Blocking) -> usize {
    let routes: Vec<UrlPattern> = ROUTES
        .iter()
        .map(|glob| UrlPattern::glob(glob).expect("invariant: the globs read"))
        .collect();
    let policy = policy();
    let (client, end) = tokio::io::duplex(1 << 16);
    let (reader, writer) = tokio::io::split(client);
    let (connection, driver) = Connection::new(reader, writer, CountedWork::default(), None);
    let (_, sent_on, ()) = tokio::join!(
        driver.run(),
        async {
            let mut events = connection.subscribe(None);
            sent(&connection, &fetch::EnableParams::default()).await;
            let mut sent_on = 0;
            for _ in 0..count {
                let event = events
                    .next()
                    .await
                    .expect("invariant: the browser end pauses every request");
                let mut paused = event
                    .read::<fetch::RequestPausedEvent>()
                    .expect("invariant: the browser end pauses requests");
                let id = PausedId::new(std::mem::take(&mut paused.request_id));
                let url = &paused.request.url;
                if routes.iter().any(|route| route.matches(url)) {
                    continue;
                }
                let overrides = steps::Overrides::default();
                let source = paused
                    .request
                    .headers
                    .get("Referer")
                    .and_then(Value::as_str)
                    .unwrap_or(url);
                let request = steps::Paused {
                    id: &id,
                    url,
                    method: &paused.request.method,
                    overrides: &overrides,
                    headers: RequestHeaders::of(&paused.request.headers),
                    kind: main_frame_resource_kind(paused.resource_type),
                    source_url: source,
                    egress: RequestKind::Page,
                };
                match steps::send_on(
                    &request,
                    &policy,
                    &blocking.0,
                    steps::Additions::default(),
                    false,
                ) {
                    Ok(steps::Sent::Continue(command)) => {
                        sent(&connection, &command.into_params()).await;
                        sent_on += 1;
                    }
                    Ok(steps::Sent::StandIn { fulfill, .. }) => {
                        sent(&connection, &fulfill.into_params()).await;
                    }
                    Err(_) => {
                        let failed = fetch::FailRequestParams {
                            request_id: id.as_str().to_owned(),
                            error_reason: network::ErrorReason::BlockedByClient,
                        };
                        sent(&connection, &failed).await;
                    }
                }
            }
            drop(connection);
            sent_on
        },
        pausing_browser(end, count)
    );
    sent_on
}

/// The relay scenarios' Session credentials, as the browser sends them.
const RELAY_AUTHORIZATION: &str = "Basic Z29vZGZldGNoOnNlc3Npb24tc2VjcmV0";

/// The public address every site of the relay scenarios resolves to.
const SITE_ADDRESS: std::net::IpAddr =
    std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 31, 196, 7));

/// The most far ends of connections a relay scenario leaves unread.
const UNREAD_FAR_ENDS: usize = 4;

/// The network beyond the relay: every name resolves to [`SITE_ADDRESS`],
/// an address to itself, and each connection's far end goes to the scenario.
struct InMemory {
    far_ends: tokio::sync::mpsc::Sender<DuplexStream>,
}

impl serve::Network for InMemory {
    type Stream = DuplexStream;

    fn resolve(
        &self,
        host: &str,
        port: u16,
    ) -> impl Future<Output = Option<serve::Resolved>> + Send {
        let address = host.parse().unwrap_or(SITE_ADDRESS);
        std::future::ready(Some(serve::Resolved {
            addresses: vec![std::net::SocketAddr::new(address, port)],
        }))
    }

    fn connect(
        &self,
        _: std::net::SocketAddr,
    ) -> impl Future<Output = std::io::Result<DuplexStream>> + Send {
        let (near, far) = tokio::io::duplex(1 << 16);
        std::future::ready(match self.far_ends.try_send(far) {
            Ok(()) => Ok(near),
            Err(_) => Err(std::io::Error::other(
                "the scenario has not read the far ends of its earlier connections",
            )),
        })
    }

    fn connect_upstream(&self) -> impl Future<Output = std::io::Result<DuplexStream>> + Send {
        std::future::ready(Err(std::io::ErrorKind::NotConnected.into()))
    }
}

/// The relay tells no Session anything in the scenarios.
struct Unobserved;

impl serve::Observe for Unobserved {
    fn unreached(&self, _: &str, _: serve::Unreached) {}
    fn reached(&self, _: &str) {}
    fn refused(&self, _: &goodfetch_engine::egress::Refused, _: &str) {}
    fn upstream(&self, _: &str, _: serve::Met) {}
    async fn unauthenticated(&self, _: bool) {}
    fn terminated(&self, _: &str, _: Option<&goodfetch_engine::tls::ExceptionUsed>) {}
    fn stopped(&self, _: &str, _: &str, _: &terminate::Stop) {}
    fn client_hello(&self, _: &str, _: client_hello::ClientHello) {}
}

/// The relaying of the scenarios: a domain policy of a hundred entries and no
/// upstream proxy.
fn relaying() -> serve::Relaying {
    let allowed: Vec<String> = (0..100)
        .map(|index| format!("site-{index}.example.test"))
        .collect();
    serve::Relaying {
        policy: Policy::new(&allowed, &["tracker.example.test"])
            .expect("invariant: the scenario's hosts are hosts"),
        authorization: RELAY_AUTHORIZATION.to_owned(),
        upstream: serve::Upstream::Direct,
        bypasses: Box::new(|_| false),
        terminating: None,
        clock: goodfetch_engine::clock::Clock::system(),
        delays: goodfetch_engine::happy_eyeballs::Delays::default(),
        connect_deadline: Duration::from_secs(10),
    }
}

/// One browser connection through the relay: its authenticated `CONNECT`,
/// then `sent` bytes through the tunnel once it opened.
async fn relayed_connection(
    relaying: &serve::Relaying,
    network: &InMemory,
    far_ends: &mut tokio::sync::mpsc::Receiver<DuplexStream>,
    sent: usize,
) -> usize {
    let (mut browser, relayed) = tokio::io::duplex(1 << 16);
    let request = format!(
        "CONNECT site-7.example.test:443 HTTP/1.1\r\nHost: site-7.example.test:443\r\nProxy-Authorization: {RELAY_AUTHORIZATION}\r\n\r\n"
    );
    let chunk = vec![0x5a; 16 * 1024];
    let (_, (), read) = tokio::join!(
        serve::serve(relayed, relaying, network, &Unobserved),
        async {
            browser
                .write_all(request.as_bytes())
                .await
                .expect("invariant: the relay reads the request");
            let mut established = [0; 39];
            browser
                .read_exact(&mut established)
                .await
                .expect("invariant: the relay opens the tunnel");
            assert!(
                established.starts_with(b"HTTP/1.1 200"),
                "invariant: the relay opens the tunnel"
            );
            let mut left = sent;
            while left > 0 {
                let part = left.min(chunk.len());
                browser
                    .write_all(&chunk[..part])
                    .await
                    .expect("invariant: the tunnel carries the bytes");
                left -= part;
            }
            drop(browser);
        },
        async {
            let mut far = far_ends
                .recv()
                .await
                .expect("invariant: the relay connects once");
            let mut buffer = vec![0; 16 * 1024];
            let mut read = 0;
            loop {
                match far.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(count) => read += count,
                }
            }
            drop(far);
            read
        }
    );
    read
}

/// Sets up `count` connections through the relay, closing each once its tunnel
/// opens; returns how many opened.
///
/// # Cancel safety
///
/// Dropping the future drops all in-memory streams and cancels all work.
pub async fn relay_connections(count: usize) -> usize {
    let relaying = relaying();
    let (sender, mut far_ends) = tokio::sync::mpsc::channel(UNREAD_FAR_ENDS);
    let network = InMemory { far_ends: sender };
    let mut opened = 0;
    for _ in 0..count {
        relayed_connection(&relaying, &network, &mut far_ends, 0).await;
        opened += 1;
    }
    opened
}

/// Forwards `mebibytes` MiB through one tunnel of the relay; returns the bytes
/// the far end read.
///
/// # Cancel safety
///
/// Dropping the future drops all in-memory streams and cancels all work.
pub async fn relay_tunnel(mebibytes: usize) -> usize {
    let relaying = relaying();
    let (sender, mut far_ends) = tokio::sync::mpsc::channel(UNREAD_FAR_ENDS);
    let network = InMemory { far_ends: sender };
    relayed_connection(&relaying, &network, &mut far_ends, mebibytes << 20).await
}

/// Builds the terminating relay fixture backed by `home`.
///
/// # Panics
///
/// Panics if self-signed test certificates or policy initialization fail.
#[must_use]
pub fn terminated(home: PathBuf) -> Terminated {
    let home = goodfetch_engine::home::Home::new(home);
    let site_key = rcgen::KeyPair::generate().expect("invariant: a key is made");
    let mut site_authority = rcgen::CertificateParams::new(Vec::<String>::new())
        .expect("invariant: no name is an invalid name");
    site_authority.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let authority_key = rcgen::KeyPair::generate().expect("invariant: a key is made");
    let authority_der = site_authority
        .self_signed(&authority_key)
        .expect("invariant: the authority signs itself")
        .der()
        .to_vec();
    let issuer = rcgen::Issuer::from_params(&site_authority, &authority_key);
    let leaf = rcgen::CertificateParams::new(vec!["site-7.example.test".to_owned()])
        .expect("invariant: the name is a name")
        .signed_by(&site_key, &issuer)
        .expect("invariant: the authority signs the leaf")
        .der()
        .to_vec();
    let book = goodfetch_engine::tls::PinBook {
        store: goodfetch_engine::known_certificates::KnownCertificates::of(
            &home,
            None,
            Arc::new(goodfetch_engine::tasks::TaskOwner::root(
                goodfetch_engine::tasks::BlockingPolicy::Inline,
            )),
        ),
        person: "os_user".to_owned(),
        run_id: None,
        audit: Arc::new(goodfetch_engine::audit::AuditLog::of(
            &home,
            None,
            Arc::new(goodfetch_engine::tasks::TaskOwner::root(
                goodfetch_engine::tasks::BlockingPolicy::Inline,
            )),
        )),
        clock: goodfetch_engine::clock::Clock::system(),
    };
    let terminating = terminate::Terminating {
        authority: Arc::new(
            authority::Authority::new(vec!["example.test".to_owned()])
                .expect("invariant: the relay's authority is made"),
        ),
        exceptions: goodfetch_engine::tls::CertificateExceptions::listed(
            &json!({ "example.test": null }),
            book,
            goodfetch_engine::secrets::ExceptionHosts::default(),
        )
        .expect("invariant: the domain is a domain"),
        examiner: Arc::new(
            goodfetch_engine::tls::Trust::default_roots()
                .with_trusted_cas("example.test", vec![authority_der.into()])
                .expect("invariant: the domain is a domain")
                .examiner(goodfetch_engine::clock::Clock::system()),
        ),
        trust: goodfetch_engine::tls::Trust::default_roots(),
        client_certificates: goodfetch_engine::tls::ClientCertificates::default(),
        application_settings: Arc::default(),
        sessions: Arc::default(),
    };
    Terminated {
        relaying: serve::Relaying {
            terminating: Some(Arc::new(terminating)),
            ..relaying()
        },
        certificate: (leaf, site_key.serialize_der()),
    }
}

/// The scenario's site: a BoringSSL server presenting `certificate`, choosing
/// `h2`, which reads to the end; returns the bytes it read.
async fn tls_site(stream: DuplexStream, (certificate, key): &(Vec<u8>, Vec<u8>)) -> usize {
    let mut builder = btls::ssl::SslAcceptor::mozilla_intermediate_v5(btls::ssl::SslMethod::tls())
        .expect("invariant: BoringSSL builds a server");
    builder
        .set_certificate(&btls::x509::X509::from_der(certificate).expect("invariant: DER"))
        .expect("invariant: the certificate is taken");
    builder
        .set_private_key(
            &btls::pkey::PKey::private_key_from_pkcs8(key).expect("invariant: PKCS #8"),
        )
        .expect("invariant: the key is taken");
    builder.set_alpn_select_callback(|_, offered| {
        btls::ssl::select_next_proto(b"\x02h2", offered).ok_or(btls::ssl::AlpnError::NOACK)
    });
    let acceptor = builder.build();
    let ssl = btls::ssl::Ssl::new(acceptor.context()).expect("invariant: a connection is made");
    let mut stream = tokio_btls::SslStream::new(ssl, stream).expect("invariant: a stream is made");
    if std::pin::Pin::new(&mut stream).accept().await.is_err() {
        return 0;
    }
    let mut buffer = vec![0; 16 * 1024];
    let mut read = 0;
    while let Ok(count) = stream.read(&mut buffer).await {
        if count == 0 {
            break;
        }
        read += count;
    }
    read
}

/// One terminated connection through the relay, then one request whose body is
/// `sent` bytes.
async fn terminated_connection(
    fixture: &Terminated,
    network: &InMemory,
    far_ends: &mut tokio::sync::mpsc::Receiver<DuplexStream>,
    sent: usize,
) -> usize {
    let (mut browser, relayed) = tokio::io::duplex(1 << 16);
    let request = format!(
        "CONNECT site-7.example.test:443 HTTP/1.1\r\nHost: site-7.example.test:443\r\nProxy-Authorization: {RELAY_AUTHORIZATION}\r\n\r\n"
    );
    let chunk = vec![0x5a; 16 * 1024];
    let (_, (), read) = tokio::join!(
        serve::serve(relayed, &fixture.relaying, network, &Unobserved),
        async {
            browser
                .write_all(request.as_bytes())
                .await
                .expect("invariant: the relay reads the request");
            let mut established = [0; 39];
            browser
                .read_exact(&mut established)
                .await
                .expect("invariant: the relay opens the tunnel");
            let mut builder = btls::ssl::SslConnector::builder(btls::ssl::SslMethod::tls())
                .expect("invariant: BoringSSL builds a client");
            builder.set_grease_enabled(true);
            builder
                .set_alpn_protos(b"\x02h2\x08http/1.1")
                .expect("invariant: the list is a list");
            builder.set_verify(btls::ssl::SslVerifyMode::NONE);
            let ssl = builder
                .build()
                .configure()
                .and_then(|configuration| configuration.into_ssl("site-7.example.test"))
                .expect("invariant: a connection is made");
            let mut stream =
                tokio_btls::SslStream::new(ssl, browser).expect("invariant: a stream is made");
            std::pin::Pin::new(&mut stream)
                .connect()
                .await
                .expect("invariant: the relay finishes the handshake");
            let head = format!(
                "POST / HTTP/1.1\r\nHost: site-7.example.test\r\nContent-Length: {sent}\r\n\r\n"
            );
            stream
                .write_all(head.as_bytes())
                .await
                .expect("invariant: the connection carries the head");
            let mut left = sent;
            while left > 0 {
                let part = left.min(chunk.len());
                stream
                    .write_all(&chunk[..part])
                    .await
                    .expect("invariant: the connection carries the bytes");
                left -= part;
            }
            let _ = stream.shutdown().await;
        },
        async {
            let far = far_ends
                .recv()
                .await
                .expect("invariant: the relay connects once");
            tls_site(far, &fixture.certificate).await
        }
    );
    read
}

/// Sets up `count` terminated connections through the relay; returns how many
/// opened.
///
/// # Cancel safety
///
/// Dropping the future drops all in-memory streams and cancels all work.
pub async fn relay_terminated_connections(count: usize, fixture: &Terminated) -> usize {
    let (sender, mut far_ends) = tokio::sync::mpsc::channel(UNREAD_FAR_ENDS);
    let network = InMemory { far_ends: sender };
    let mut opened = 0;
    for _ in 0..count {
        terminated_connection(fixture, &network, &mut far_ends, 0).await;
        opened += 1;
    }
    opened
}

/// Forwards `mebibytes` MiB through one terminated connection of the relay;
/// returns the bytes the site read.
///
/// # Cancel safety
///
/// Dropping the future drops all in-memory streams and cancels all work.
pub async fn relay_terminated_tunnel(mebibytes: usize, fixture: &Terminated) -> usize {
    let (sender, mut far_ends) = tokio::sync::mpsc::channel(UNREAD_FAR_ENDS);
    let network = InMemory { far_ends: sender };
    terminated_connection(fixture, &network, &mut far_ends, mebibytes << 20).await
}
