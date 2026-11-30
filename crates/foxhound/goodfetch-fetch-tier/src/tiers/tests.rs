//! The transports of a Run's Sessions' local sources (ADR 0044; finding
//! 565-7, #2369): a source's transport is built once and shared across open
//! Sessions on it, and dropped as soon as the last open Session holding that
//! source closes.
//!
//! Covers: story:4-108

use std::net::Ipv4Addr;
use std::sync::Arc;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::dns::{HostMapping, ResolverConfiguration};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::tls::{CertificateExceptions, Trust};
use goodfetch_protocol::page::SessionId;

use super::SessionTransports;
use crate::transports::{LocalSource, TransportConfig};

/// The Run's transport configuration.
fn config() -> TransportConfig {
    TransportConfig {
        trust: Trust::default_roots(),
        exceptions: CertificateExceptions::default(),
        client_certificates: None,
        proxy: None,
        resolve: HostMapping::default(),
        egress: Policy::new(&["*"], &[] as &[&str]).unwrap(),
        clock: Clock::system(),
        resolver: ResolverConfiguration::name_servers([]).into(),
        local: None,
        delays: goodfetch_engine::happy_eyeballs::Delays::default(),
    }
}

/// The source of a Session holding `127.0.0.<last>`.
fn source(last: u8) -> LocalSource {
    LocalSource {
        ipv4: Some(Ipv4Addr::new(127, 0, 0, last)),
        ..LocalSource::default()
    }
}

fn session(id: &str) -> SessionId {
    SessionId(id.to_owned())
}

fn kept_count(sessions: &SessionTransports) -> usize {
    sessions.built.lock().transports.len()
}

/// After the last Session holding a local source closes, the tier holds no
/// transport for that source, and a later Session given the same source
/// builds a new one.
#[test]
fn after_the_last_session_for_a_local_source_closes_its_transport_is_dropped_and_rebuilt() {
    let sessions = SessionTransports::new(config(), None, None);
    let local = source(2);

    let first = sessions.of(&session("s1"), &local).unwrap().0;
    let same_session = sessions.of(&session("s1"), &local).unwrap().0;
    assert!(Arc::ptr_eq(&first, &same_session));
    assert_eq!(kept_count(&sessions), 1);

    sessions.forget(&session("s1"));
    assert_eq!(kept_count(&sessions), 0);

    let rebuilt = sessions.of(&session("s2"), &local).unwrap().0;
    assert!(!Arc::ptr_eq(&first, &rebuilt));
    assert_eq!(kept_count(&sessions), 1);
}

/// A source still held by an open Session keeps its transport when another
/// Session on the same source closes, and drops it once the last open
/// Session closes.
#[test]
fn a_local_source_keeps_its_transport_while_another_open_session_holds_it() {
    let sessions = SessionTransports::new(config(), None, None);
    let local = source(3);

    let first = sessions.of(&session("s1"), &local).unwrap().0;
    let second = sessions.of(&session("s2"), &local).unwrap().0;
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(kept_count(&sessions), 1);

    sessions.forget(&session("s1"));
    let third = sessions.of(&session("s3"), &local).unwrap().0;
    assert!(Arc::ptr_eq(&first, &third));
    assert_eq!(kept_count(&sessions), 1);

    sessions.forget(&session("s2"));
    assert_eq!(kept_count(&sessions), 1);

    sessions.forget(&session("s3"));
    assert_eq!(kept_count(&sessions), 0);

    let fresh = sessions.of(&session("s4"), &local).unwrap().0;
    assert!(!Arc::ptr_eq(&first, &fresh));
}

fn raw_header(raw: &str, name: &str) -> Option<String> {
    raw.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name)
            .then(|| value.trim().to_owned())
    })
}

