//! The page crate's benchmark scenarios (ADR 0071), shared by its Callgrind
//! and DHAT targets. The guard's check-and-arm round trip as the engine
//! does it, a fixed number of times: installs the kept guard bundle once via
//! `Runtime.evaluate`, then each round trip invokes the 37-byte check stub on
//! that kept handle with its argument (the crate's own modules compiled in
//! here), sends it over a real CDP connection to a browser end in the same
//! process, which answers the install with a handle and every check command
//! with a ready target, and reads the answer as the guard reads it. Only the
//! browser's own work is left out. And the interception's
//! per-request pipeline: a browser end in the same process pauses a fixed
//! list of requests, and each is read as the pipeline reads it, matched
//! against a page's routes, none of which answers it, judged by steps 3 to
//! 7 under a domain policy of a hundred entries (the pipeline's `steps`,
//! compiled in here) and sent on, or failed when refused, with the
//! browser's answer read. And the egress relay's connections (spec #564):
//! a browser end and the network beyond the relay are in-memory streams,
//! each connection's head read, its credentials checked, its host and
//! address judged and its tunnel opened, then bytes forwarded through one
//! tunnel. And its terminating mode (ADR 0124): a BoringSSL browser and site
//! of the scenario's own, each connection's ClientHello read and mirrored
//! upstream, the site's chain decided under the Run's exception, and the
//! browser's handshake finished with the relay's leaf, then bytes forwarded
//! through one terminated connection. Inputs are literals, the
//! certificates made in each benchmark's setup; no network, no sleep, no
//! work whose amount depends on timing.

#[path = "../src/egress_relay/answers.rs"]
#[expect(
    dead_code,
    reason = "the scenario's relay answers its client, never gives credentials of its own"
)]
mod answers;
#[path = "../src/egress_relay/application_settings.rs"]
#[expect(
    dead_code,
    reason = "the scenario's relay sends a payload, never captures or reads one"
)]
mod application_settings;
#[path = "../src/egress_relay/authority.rs"]
#[expect(
    dead_code,
    reason = "the scenario reads the authority's leaves, never its domains"
)]
mod authority;
#[path = "../src/guard/check.rs"]
#[expect(
    dead_code,
    reason = "the scenario reads only a ready target's answer, never a waiting one's details"
)]
mod check;
#[path = "../src/egress_relay/client_hello.rs"]
#[expect(
    dead_code,
    reason = "the scenario's relay reads ClientHellos off streams, never parses one from bytes"
)]
mod client_hello;
#[path = "../src/egress_relay/cookies.rs"]
mod cookies;
#[path = "../src/egress_relay/deadlines.rs"]
#[expect(
    unreachable_pub,
    reason = "the crate's interface is its own library's; a bench target includes the file privately"
)]
mod deadlines;
#[path = "../src/egress_relay/head.rs"]
mod head;
#[path = "../src/egress_relay/message.rs"]
mod message;
#[path = "../src/cdp/requests.rs"]
#[expect(
    dead_code,
    reason = "the scenario reads its Referer as the browser named it, never the headers by name"
)]
mod requests;
#[path = "../src/egress_relay/serve.rs"]
#[expect(
    dead_code,
    reason = "the scenario's relay goes direct, so its upstream proxies' answers are never read"
)]
pub(crate) mod serve;
#[path = "../src/interception/steps.rs"]
#[expect(
    dead_code,
    reason = "no route of the scenario answers, so no override is merged"
)]
pub(crate) mod steps;
#[path = "../src/egress_relay/terminate.rs"]
#[expect(
    dead_code,
    reason = "the scenario's relay terminates, so it never asks whether a tunnel's ClientHello can be mirrored whole"
)]
pub(crate) mod terminate;
#[path = "../src/cdp/driver/world.rs"]
#[expect(
    dead_code,
    reason = "the scenario uses evaluate_handle and call_handle_typed as the guard does, never call, call_typed, or call_handle_no_args_typed"
)]
mod world;

use std::sync::Arc;
use std::time::Duration;

use goodfetch_cdp::generated::{fetch, network};
use goodfetch_cdp::{Connection, Framer};
use goodfetch_clean_up_rules::matching::Choices;
use goodfetch_clean_up_rules::never_block::NeverBlock;
use goodfetch_clean_up_rules::rules::FilterLists;
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::egress::{Policy, RequestKind};
use goodfetch_engine::net_error::NetError;
use goodfetch_page::url_pattern::UrlPattern;
use goodfetch_test_support::runtime;
use requests::{ContinueRequest, Fulfill, Header, PausedId, RequestHeaders, kind_of};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream};