/// Builds a minimal [`super::HttpTier`] against loopback with a browser
/// transport identity for Session-level locale/header tests.
fn loopback_browser_run_tier(
    resolved: &goodfetch_engine::settings::Resolved,
) -> (super::HttpTier, crate::driver::FetchBounds) {
    use goodfetch_engine::browser_cache::BuildPlatform;
    use goodfetch_page::document_request::DocumentRequest;

    use super::{HttpTier, Jars};
    use crate::chain::Following;
    use crate::driver::{FetchBounds, Transport};
    use crate::redundant::Redundant;
    use crate::transports::{Reqwest, TransportIdentity};

    let bounds = FetchBounds::of(resolved);
    let mut cfg = config();
    cfg.egress = Policy::new(&["*"], &[] as &[&str])
        .unwrap()
        .with_private_ranges(&["127.0.0.1"])
        .unwrap();
    let doc = DocumentRequest::of_build("141.0.7390.54-linux64", BuildPlatform::LinuxX64).unwrap();
    let presents = Some(TransportIdentity::Browser(doc));
    let reqwest = Reqwest::new(cfg.clone())
        .unwrap()
        .presenting(presents.clone());
    let addresses = reqwest.address_check();
    let bridge_upstream = reqwest.bridge_upstream();
    let base: Arc<dyn Transport> = Arc::new(reqwest);
    let run_tier = HttpTier {
        transport: Arc::clone(&base),
        uncached: Arc::clone(&base),
        site_transport: base,
        backend: None,
        egress: cfg.egress.clone(),
        addresses,
        bridge_upstream,
        bounds: bounds.clone(),
        redundant: Arc::new(Redundant::owned(
            resolved,
            goodfetch_engine::sync::StateOwner::new(|| {}),
        )),
        following: Following::of(resolved),
        sessions: Arc::new(SessionTransports::new(cfg, presents, None)),
        jars: Arc::new(Jars::new(Clock::system())),
        proxies: None,
        session_proxy: None,
        caching: None,
        jar: None,
        warc: None,
    };
    (run_tier, bounds)
}

/// Two Sessions of one Run bound through [`HttpTier::of_session`] with
/// different `browser.locale` values each send their own `Accept-Language`
/// over the wire (whether holding a Session-specific local address or sharing
/// the Run's transport, and keeping per-Session cookies), while preserving
/// the Run's browser `User-Agent` (ADR 0021; issue 2533).
///
/// Covers: story:5-121, setting:browser.locale
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test builds a test runtime for a local loopback HTTP fixture"
)]
#[expect(
    clippy::disallowed_types,
    reason = "loopback test fixture listener inspecting wire headers (ADR 0060)"
)]
#[tokio::test]
async fn two_sessions_of_one_run_with_different_locales_present_their_own_accept_language() {
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_protocol::catalog::Product;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use url::Url;

    use crate::driver::{Hop, fetch};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let (run_tier, bounds) = loopback_browser_run_tier(&resolved);

    let french_id = session("s-fr");
    let german_id = session("s-de");
    let french = run_tier
        .of_session(&french_id, None, Some(&source(1)), Some("fr-FR"))
        .unwrap()
        .keeping_cookies_of(&french_id);
    let german = run_tier
        .of_session(&german_id, None, None, Some("de-DE"))
        .unwrap()
        .keeping_cookies_of(&german_id);

    let url = Url::parse(&format!("http://{addr}/page")).unwrap();
    let hop = Hop::get(url);
    let clock = Clock::system();
    let server = async {
        let mut captured = Vec::new();
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0_u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            let raw = String::from_utf8_lossy(&buf[..n]).into_owned();
            captured.push(raw);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
        }
        captured
    };
    let client = async {
        let fr_res = fetch(french.transport.as_ref(), &hop, &bounds, &clock).await;
        assert!(fr_res.is_ok(), "{fr_res:?}");
        let de_res = fetch(german.transport.as_ref(), &hop, &bounds, &clock).await;
        assert!(de_res.is_ok(), "{de_res:?}");
    };
    let (raw_requests, ()) = tokio::join!(server, client);
    assert_eq!(
        raw_header(&raw_requests[0], "accept-language").as_deref(),
        Some("fr-FR")
    );
    assert_eq!(
        raw_header(&raw_requests[1], "accept-language").as_deref(),
        Some("de-DE")
    );
    assert_eq!(
        raw_header(&raw_requests[0], "user-agent"),
        raw_header(&raw_requests[1], "user-agent"),
    );
    assert!(
        raw_header(&raw_requests[0], "user-agent")
            .as_deref()
            .is_some_and(|ua| ua.contains("Chrome/141."))
    );
}

/// `BrowserChain` tracks the post-redirect method and body for `final_hop`
/// (302 turns POST into bodiless GET; 307 keeps POST and body; refresh turns
/// into bodiless GET) and keeps staged hops out of `redirects()` until
/// committed on admission or `Duplicate` (ADR 0118, ADR 0120; issue 1604).
///
/// Covers: story:5-124, story:5-125
#[test]
fn browser_chain_tracks_post_redirect_method_body_and_commits_hops_only_on_admission() {
    use bytes::Bytes;
    use goodfetch_protocol::foxhound::frontier::HttpMethod;
    use url::Url;

    use crate::chain::Redirected;
    use crate::gate::BrowserChain;

    let chain = BrowserChain::default();
    let post = HttpMethod::parse("POST").unwrap();
    let body = Bytes::from_static(b"q=1");

    // 1. POST -> 302 -> GET drops body and updates final_hop method to GET.
    chain.start("https://site.test/start", &post, Some(body.clone()));
    chain.stage_hop(
        Redirected {
            from: Url::parse("https://site.test/start").unwrap(),
            to: Url::parse("https://site.test/target").unwrap(),
            method: http::Method::POST,
            body: Some(body.clone()),
        },
        http::Method::GET,
        None,
    );
    // Staged hop is not visible in `redirects()` until admitted/committed.
    assert!(chain.redirects().is_empty());
    let pending = chain.take_pending().expect("staged hop present");
    chain.commit_pending(pending);
    assert_eq!(chain.redirects().len(), 1);
    let final_302 = chain
        .final_hop("req-1", "https://site.test/target")
        .expect("valid URL");
    assert_eq!(final_302.method.as_str(), "GET");
    assert_eq!(final_302.body, None);

    // 2. Discarding a staged hop (e.g., OutOfScope / RobotsTxt / Retry-After)
    // leaves `redirects()` unchanged and preserves the prior method/body.
    chain.stage_hop(
        Redirected {
            from: Url::parse("https://site.test/target").unwrap(),
            to: Url::parse("https://other.test/blocked").unwrap(),
            method: http::Method::GET,
            body: None,
        },
        http::Method::GET,
        None,
    );
    drop(chain.take_pending());
    assert_eq!(chain.redirects().len(), 1);

    // 3. POST -> 307 -> POST preserves method and body in `final_hop`.
    chain.start("https://site.test/start", &post, Some(body.clone()));
    chain.stage_hop(
        Redirected {
            from: Url::parse("https://site.test/start").unwrap(),
            to: Url::parse("https://site.test/kept").unwrap(),
            method: http::Method::POST,
            body: Some(body.clone()),
        },
        http::Method::POST,
        Some(body.clone()),
    );
    let pending = chain.take_pending().expect("staged 307 hop");
    chain.commit_pending(pending);
    let final_307 = chain
        .final_hop("req-2", "https://site.test/kept")
        .expect("valid URL");
    assert_eq!(final_307.method.as_str(), "POST");
    assert_eq!(final_307.body, Some(body));

    // 4. Refresh stub transitions to bodiless GET upon admission.
    chain.stage_refresh(
        Url::parse("https://site.test/kept").unwrap(),
        Url::parse("https://site.test/refreshed").unwrap(),
    );
    let pending = chain.take_pending().expect("staged refresh hop");
    chain.commit_pending(pending);
    let final_refresh = chain
        .final_hop("req-2", "https://site.test/refreshed")
        .expect("valid URL");
    assert_eq!(final_refresh.method.as_str(), "GET");
    assert_eq!(final_refresh.body, None);
}

/// Sends one JSON-RPC request line on `writer` and asserts a `result` reply on `lines`.
async fn send_rpc(
    writer: &mut goodfetch_engine::transport::ConnectionWriter,
    lines: &mut tokio::io::Lines<
        tokio::io::BufReader<goodfetch_engine::transport::ConnectionReader>,
    >,
    msg: &serde_json::Value,
) {
    use tokio::io::AsyncWriteExt as _;

    let mut bytes = serde_json::to_vec(msg).unwrap();
    bytes.push(b'\n');
    writer.write_all(&bytes).await.unwrap();
    writer.flush().await.unwrap();
    let line = lines.next_line().await.unwrap().unwrap();
    let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert!(reply.get("result").is_some(), "{reply}");
}

/// A live in-memory engine Run whose [`RunParts`] can be passed to public
/// interfaces that take `&RunIdentity` or `&RunTrace`, and cleanly shut down
/// via [`LiveRun::finish`].
struct LiveRun {
    parts: goodfetch_engine::runs::RunParts,
    _env: goodfetch_test_support::TestEnv,
    writer: goodfetch_engine::transport::ConnectionWriter,
    lines: tokio::io::Lines<tokio::io::BufReader<goodfetch_engine::transport::ConnectionReader>>,
    server: tokio::task::JoinHandle<()>,
}