/// How long the guard's check may wait in the page.
const SLICE: Duration = Duration::from_secs(1);

/// Locator resolution helpers bundled with the guard's scripts.
const RESOLVE_JS: &str = include_str!("../src/locator/resolve.js");

/// The disarm, which says where the gesture landed.
const DISARM: &str = include_str!("../src/guard/disarm.js");

/// The fill of an input whose value a person picks rather than types.
const SET_VALUE: &str = include_str!("../src/guard/set_value.js");

/// Short invocation stub called on the kept guard bundle handle (`objectId`).
const CALL_CHECK: &str = "function(arg){return this.check(arg)}";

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

/// `count` check-and-arm round trips; returns how many found the target
/// ready.
pub(crate) fn check_and_arm(count: usize) -> usize {
    runtime().block_on(async {
        let (client, end) = tokio::io::duplex(1 << 16);
        let (reader, writer) = tokio::io::split(client);
        let (connection, driver) = Connection::new(reader, writer, CountedWork::default(), None);
        let (_, ready, ()) = tokio::join!(
            driver.run(),
            async {
                let guard_bundle = format!(
                    "(() => {{\n\
                     {RESOLVE_JS}\n\
                     {check}\n\
                     {DISARM}\n\
                     {SET_VALUE}\n\
                     return {{\n\
                       check(arg) {{ return check(arg, resolveLocator); }},\n\
                       disarm() {{ return disarm(); }},\n\
                       setValue(value) {{ return setValue(value); }},\n\
                       settled() {{}},\n\
                     }};\n\
                     }})()",
                    check = check::CHECK,
                );
                let install = world::evaluate_handle(&guard_bundle, 1);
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
                        CALL_CHECK,
                        check::argument(
                            check::Target::Locator("#target", &[]),
                            "pointer",
                            SLICE,
                            false,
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
    })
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

/// The `index`th request the browser end pauses, as a page's requests
/// mix: of every ten, one document to a host the policy does not list,
/// two of the site's documents, a tracker script and an ad image the
/// embedded Filter lists block, and the site's own scripts, style sheets
/// and images, which go on.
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
/// after each, pauses the next of `count` requests, as a page's requests
/// come while the engine answers the earlier ones, until the client closes
/// its end.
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

/// The domain policy of the interception scenario: a hundred hosts
/// allowed.
fn policy() -> Policy {
    let allowed: Vec<String> = (0..100)
        .map(|entry| format!("site-{entry}.example.test"))
        .collect();
    Policy::new(&allowed, &[] as &[&str]).expect("invariant: every entry is a host")
}

/// Sends `command` and reads the browser end's answer.
async fn sent<C: goodfetch_cdp::Command>(connection: &Connection, command: &C) {
    connection
        .send(None, command, Duration::from_secs(30))
        .await
        .expect("invariant: the browser end answers every command");
}

/// The interception scenario's step 4, its setup, outside the measured
/// work: the embedded Filter lists loaded once and every list on, as by
/// default, with nothing in `browser.block_resources`.
pub(crate) fn filter_lists(count: usize) -> (usize, steps::Blocking) {
    let lists = FilterLists::embedded().expect("invariant: the embedded Filter lists load");
    let blocking = steps::Blocking {
        never_block: Arc::new(NeverBlock::new()),
        lists: Some(Arc::new(lists)),
        choices: Choices {
            ads: true,
            trackers: true,
            annoyances: true,
            ..Choices::default()
        },
        work: CountedWork::default(),
    };
    (count, blocking)
}

/// `count` paused requests through the pipeline under `blocking`'s step
/// 4; returns how many it sent on.
pub(crate) fn intercept(count: usize, blocking: &steps::Blocking) -> usize {
    let routes: Vec<UrlPattern> = ROUTES
        .iter()
        .map(|glob| UrlPattern::glob(glob).expect("invariant: the globs read"))
        .collect();
    let policy = policy();
    runtime().block_on(async {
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
                    // Taken out of the event, as the pipeline's paused
                    // request takes it.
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
                        kind: kind_of(paused.resource_type, true),
                        source_url: source,
                        egress: RequestKind::Page,
                    };
                    match steps::send_on(
                        &request,
                        &policy,
                        blocking,
                        steps::Additions::default(),
                        false,
                    ) {
                        Ok(steps::Sent::Continue(command)) => {
                            sent(&connection, &command.into_params()).await;
                            sent_on += 1;
                        }
                        Ok(steps::Sent::StandIn(stand_in)) => {
                            sent(&connection, &stand_in.into_params()).await;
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
    })
}

/// The relay scenarios' Session credentials, as the browser sends them.
const RELAY_AUTHORIZATION: &str = "Basic Z29vZGZldGNoOnNlc3Npb24tc2VjcmV0";

/// The public address every site of the relay scenarios resolves to.
const SITE_ADDRESS: std::net::IpAddr =
    std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 31, 196, 7));

/// The most far ends of connections a relay scenario leaves unread: each
/// reads the one connection it opens before it opens the next.
const UNREAD_FAR_ENDS: usize = 4;

/// The network beyond the relay: every name resolves to [`SITE_ADDRESS`],
/// an address to itself, and
/// each connection's far end goes to the scenario, which reads it.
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

/// The relaying of the scenarios: a domain policy of a hundred entries, as
/// the interception scenario's, and no upstream proxy.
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
        connect_deadline: Duration::from_secs(10),
    }
}

/// One browser connection through the relay: its authenticated `CONNECT`,
/// then `sent` bytes through the tunnel once it opened, which the far end
/// reads to the end; returns the bytes the far end read.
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

/// `count` connections set up through the relay, each closed once its
/// tunnel opened; returns how many opened.
pub(crate) fn relay_connections(count: usize) -> usize {
    let relaying = relaying();
    runtime().block_on(async {
        let (sender, mut far_ends) = tokio::sync::mpsc::channel(UNREAD_FAR_ENDS);
        let network = InMemory { far_ends: sender };
        let mut opened = 0;
        for _ in 0..count {
            relayed_connection(&relaying, &network, &mut far_ends, 0).await;
            opened += 1;
        }
        opened
    })
}

/// `mebibytes` MiB forwarded through one tunnel of the relay; returns the
/// bytes the far end read.
pub(crate) fn relay_tunnel(mebibytes: usize) -> usize {
    let relaying = relaying();
    runtime().block_on(async {
        let (sender, mut far_ends) = tokio::sync::mpsc::channel(UNREAD_FAR_ENDS);
        let network = InMemory { far_ends: sender };
        relayed_connection(&relaying, &network, &mut far_ends, mebibytes << 20).await
    })
}

/// What the terminating scenarios set up outside their measure: the
/// relay's state, terminating `site-7.example.test` under trust on first
/// use with the site's authority trusted for it, and the site's
/// certificate and key in PKCS #8.
pub(crate) struct Terminated {
    relaying: serve::Relaying,
    certificate: (Vec<u8>, Vec<u8>),
    _env: goodfetch_test_support::TestEnv,
}

/// The terminating scenarios' setup.
pub(crate) fn terminated() -> Terminated {
    use std::sync::Arc;

    let env = goodfetch_test_support::TestEnv::new();
    let home = goodfetch_engine::home::Home::new(env.home().to_path_buf());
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
        _env: env,
    }
}