static CAPTURE_RUN: goodfetch_protocol::catalog::Operation =
    goodfetch_protocol::catalog::Operation {
        name: "test.capture_run",
        description: "Test-only run capture",
        class: goodfetch_protocol::catalog::OperationClass::Read,
        kind: goodfetch_protocol::catalog::OperationKind::RoundTrip,
        reach: goodfetch_protocol::catalog::Reach::AllSurfaces,
        params: goodfetch_protocol::catalog::schema_of::<serde_json::Value>,
        result: goodfetch_protocol::catalog::schema_of::<serde_json::Value>,
        events: &[],
        cancellable: true,
        input: None,
        bound: None,
        stability: goodfetch_protocol::catalog::Stability::Experimental,
        deprecated: None,
        arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
    };

impl LiveRun {
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture runs an in-memory engine task on the test runtime"
    )]
    #[expect(
        clippy::disallowed_types,
        reason = "test fixture captures RunParts once across a oneshot channel"
    )]
    async fn start() -> Self {
        use goodfetch_engine::entropy::Entropy;
        use goodfetch_engine::home::{Home, RunStateLocation};
        use goodfetch_engine::politeness::PolitenessOptions;
        use goodfetch_engine::run_state::RunStateOptions;
        use goodfetch_engine::secrets::Keychain;
        use goodfetch_engine::tasks::BlockingPolicy;
        use goodfetch_engine::transport::{self, Network};
        use goodfetch_engine::{
            CallContext, CallError, Channel, Composition, Contribution, Dependencies, Engine,
            Handler, Identity,
        };
        use goodfetch_protocol::catalog::Product;
        use goodfetch_protocol::connection::ProductVersion;
        use goodfetch_protocol::run::RunId;
        use serde_json::{Value, json};
        use tokio::io::AsyncBufReadExt as _;

        let env = goodfetch_test_support::TestEnv::new();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let slot = Arc::new(std::sync::Mutex::new(Some(tx)));
        let capture = Contribution::new("test").with_handler(Handler::new(
            &CAPTURE_RUN,
            move |_: Value, context: CallContext| {
                let slot = Arc::clone(&slot);
                async move {
                    let parts = context
                        .runs()
                        .live(RunId::parse("test-run").unwrap())
                        .await
                        .expect("live run");
                    if let Some(tx) = slot.lock().unwrap().take() {
                        let _ = tx.send(parts);
                    }
                    Ok::<Value, CallError>(json!({ "ok": true }))
                }
            },
        ));
        let engine = Engine::new(
            Identity {
                product: Product::Foxhound,
                product_version: ProductVersion::parse("1.4.0").unwrap(),
                channel: Channel::CratesIo,
            },
            &Composition::default()
                .with(goodfetch_engine::contribution())
                .with(capture),
        )
        .unwrap();
        let dependencies = Dependencies {
            environment: std::collections::BTreeMap::new(),
            keychain: Keychain::absent(),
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
                .run_attached(Network::InMemory(network), dependencies)
                .await
                .unwrap();
        });

        let (reader, mut writer) = dialer.connect().await.unwrap().split();
        let mut lines = tokio::io::BufReader::new(reader).lines();
        for msg in [
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "hello",
                "params": {
                    "protocol_version": "0.1", "surface": "rust",
                    "needs": "foxhound", "product_version": "1.4.0",
                },
            }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "run.start", "params": { "run_id": "test-run" } }),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "test.capture_run", "params": {} }),
        ] {
            send_rpc(&mut writer, &mut lines, &msg).await;
        }
        Self {
            parts: rx.await.unwrap(),
            _env: env,
            writer,
            lines,
            server,
        }
    }

    async fn finish(mut self) {
        // Drop our clones of RunParts before finishing so the run's actors can
        // drain and exit once `run.finish` completes.
        drop(self.parts);
        send_rpc(
            &mut self.writer,
            &mut self.lines,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "run.finish",
                "params": { "run_id": "test-run" },
            }),
        )
        .await;
        drop(self.writer);
        drop(self.lines);
        self.server.await.unwrap();
    }
}

/// [`HttpTier::robots_txt`] treats a `3xx` lacking a valid `Location` header
/// (such as a bare `302`, an unparsable `Location`, or a `304`) as
/// `Unreachable("answered <status>")`, rather than misreporting 0 redirects as
/// hitting the 5-redirect limit; only a `3xx` with a valid `Location` still
/// redirecting after 5 hops becomes `Unavailable`.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test builds a test runtime for a local loopback HTTP fixture"
)]
#[expect(
    clippy::disallowed_types,
    reason = "loopback test fixture listener serving synthetic 3xx responses (ADR 0060)"
)]
#[tokio::test]
async fn robots_txt_distinguishes_redirect_limit_from_3xx_without_valid_location() {
    use goodfetch_engine::robots_txt::{Answer, Fetched};
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_protocol::catalog::Product;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;
    use url::Url;

    let live = LiveRun::start().await;
    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let (run_tier, _) = loopback_browser_run_tier(&resolved);

    let responses: &[(&str, &str)] = &[
        (
            "302 without Location",
            "HTTP/1.1 302 Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ),
        (
            "304 Not Modified",
            "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n",
        ),
        (
            "302 with unparsable Location",
            "HTTP/1.1 302 Found\r\nLocation: http://[::1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ),
    ];

    for (label, raw_response) in responses {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let raw_response = *raw_response;
        let server = async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0_u8; 4096];
            let _ = stream.read(&mut buf).await.unwrap();
            stream.write_all(raw_response.as_bytes()).await.unwrap();
        };
        let location = Url::parse(&format!("http://{addr}/robots.txt")).unwrap();
        let ((), answer) =
            tokio::join!(server, run_tier.robots_txt(&live.parts.identity, &location));
        let expected_status = if raw_response.contains("304") {
            304
        } else {
            302
        };
        assert_eq!(
            answer,
            Answer::Unreachable(format!("answered {expected_status}")),
            "case: {label}"
        );
    }

    // Positive control: 6 redirects with a valid Location hit the 5-redirect
    // limit and read as Unavailable.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = async move {
        for hop in 1..=6 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0_u8; 4096];
            let _ = stream.read(&mut buf).await.unwrap();
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: /robots/{hop}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        }
    };
    let location = Url::parse(&format!("http://{addr}/robots.txt")).unwrap();
    let ((), answer) = tokio::join!(server, run_tier.robots_txt(&live.parts.identity, &location));
    assert_eq!(
        answer.fetched(),
        Fetched::Unavailable("still redirecting after the 5-redirect limit".to_owned())
    );

    live.finish().await;
}

/// [`super::release_options`] reads `crawl.browser.page_reuse`,
/// `crawl.browser.spare_page`, and `crawl.browser.spare_page_idle` from a live
/// Run's resolved settings with their catalog types (ADR 0143).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives LiveRun's in-memory engine"
)]
#[tokio::test]
async fn release_options_reads_crawl_browser_settings_from_resolved_run() {
    use std::time::Duration;

    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_page::page_value::{ReleaseOptions, SparePageMode};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::settings::SettingsLayer;
    use serde_json::json;

    let default_run = LiveRun::start().await;
    assert_eq!(
        super::release_options(&default_run.parts.identity, true),
        ReleaseOptions {
            reuse: true,
            healthy: true,
            spare_page: SparePageMode::Live,
            idle_timeout: Some(Duration::from_secs(30)),
        }
    );
    default_run.finish().await;

    let cleared_map = json!({
        "crawl": {
            "browser": {
                "page_reuse": false,
                "spare_page": "blank",
                "spare_page_idle": null,
            }
        }
    });
    let cleared = resolve(
        &Layers {
            run: Values::read(
                SettingsLayer::Run,
                cleared_map.as_object().unwrap(),
                Product::Foxhound,
            )
            .unwrap(),
            ..Layers::default()
        },
        Product::Foxhound,
        Product::Foxhound,
    )
    .unwrap();
    assert_eq!(
        super::release_options_from_resolved(&cleared, false),
        ReleaseOptions {
            reuse: false,
            healthy: false,
            spare_page: SparePageMode::Blank,
            idle_timeout: None,
        }
    );

    let custom_idle_map = json!({
        "crawl": {
            "browser": {
                "spare_page_idle": 5_000,
            }
        }
    });
    let custom_idle = resolve(
        &Layers {
            run: Values::read(
                SettingsLayer::Run,
                custom_idle_map.as_object().unwrap(),
                Product::Foxhound,
            )
            .unwrap(),
            ..Layers::default()
        },
        Product::Foxhound,
        Product::Foxhound,
    )
    .unwrap();
    assert_eq!(
        super::release_options_from_resolved(&custom_idle, true),
        ReleaseOptions {
            reuse: true,
            healthy: true,
            spare_page: SparePageMode::Live,
            idle_timeout: Some(Duration::from_secs(5)),
        }
    );
}