/// The scenario's site: a BoringSSL server presenting `certificate`,
/// choosing `h2`, which reads to the end; returns the bytes it read.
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

/// One terminated connection: the browser's authenticated `CONNECT`, its
/// TLS handshake through the relay, then one request whose body is `sent`
/// bytes, its head read by the relay as a host an exception lists has its
/// heads read (ADR 0042), which the site reads to the end; returns the
/// bytes the site read.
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

/// `count` terminated connections set up through the relay, each its
/// ClientHello mirrored and its upstream handshake decided; returns how
/// many opened.
pub(crate) fn relay_terminated_connections(count: usize, fixture: &Terminated) -> usize {
    runtime().block_on(async {
        let (sender, mut far_ends) = tokio::sync::mpsc::channel(UNREAD_FAR_ENDS);
        let network = InMemory { far_ends: sender };
        let mut opened = 0;
        for _ in 0..count {
            terminated_connection(fixture, &network, &mut far_ends, 0).await;
            opened += 1;
        }
        opened
    })
}

/// `mebibytes` MiB forwarded through one terminated connection; returns
/// the bytes the site read.
pub(crate) fn relay_terminated_tunnel(mebibytes: usize, fixture: &Terminated) -> usize {
    runtime().block_on(async {
        let (sender, mut far_ends) = tokio::sync::mpsc::channel(UNREAD_FAR_ENDS);
        let network = InMemory { far_ends: sender };
        terminated_connection(fixture, &network, &mut far_ends, mebibytes << 20).await
    })
}
