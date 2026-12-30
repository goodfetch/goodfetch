//! The transports of a Run's Sessions' local sources (ADR 0044; finding
//! 565-7, #2369): a source's transport is built once and shared across open
//! Sessions on it, and dropped as soon as the last open Session holding that
//! source closes.
//!
//! Covers: `story:4-108`

use std::net::Ipv4Addr;
use std::sync::Arc;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::dns::{HostMapping, ResolverConfiguration};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::tls::{CertificateExceptions, Trust};
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::response_cache::CacheMode;

use super::http_tier::SessionTransports;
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
    sessions.kept_count()
}

/// After the last Session holding a local source closes, the tier holds no
/// transport for that source, and a later Session given the same source
/// builds a new one.
#[test]
fn after_the_last_session_for_a_local_source_closes_its_transport_is_dropped_and_rebuilt() {
    let sessions = SessionTransports::owned(
        config(),
        None,
        None,
        None,
        None,
        goodfetch_engine::sync::StateOwner::new(|| {}),
    );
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
    let sessions = SessionTransports::owned(
        config(),
        None,
        None,
        None,
        None,
        goodfetch_engine::sync::StateOwner::new(|| {}),
    );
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
pub(in crate::tiers) fn loopback_browser_run_tier(
    resolved: &goodfetch_engine::settings::Resolved,
) -> (super::HttpTier, crate::driver::FetchBounds) {
    use goodfetch_engine::browser_cache::BuildPlatform;
    use goodfetch_page::document_request::DocumentRequest;

    use super::HttpTier;
    use crate::transports::TransportIdentity;

    let mut cfg = config();
    cfg.egress = Policy::new(&["*"], &[] as &[&str])
        .unwrap()
        .with_private_ranges(&["127.0.0.1"])
        .unwrap();
    let doc = DocumentRequest::of_build("141.0.7390.54-linux64", BuildPlatform::LinuxX64).unwrap();
    let presents = Some(TransportIdentity::Browser(doc));
    HttpTier::with_config(resolved, cfg, presents)
}

/// Two Sessions of one Run bound through [`HttpTier::of_session`] with
/// different `browser.locale` values each send their own `Accept-Language`
/// over the wire (whether holding a Session-specific local address or sharing
/// the Run's transport, and keeping per-Session cookies), while preserving
/// the Run's browser `User-Agent` (ADR 0021; issue 2533).
///
/// Covers: `story:5-121`, `setting:browser.locale`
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

    use crate::driver::Hop;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let (run_tier, _bounds) = loopback_browser_run_tier(&resolved);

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
        let fr_res = french.fetch_hop(&hop, &clock).await;
        assert!(fr_res.is_ok(), "{fr_res:?}");
        let de_res = german.fetch_hop(&hop, &clock).await;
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
/// Covers: `story:5-124`, `story:5-125`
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
            status: 302,
            refresh: false,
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
            status: 302,
            refresh: false,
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
            status: 307,
            refresh: false,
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
        200,
    );
    let pending = chain.take_pending().expect("staged refresh hop");
    chain.commit_pending(pending);
    let redirects = chain.redirects();
    assert_eq!(redirects.len(), 2);
    assert_eq!(redirects[0].status, 307);
    assert!(!redirects[0].refresh);
    assert_eq!(redirects[1].status, 200);
    assert!(redirects[1].refresh);
    let final_refresh = chain
        .final_hop("req-2", "https://site.test/refreshed")
        .expect("valid URL");
    assert_eq!(final_refresh.method.as_str(), "GET");
    assert_eq!(final_refresh.body, None);
}

/// Sends one JSON-RPC request line on `writer`, skips any notifications, and
/// returns the decoded JSON reply.
async fn send_rpc_raw(
    writer: &mut goodfetch_engine::transport::ConnectionWriter,
    lines: &mut tokio::io::Lines<
        tokio::io::BufReader<goodfetch_engine::transport::ConnectionReader>,
    >,
    msg: &serde_json::Value,
) -> serde_json::Value {
    use tokio::io::AsyncWriteExt as _;

    let mut bytes = serde_json::to_vec(msg).unwrap();
    bytes.push(b'\n');
    writer.write_all(&bytes).await.unwrap();
    writer.flush().await.unwrap();
    loop {
        let line = lines.next_line().await.unwrap().unwrap();
        let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
        if reply.get("id").is_none() {
            continue;
        }
        return reply;
    }
}

/// Sends one JSON-RPC request line on `writer`, skips any notifications, and
/// returns the `result` payload on `lines`.
async fn call_rpc_result(
    writer: &mut goodfetch_engine::transport::ConnectionWriter,
    lines: &mut tokio::io::Lines<
        tokio::io::BufReader<goodfetch_engine::transport::ConnectionReader>,
    >,
    msg: &serde_json::Value,
) -> serde_json::Value {
    let reply = send_rpc_raw(writer, lines, msg).await;
    assert!(reply.get("result").is_some(), "{reply}");
    reply["result"].clone()
}

/// Sends one JSON-RPC request line on `writer` and asserts a `result` reply on `lines`.
async fn send_rpc(
    writer: &mut goodfetch_engine::transport::ConnectionWriter,
    lines: &mut tokio::io::Lines<
        tokio::io::BufReader<goodfetch_engine::transport::ConnectionReader>,
    >,
    msg: &serde_json::Value,
) {
    let _ = call_rpc_result(writer, lines, msg).await;
}

/// A live in-memory engine Run whose [`RunParts`] can be passed to public
/// interfaces that take `&RunIdentity` or `&RunTrace`, and cleanly shut down
/// via [`LiveRun::finish`].
pub(in crate::tiers) struct LiveRun {
    parts: goodfetch_engine::runs::RunParts,
    pub(in crate::tiers) browser: Arc<goodfetch_page::BrowserRun>,
    engine: goodfetch_engine::EngineContext,
    context: goodfetch_engine::CallContext,
    second_copies: goodfetch_engine::admission::SecondCopies,
    env: goodfetch_test_support::TestEnv,
    writer: goodfetch_engine::transport::ConnectionWriter,
    lines: tokio::io::Lines<tokio::io::BufReader<goodfetch_engine::transport::ConnectionReader>>,
    next_id: u64,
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

#[expect(
    clippy::disallowed_types,
    reason = "test fixture captures RunParts once across a oneshot channel"
)]
type CapturedRunSlot = Arc<
    std::sync::Mutex<
        Option<
            tokio::sync::oneshot::Sender<(
                goodfetch_engine::runs::RunParts,
                goodfetch_engine::EngineContext,
                goodfetch_engine::CallContext,
                goodfetch_engine::admission::SecondCopies,
            )>,
        >,
    >,
>;

struct TestNoBlocks;

impl goodfetch_page::blocks::BlockClassifier for TestNoBlocks {
    fn classify(
        &self,
        _response: &goodfetch_protocol::page::PageResponse,
        _party: goodfetch_page::blocks::Party,
        _markup: &str,
    ) -> Option<goodfetch_page::blocks::Block> {
        None
    }
}

fn build_live_engine(
    slot: CapturedRunSlot,
    tiers: Option<super::FetchTiers>,
) -> goodfetch_engine::Engine {
    use goodfetch_engine::{
        CallContext, CallError, Channel, Composition, Contribution, Engine, Handler, Identity,
    };
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use serde_json::{Value, json};

    let capture = Contribution::new("test").with_handler(Handler::new(
        &CAPTURE_RUN,
        move |params: Value, context: CallContext| {
            let slot = Arc::clone(&slot);
            async move {
                let captured = capture_run_parts(&context, params.get("settings")).await;
                if let Some(tx) = slot.lock().unwrap().take() {
                    let _ = tx.send(captured);
                }
                Ok::<Value, CallError>(json!({ "ok": true }))
            }
        },
    ));
    let mut composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_frontier::contribution());
    if let Some(tiers) = tiers {
        composition = composition.with(goodfetch_page::contribution_with(
            (Vec::new(), goodfetch_page::Launcher::Executable),
            tiers,
            Arc::new(TestNoBlocks),
        ));
    }
    Engine::new(
        Identity {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
            channel: Channel::CratesIo,
        },
        &composition.with(capture),
    )
    .unwrap()
}

#[expect(
    clippy::disallowed_methods,
    reason = "test fixture uses deterministic Entropy::seeded (ADR 0059)"
)]
fn test_live_dependencies(
    env: &goodfetch_test_support::TestEnv,
    environment: std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>,
    clock: Clock,
) -> goodfetch_engine::Dependencies {
    goodfetch_engine::Dependencies {
        environment,
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: goodfetch_engine::home::Home::new(env.home().to_path_buf()),
        clock,
        entropy: goodfetch_engine::entropy::Entropy::seeded(1),
        blocking: goodfetch_engine::tasks::BlockingPolicy::Inline,
        run_state_location: goodfetch_engine::home::RunStateLocation::PerMajor,
        run_state: goodfetch_engine::run_state::RunStateOptions::default(),
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
    }
}

impl LiveRun {
    pub(in crate::tiers) async fn start() -> Self {
        Self::start_with_options(
            None,
            None,
            std::collections::BTreeMap::new(),
            None,
            None,
            Clock::system(),
        )
        .await
    }

    async fn start_with_tiers(tiers: super::FetchTiers) -> Self {
        Self::start_with_options(
            None,
            None,
            std::collections::BTreeMap::new(),
            None,
            Some(tiers),
            Clock::system(),
        )
        .await
    }

    pub(in crate::tiers) async fn start_with(crawl_settings: Option<serde_json::Value>) -> Self {
        Self::start_with_options(
            crawl_settings,
            None,
            std::collections::BTreeMap::new(),
            None,
            None,
            Clock::system(),
        )
        .await
    }

    pub(in crate::tiers) async fn start_with_env_and_policy(
        crawl_settings: Option<serde_json::Value>,
        environment: std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>,
        operator_policy: Option<&str>,
    ) -> Self {
        Self::start_with_options(
            crawl_settings,
            None,
            environment,
            operator_policy,
            None,
            Clock::system(),
        )
        .await
    }

    async fn start_with_clock_and_env(
        crawl_settings: Option<serde_json::Value>,
        environment: std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>,
        clock: Clock,
    ) -> Self {
        Self::start_with_options(crawl_settings, None, environment, None, None, clock).await
    }

    async fn start_with_recording(recording: serde_json::Value) -> Self {
        Self::start_with_options(
            None,
            Some(recording),
            std::collections::BTreeMap::new(),
            None,
            None,
            Clock::system(),
        )
        .await
    }

    async fn call_rpc(&mut self, method: &str, params: serde_json::Value) -> serde_json::Value {
        let id = self.next_id;
        self.next_id += 1;
        call_rpc_result(
            &mut self.writer,
            &mut self.lines,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            }),
        )
        .await
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture runs an in-memory engine task on the test runtime and writes its temporary operator policy"
    )]
    #[expect(
        clippy::disallowed_types,
        reason = "test fixture captures RunParts once across a oneshot channel"
    )]
    async fn start_with_options(
        crawl_settings: Option<serde_json::Value>,
        recording: Option<serde_json::Value>,
        environment: std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>,
        operator_policy: Option<&str>,
        tiers: Option<super::FetchTiers>,
        clock: Clock,
    ) -> Self {
        use goodfetch_engine::transport::{self, Network};
        use serde_json::json;
        use tokio::io::AsyncBufReadExt as _;

        let env = goodfetch_test_support::TestEnv::new();
        if let Some(policy) = operator_policy {
            let path = env
                .home()
                .join("1")
                .join(goodfetch_protocol::home::OPERATOR_POLICY_FILE);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, policy).unwrap();
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let slot = Arc::new(std::sync::Mutex::new(Some(tx)));
        let engine = build_live_engine(slot, tiers);
        let dependencies = test_live_dependencies(&env, environment, clock);
        let (network, dialer) = transport::in_memory();
        let server = tokio::spawn(async move {
            engine
                .run_attached(Network::InMemory(network), dependencies)
                .await
                .unwrap();
        });

        let (reader, mut writer) = dialer.connect().await.unwrap().split();
        let mut lines = tokio::io::BufReader::new(reader).lines();
        send_rpc(
            &mut writer,
            &mut lines,
            &json!({
                "jsonrpc": "2.0", "id": 1, "method": "hello",
                "params": {
                    "protocol_version": "0.1", "surface": "rust",
                    "needs": "foxhound", "product_version": "1.4.0",
                },
            }),
        )
        .await;
        if let Some(settings) = crawl_settings {
            send_rpc(
                &mut writer,
                &mut lines,
                &json!({ "jsonrpc": "2.0", "id": 3, "method": "test.capture_run", "params": { "settings": settings } }),
            )
            .await;
        } else {
            let mut run_params = json!({ "run_id": "test-run" });
            if let Some(recording) = recording {
                run_params["recording"] = recording;
            }
            send_rpc(
                &mut writer,
                &mut lines,
                &json!({ "jsonrpc": "2.0", "id": 2, "method": "run.start", "params": run_params }),
            )
            .await;
            send_rpc(
                &mut writer,
                &mut lines,
                &json!({ "jsonrpc": "2.0", "id": 3, "method": "test.capture_run", "params": {} }),
            )
            .await;
        }
        let (parts, engine, context, second_copies) = rx.await.unwrap();
        let browser = goodfetch_page::BrowserRun::of(&parts, &engine);
        Self {
            parts,
            browser,
            engine,
            context,
            second_copies,
            env,
            writer,
            lines,
            next_id: 10,
            server,
        }
    }

    pub(in crate::tiers) async fn http_tier(
        &self,
        transport: Arc<dyn crate::driver::Transport>,
    ) -> crate::tiers::HttpTier {
        let settings = self.browser.identity.settings().unwrap().resolved();
        crate::tiers::HttpTier::build(
            None,
            Some(&transport),
            &self.browser,
            &self.context,
            settings,
            None,
        )
        .await
        .expect("test HttpTier builds")
    }

    pub(in crate::tiers) async fn finish(mut self) {
        // Drop our clones of RunParts before finishing so the run's actors can
        // drain and exit once `run.finish` completes.
        drop(self.browser);
        drop(self.parts);
        drop(self.context);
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

async fn capture_run_parts(
    context: &goodfetch_engine::CallContext,
    crawl_settings: Option<&serde_json::Value>,
) -> (
    goodfetch_engine::runs::RunParts,
    goodfetch_engine::EngineContext,
    goodfetch_engine::CallContext,
    goodfetch_engine::admission::SecondCopies,
) {
    let run_id = goodfetch_protocol::run::RunId::parse("test-run").unwrap();
    if let Some(raw_settings) = crawl_settings {
        let map = raw_settings
            .as_object()
            .expect("crawl_settings must be an object");
        let (settings, _) = context
            .engine()
            .settings()
            .open(goodfetch_engine::settings::Opening {
                run: Some(goodfetch_protocol::catalog::Product::Foxhound),
                settings: map.clone(),
                ..goodfetch_engine::settings::Opening::default()
            })
            .await
            .unwrap();
        let _ = context
            .runs()
            .start(goodfetch_engine::runs::Start {
                run_id: Some(run_id.clone()),
                tags: goodfetch_protocol::run::Tags::default(),
                kind: goodfetch_protocol::run::RunKind::Crawl,
                needs: goodfetch_protocol::catalog::Product::Foxhound,
                inputs: std::collections::BTreeMap::new(),
                ended_by: goodfetch_engine::runs::EndedBy::Finish,
                initialize: None,
                policy_version: None,
                weakened: Vec::new(),
                binding: None,
                clean_up_digest: None,
                checkpoint_interval: None,
                timeout: None,
                settings: Some(settings),
                detached: false,
            })
            .await
            .unwrap();
    }
    let parts = context.runs().live(run_id).await.expect("live run");
    let resolved = goodfetch_engine::settings::resolve(
        &goodfetch_engine::settings::Layers::default(),
        goodfetch_protocol::catalog::Product::Foxhound,
        goodfetch_protocol::catalog::Product::Foxhound,
    )
    .unwrap();
    let admission = context
        .runs()
        .open_admission(
            (&parts.state, parts.identity.clock()),
            &parts.entropy,
            &parts.politeness,
            &resolved,
            false,
        )
        .await
        .expect("admission")
        .expect("frontier gate");
    (
        parts,
        context.engine().clone(),
        context.clone(),
        admission.second_copies(),
    )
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

/// Under `strict_replay`, a missing `robots.txt` propagates
/// `Answer::NotRecorded` (`response_not_recorded`) rather than synthesizing
/// HTTP 404 "no rules", while ordinary `replay` keeps ADR 0105's 404 fallback
/// intact (#4868).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives LiveRun's in-memory engine and writes a temporary WARC fixture"
)]
#[tokio::test]
async fn robots_txt_strict_replay_returns_not_recorded_while_ordinary_replay_returns_404() {
    use goodfetch_engine::robots_txt::{Answer, Fetched};
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_protocol::catalog::Product;
    use serde_json::json;
    use url::Url;

    use super::HttpTier;

    let warc_env = goodfetch_test_support::TestEnv::new();
    let warc_path = warc_env.folder().join("empty.warc");
    let body = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\nok";
    let warc = format!(
        "WARC/1.1\r\nWARC-Type: response\r\nWARC-Record-ID: <urn:uuid:1>\r\nWARC-Target-URI: https://example.test/page\r\nWARC-Date: 2026-12-01T00:00:00Z\r\nContent-Type: application/http; msgtype=response\r\nContent-Length: {}\r\n\r\n{body}\r\n\r\n",
        body.len()
    );
    std::fs::write(&warc_path, warc).unwrap();
    let location = Url::parse("https://example.test/robots.txt").unwrap();
    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();

    // 1. Strict replay propagates Answer::NotRecorded -> Fetched::NotRecorded.
    let strict_live = LiveRun::start_with_recording(json!({
        "mode": "strict_replay",
        "path": warc_path.display().to_string(),
    }))
    .await;
    assert!(strict_live.parts.identity.is_strict_replay());
    let strict_tier = HttpTier::build(
        None,
        None,
        &strict_live.browser,
        &strict_live.context,
        &resolved,
        None,
    )
    .await
    .unwrap();
    let strict_answer = strict_tier
        .robots_txt(&strict_live.parts.identity, &location)
        .await;
    assert!(
        matches!(strict_answer, Answer::NotRecorded(_)),
        "expected Answer::NotRecorded under strict_replay, got {strict_answer:?}"
    );
    assert!(matches!(strict_answer.fetched(), Fetched::NotRecorded(_)));
    strict_live.finish().await;

    // 2. Ordinary replay keeps ADR 0105's 404 ("no rules") fallback intact.
    let ordinary_live = LiveRun::start_with_recording(json!({
        "mode": "replay",
        "path": warc_path.display().to_string(),
    }))
    .await;
    assert!(!ordinary_live.parts.identity.is_strict_replay());
    let ordinary_tier = HttpTier::build(
        None,
        None,
        &ordinary_live.browser,
        &ordinary_live.context,
        &resolved,
        None,
    )
    .await
    .unwrap();
    let ordinary_answer = ordinary_tier
        .robots_txt(&ordinary_live.parts.identity, &location)
        .await;
    assert_eq!(
        ordinary_answer,
        Answer::Response {
            status: 404,
            body: Vec::new(),
        }
    );
    ordinary_live.finish().await;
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
        super::served::release_options(&default_run.parts.identity, true),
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
        super::served::release_options_from_resolved(&cleared, false),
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
        super::served::release_options_from_resolved(&custom_idle, true),
        ReleaseOptions {
            reuse: true,
            healthy: true,
            spare_page: SparePageMode::Live,
            idle_timeout: Some(Duration::from_secs(5)),
        }
    );
}

pub(in crate::tiers) fn test_run_hand_over(
    live: &LiveRun,
) -> (
    Arc<crate::gate::RunHandOver>,
    goodfetch_engine::admission::SecondCopies,
) {
    test_run_hand_over_with(live, &goodfetch_engine::settings::Layers::default())
}

fn test_run_hand_over_with(
    live: &LiveRun,
    layers: &goodfetch_engine::settings::Layers,
) -> (
    Arc<crate::gate::RunHandOver>,
    goodfetch_engine::admission::SecondCopies,
) {
    use goodfetch_engine::egress::Policy;
    use goodfetch_engine::settings::resolve;
    use goodfetch_protocol::catalog::Product;

    use crate::gate::{ChainHop, HopAnswer, HopChecks, RunHandOver};
    use crate::site_preferences::RobotsTxtCopies;

    struct AllowHops;
    impl HopChecks for AllowHops {
        fn check(&self, _hop: ChainHop) -> HopAnswer<'_> {
            Box::pin(std::future::ready(Ok(goodfetch_frontier::Hop::Follow)))
        }
        fn rewrite(&self, _hop: ChainHop) -> HopAnswer<'_> {
            Box::pin(std::future::ready(Ok(goodfetch_frontier::Hop::Follow)))
        }
        fn reached(&self, _hop: ChainHop) -> HopAnswer<'_> {
            Box::pin(std::future::ready(Ok(goodfetch_frontier::Hop::Follow)))
        }
    }

    let resolved = resolve(layers, Product::Foxhound, Product::Foxhound).unwrap();
    let of_run = Arc::new(RunHandOver {
        run: Arc::clone(&live.browser),
        keys: goodfetch_frontier::DomainKeys::default(),
        politeness: None,
        crawl_delays: None,
        domain_delay: std::time::Duration::ZERO,
        adaptive_delay: false,
        domain_concurrency: None,
        pace: goodfetch_frontier::Pace::default(),
        site_preferences: crate::site_preferences::SitePreferences::of(&resolved),
        robots_txt: RobotsTxtCopies::of(&live.parts.identity, &live.parts.own_robots_txt),
        egress: Arc::new(Policy::new(&["*"], &[] as &[&str]).unwrap()),
        hops: Arc::new(AllowHops),
        addresses: None,
        following: crate::chain::Following::of(&resolved),
        pending_bytes: crate::PendingBytes::for_run(live.parts.identity.metrics()),
    });
    (of_run, live.second_copies.clone())
}

fn hand_over_with(
    base: &crate::gate::HandOver,
    customize: impl FnOnce(&mut crate::gate::HandOverInputs),
) -> Arc<crate::gate::HandOver> {
    let mut inputs = crate::gate::HandOverInputs::clone(base);
    customize(&mut inputs);
    Arc::new(crate::gate::HandOver::new(inputs))
}

pub(in crate::tiers) fn test_hand_over(
    of_run: &Arc<crate::gate::RunHandOver>,
    second_copies: &goodfetch_engine::admission::SecondCopies,
    crawl_request: &str,
    lease_epoch: u64,
    lease: Arc<dyn goodfetch_engine::lease::LeaseCheck>,
) -> Arc<crate::gate::HandOver> {
    use crate::content_types::ContentTypes;
    use crate::gate::{FetchAdmission, HandOver, HandOverInputs, ReservedSend};
    use crate::untouched::{UntouchedDemand, UntouchedReaders};

    let work = of_run.run.identity.metrics().counted_work();
    Arc::new(HandOver::new(HandOverInputs {
        of_run: Arc::clone(of_run),
        crawl_request: crawl_request.to_owned(),
        lease_epoch,
        domain_key: "shop.test".to_owned(),
        second_copies: second_copies.clone(),
        lease,
        fetch_admission: FetchAdmission::default(),
        reserved_send: ReservedSend::default(),
        page_check: None,
        extractor: None,
        encoding: None,
        content_types: ContentTypes::default(),
        handle_statuses: of_run.following.handled.clone(),
        untouched: Arc::new(UntouchedReaders::of(UntouchedDemand::default(), work)),
        kept_config: None,
        warc: None,
        site_files: None,
        conditional_revisit: None,
        label_settings: goodfetch_engine::settings::Values::default(),
        attempt_bytes: of_run.pending_bytes.attempt(),
    }))
}

/// Proof for #2288:
/// - An attempt whose browser page (and popup) recorded entries in `pages.browser`
///   leaves 0 entries when its guard drops (normally, on panic, or on abrupt Run stop);
/// - A late reader callback arriving after drop inserts nothing.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test builds a test runtime for the in-memory FetchTiers leak proof"
)]
#[tokio::test]
async fn attempt_guard_drop_and_popups_leave_no_browser_table_entries() {
    use goodfetch_engine::lease::{LeaseCheck, LeaseEnded};
    use goodfetch_page::page_value::{DocumentReader as _, ReadDocument};
    use goodfetch_protocol::page::PageId;

    use super::{FetchTiers, reading};

    #[derive(Debug)]
    struct LiveLease;
    impl LeaseCheck for LiveLease {
        fn check(&self) -> Result<(), LeaseEnded> {
            Ok(())
        }
        fn withheld(&self, _ended: LeaseEnded, _method: &str) -> goodfetch_engine::CallError {
            unreachable!()
        }
    }

    let live = LiveRun::start().await;
    let (of_run, second_copies) = test_run_hand_over(&live);
    let hand_over = test_hand_over(&of_run, &second_copies, "req-1", 1, Arc::new(LiveLease));
    let tiers = FetchTiers::new();
    let guard = tiers.attempt_pages(Arc::clone(&hand_over));
    let reader = reading::BrowserReader::new(Arc::clone(&tiers.served), Arc::clone(&hand_over));
    let headers = vec![("content-type".to_owned(), "text/html".to_owned())];
    for (page, req, own) in [
        ("page-own", "req-own", true),
        ("page-popup", "req-popup", false),
    ] {
        let _ = reader.read(
            &ReadDocument {
                page_id: &PageId(page.to_owned()),
                request_id: req,
                url: "https://shop.test/own",
                status: 200,
                headers: &headers,
                own,
            },
            Some(b"<html></html>"),
        );
    }
    assert_eq!(tiers.table_counts().browser, 2);

    drop(guard);
    assert!(
        tiers.table_counts().is_empty(),
        "dropping the attempt guard must clear every table entry, got {:?}",
        tiers.table_counts()
    );

    let _ = reader.read(
        &ReadDocument {
            page_id: &PageId("page-late".to_owned()),
            request_id: "req-late",
            url: "https://shop.test/late",
            status: 200,
            headers: &headers,
            own: false,
        },
        Some(b"<html></html>"),
    );
    assert!(tiers.table_counts().is_empty());

    let panic_guard = tiers.attempt_pages(Arc::clone(&hand_over));
    let _ = reader.read(
        &ReadDocument {
            page_id: &PageId("page-panic".to_owned()),
            request_id: "req-panic",
            url: "https://shop.test/panic",
            status: 200,
            headers: &headers,
            own: true,
        },
        Some(b"<html></html>"),
    );
    assert_eq!(tiers.table_counts().browser, 1);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _held = panic_guard;
        panic!("simulated attempt panic while page is served");
    }));
    assert!(panicked.is_err());
    assert!(
        tiers.table_counts().is_empty(),
        "a panicking attempt must leave zero table entries, got {:?}",
        tiers.table_counts()
    );

    // Proof for #3244: a panic while an attempt holds pending body bytes on
    // its AttemptPages guard returns the Run's pending bytes to 0 on unwind.
    let bytes_hand_over = test_hand_over(
        &of_run,
        &second_copies,
        "req-bytes",
        1,
        Arc::clone(&hand_over.lease),
    );
    let bytes_guard = tiers.attempt_pages(Arc::clone(&bytes_hand_over));
    let held_body = bytes_hand_over.attempt_bytes.hold(4_096);
    assert_eq!(of_run.pending_bytes.read(), 4_096);
    assert_eq!(of_run.pending_bytes.peak(), 4_096);
    let panicked_bytes = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _held_pages = bytes_guard;
        let _held_body = held_body;
        panic!("simulated attempt panic while holding pending body bytes");
    }));
    assert!(panicked_bytes.is_err());
    assert_eq!(
        of_run.pending_bytes.read(),
        0,
        "a panicking attempt must return its pending bytes to 0"
    );
    assert_eq!(of_run.pending_bytes.peak(), 4_096);

    live.finish().await;
}

#[derive(Debug)]
struct ToggleLease {
    released: crate::sync::Mutex<bool>,
}

impl goodfetch_engine::lease::LeaseCheck for ToggleLease {
    fn check(&self) -> Result<(), goodfetch_engine::lease::LeaseEnded> {
        if *self.released.lock() {
            Err(goodfetch_engine::lease::LeaseEnded::Released)
        } else {
            Ok(())
        }
    }

    fn withheld(
        &self,
        _ended: goodfetch_engine::lease::LeaseEnded,
        method: &str,
    ) -> goodfetch_engine::CallError {
        goodfetch_engine::CallError::new(
            &goodfetch_protocol::foxhound::crawl::ATTEMPT_ENDED,
            format!("withheld {method}"),
            &serde_json::json!({}),
        )
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test builds a test runtime for the in-memory FetchTiers attempt-matching test"
)]
#[tokio::test]
async fn page_opening_matches_exact_attempt_and_program_page_is_ungated() {
    use goodfetch_engine::lease::LeaseCheck;
    use goodfetch_page::page_value::{HandlerPages, PageOpening};
    use goodfetch_protocol::foxhound::crawl::ATTEMPT_ENDED;
    use goodfetch_protocol::page::{PageAttempt, SessionId};

    use super::FetchTiers;

    let live = LiveRun::start().await;
    let run_id = live.browser.identity.id().clone();
    let session_id = SessionId("s-1".to_owned());
    let (of_run, second_copies) = test_run_hand_over(&live);
    let lease_a = Arc::new(ToggleLease {
        released: crate::sync::Mutex::new(false),
    });
    let lease_b = Arc::new(ToggleLease {
        released: crate::sync::Mutex::new(false),
    });
    let ho_a = test_hand_over(
        &of_run,
        &second_copies,
        "req-a",
        1,
        Arc::clone(&lease_a) as Arc<dyn LeaseCheck>,
    );
    let ho_b = test_hand_over(
        &of_run,
        &second_copies,
        "req-b",
        2,
        Arc::clone(&lease_b) as Arc<dyn LeaseCheck>,
    );

    let tiers = FetchTiers::new();
    let guard_a = tiers.attempt_pages(Arc::clone(&ho_a));
    let guard_b = tiers.attempt_pages(Arc::clone(&ho_b));

    assert!(
        tiers
            .reader(&run_id, &session_id, PageOpening::Program)
            .is_none()
    );
    assert!(
        tiers
            .observer(&run_id, &session_id, PageOpening::Program)
            .is_none()
    );
    assert!(
        tiers
            .session_settings(&run_id, &session_id, PageOpening::Program)
            .is_empty()
    );

    let (attempt_a, attempt_b) = (ho_a.attempt(), ho_b.attempt());
    let looked_a = tiers
        .served
        .lookup_attempt(&run_id, &attempt_a, false)
        .expect("live attempt A resolves");
    let looked_b = tiers
        .served
        .lookup_attempt(&run_id, &attempt_b, false)
        .expect("live attempt B resolves");
    assert_eq!(
        (
            looked_a.crawl_request.as_str(),
            looked_b.crawl_request.as_str()
        ),
        ("req-a", "req-b")
    );
    assert!(
        tiers
            .reader(&run_id, &session_id, PageOpening::Handler(&attempt_a))
            .is_some()
    );
    *lease_a.released.lock() = true;
    assert!(looked_a.lease.check().is_err());
    assert!(looked_b.lease.check().is_ok());

    let stale = PageAttempt {
        crawl_request_id: "req-a".to_owned(),
        lease_epoch: 99,
    };
    assert!(
        tiers
            .served
            .lookup_attempt(&run_id, &stale, false)
            .is_none()
    );
    assert!(
        tiers
            .reader(&run_id, &session_id, PageOpening::Handler(&stale))
            .is_none()
    );
    let stale_lease = crate::gate::EndedLease::new(&stale);
    let ended = stale_lease.check().expect_err("stale lease must fail");
    assert_eq!(
        stale_lease.withheld(ended, "session.new_page").code(),
        ATTEMPT_ENDED.name
    );

    drop(guard_a);
    drop(guard_b);
    assert!(tiers.table_counts().is_empty());

    live.finish().await;
}

/// Proof for #3246 (ADR 0138): an attempt gives its HTTP admission back once
/// each hop's fetch finishes, BEFORE its document's markup read waits for the
/// CPU pool (including refresh-stub detection), and takes a fresh HTTP
/// admission again before sending a follow-up refresh hop.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test builds a test runtime for the in-memory fetch chain proof"
)]
#[tokio::test]
async fn http_admission_is_given_back_before_analysis_and_reacquired_on_refresh_hop() {
    use goodfetch_counted_work::CountedWork;
    use goodfetch_engine::governor::RunGovernor;
    use goodfetch_engine::lease::{LeaseCheck, LeaseEnded};
    use goodfetch_protocol::governor::WorkKind;

    use crate::chain::{Following, HopRead, Reading, ReadingRuntime, follow_reading};
    use crate::driver::{FetchFailure, Fetched, Hop};
    use crate::gate::{ChainGate, FetchAdmission};
    use crate::headers::Headers;
    use crate::refresh::{self, Refresh};

    #[derive(Debug)]
    struct AlwaysLiveLease;
    impl LeaseCheck for AlwaysLiveLease {
        fn check(&self) -> Result<(), LeaseEnded> {
            Ok(())
        }
        fn withheld(&self, _ended: LeaseEnded, _method: &str) -> goodfetch_engine::CallError {
            unreachable!("lease never ends in this test")
        }
        fn permit_wait(&self, _url: &str) -> goodfetch_engine::lease::PermitWait {
            goodfetch_engine::lease::PermitWait::none()
        }
    }

    struct CheckingReading {
        governor: RunGovernor,
        work: CountedWork,
        usage_during_read: crate::sync::Mutex<Vec<u32>>,
    }

    impl Reading for CheckingReading {
        type Read = ();
        type Decoded = Fetched;

        fn decode(&self, fetched: Fetched) -> Fetched {
            fetched
        }

        fn on_pool(&self, _: &Fetched) -> bool {
            true
        }

        fn read(&self, fetched: Fetched, follows: &dyn Fn(&Refresh) -> bool) -> HopRead<()> {
            self.usage_during_read
                .lock()
                .push(self.governor.share().usage(WorkKind::Http).0);
            match refresh::in_markup(&fetched.url, &fetched.body, &self.work) {
                Some(refresh) if follows(&refresh) => HopRead::Refresh(refresh),
                Some(_) | None => HopRead::Document(()),
            }
        }

        fn work(&self) -> &CountedWork {
            &self.work
        }
    }

    let live = LiveRun::start().await;
    let layers = goodfetch_engine::settings::Layers {
        run: goodfetch_engine::settings::Values::read(
            goodfetch_protocol::settings::SettingsLayer::Run,
            serde_json::json!({
                "site_preferences": {
                    "respect_robots_txt": false,
                    "respect_use_signals": false,
                }
            })
            .as_object()
            .unwrap(),
            goodfetch_protocol::catalog::Product::Foxhound,
        )
        .unwrap(),
        ..goodfetch_engine::settings::Layers::default()
    };
    let (of_run, second_copies) = test_run_hand_over_with(&live, &layers);
    let governor = live.browser.governor.clone();

    let permit = governor
        .share()
        .try_admit(WorkKind::Http)
        .expect("governor admits initial HTTP permit");
    assert_eq!(governor.share().usage(WorkKind::Http).0, 1);

    let hand_over = hand_over_with(
        &test_hand_over(
            &of_run,
            &second_copies,
            "req-refresh",
            1,
            Arc::new(AlwaysLiveLease),
        ),
        |inputs| inputs.fetch_admission = FetchAdmission::holding(permit),
    );

    let gate = ChainGate {
        hand_over: Arc::clone(&hand_over),
    };
    let reading = Arc::new(CheckingReading {
        governor: governor.clone(),
        work: CountedWork::default(),
        usage_during_read: crate::sync::Mutex::new(Vec::new()),
    });
    let following = Following {
        max: 5,
        refresh: true,
        refresh_max_delay: Some(std::time::Duration::from_secs(5)),
        handled: std::collections::BTreeSet::new(),
        retry_after_max: None,
        conditional_revisit: false,
    };
    let first = Hop::get(url::Url::parse("https://shop.test/stub").unwrap());
    let usage_during_fetch = Arc::new(crate::sync::Mutex::new(Vec::new()));
    let usage_fetch_ref = Arc::clone(&usage_during_fetch);
    let governor_ref = governor.clone();
    let clock = live.parts.identity.clock();
    let owner = live.parts.identity.owner();

    let followed = follow_reading(
        first,
        &following,
        &gate,
        ReadingRuntime {
            clock: &clock,
            owner,
            reading: &reading,
        },
        |hop| {
        let usage_fetch_ref = Arc::clone(&usage_fetch_ref);
        let governor_ref = governor_ref.clone();
        async move {
            usage_fetch_ref
                .lock()
                .push(governor_ref.share().usage(WorkKind::Http).0);
            let body = if hop.url.path() == "/stub" {
                r#"<!doctype html><html><head><meta http-equiv="refresh" content="0;url=/final"></head><body>redirecting</body></html>"#
            } else {
                "<!doctype html><html><body><h1>Final</h1></body></html>"
            };
            Ok::<Fetched, FetchFailure>(Fetched {
                url: hop.url,
                status: 200,
                headers: Headers::from_pairs(vec![(
                    "content-type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                )]),
                body: bytes::Bytes::from_static(body.as_bytes()),
                unaccepted: None,
                text: None,
                pass: None,
                certificate_exception: None,
                origin: None,
                observed_at: None,
                forwarded: false,
            })
        }
    })
    .await
    .expect("refresh chain must succeed");

    assert_eq!(followed.fetched.url.path(), "/final");
    assert_eq!(
        *usage_during_fetch.lock(),
        vec![1, 1],
        "HTTP admission must be held during hop 1 fetch AND re-acquired for refresh hop 2 fetch"
    );
    assert_eq!(
        *reading.usage_during_read.lock(),
        vec![0, 0],
        "HTTP admission must be given back BEFORE markup/CPU-pool read on BOTH hop 1 and hop 2"
    );
    assert_eq!(governor.share().usage(WorkKind::Http).0, 0);

    drop(followed);
    assert_eq!(of_run.pending_bytes.read(), 0);
    live.finish().await;
}

/// Out-of-order drops of overlapping [`OwnOpening`] guards (e.g. a cancelled
/// tier-race navigation unwinding after an escalation already entered its own
/// opening) must preserve the newer opening's `own_hand_over`, while LIFO drops
/// restore the enclosing opening's `own_hand_over`.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test builds a test runtime for the in-memory OwnOpening drop-order test"
)]
#[tokio::test]
async fn own_opening_out_of_order_drop_preserves_newer_hand_over() {
    use goodfetch_engine::lease::LeaseCheck;

    use super::{BorrowedAttemptKey, FetchTiers, OwnOpening};

    let live = LiveRun::start().await;
    let run_id = live.browser.identity.id().clone();
    let (of_run, second_copies) = test_run_hand_over(&live);
    let lease: Arc<dyn LeaseCheck> = Arc::new(ToggleLease {
        released: crate::sync::Mutex::new(false),
    });
    let limits =
        goodfetch_engine::response_limits::Limits::of_run(live.browser.identity.settings());
    let base = test_hand_over(&of_run, &second_copies, "req-race", 1, Arc::clone(&lease));
    let first = Arc::new(base.capturing(crate::Capture::under(limits)));
    let second = Arc::new(base.capturing(crate::Capture::under(limits)));

    let tiers = FetchTiers::new();
    let guard = tiers.attempt_pages(Arc::clone(&base));
    let attempt = base.attempt();
    let lookup = BorrowedAttemptKey::from_hand_over(&base);

    // Out-of-order drop: #1 enters, #2 enters, #1 drops first -> #2 stays active.
    let opening_1 = OwnOpening::enter(&tiers.served, lookup, Arc::clone(&first));
    let opening_2 = OwnOpening::enter(&tiers.served, lookup, Arc::clone(&second));
    let active_before = tiers
        .served
        .lookup_attempt(&run_id, &attempt, true)
        .expect("active opening");
    assert!(Arc::ptr_eq(&active_before, &second));

    drop(opening_1);
    let active_after_first_drop = tiers
        .served
        .lookup_attempt(&run_id, &attempt, true)
        .expect("newer opening must survive out-of-order drop of older opening");
    assert!(Arc::ptr_eq(&active_after_first_drop, &second));

    drop(opening_2);
    let restored_base = tiers
        .served
        .lookup_attempt(&run_id, &attempt, true)
        .expect("base hand_over restored once all openings drop");
    assert!(Arc::ptr_eq(&restored_base, &base));

    // Nested LIFO drop: #1 enters, #2 enters, #2 drops first -> #1 restored.
    let outer = OwnOpening::enter(&tiers.served, lookup, Arc::clone(&first));
    let inner = OwnOpening::enter(&tiers.served, lookup, Arc::clone(&second));
    drop(inner);
    let restored_outer = tiers
        .served
        .lookup_attempt(&run_id, &attempt, true)
        .expect("enclosing opening restored on LIFO drop");
    assert!(Arc::ptr_eq(&restored_outer, &first));
    drop(outer);
    assert!(Arc::ptr_eq(
        &tiers
            .served
            .lookup_attempt(&run_id, &attempt, true)
            .unwrap(),
        &base
    ));

    drop(guard);
    assert!(tiers.table_counts().is_empty());
    live.finish().await;
}

/// [`AttemptPages::scoped_hand_over`] applies a temporary [`HandOver`] (such as
/// attaching a browser-sample `Capture`) only while its guard is held and
/// restores the base [`HandOver`] on drop so subsequent tiers never see stale
/// capture state.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test builds a test runtime for the in-memory scoped_hand_over test"
)]
#[tokio::test]
async fn scoped_hand_over_restores_previous_on_drop() {
    use goodfetch_engine::lease::LeaseCheck;

    use super::FetchTiers;

    let live = LiveRun::start().await;
    let run_id = live.browser.identity.id().clone();
    let (of_run, second_copies) = test_run_hand_over(&live);
    let lease: Arc<dyn LeaseCheck> = Arc::new(ToggleLease {
        released: crate::sync::Mutex::new(false),
    });
    let limits =
        goodfetch_engine::response_limits::Limits::of_run(live.browser.identity.settings());
    let base = test_hand_over(&of_run, &second_copies, "req-sample", 1, lease);
    let with_capture = Arc::new(base.capturing(crate::Capture::under(limits)));

    let tiers = FetchTiers::new();
    let guard = tiers.attempt_pages(Arc::clone(&base));
    let attempt = base.attempt();
    assert!(
        tiers
            .served
            .lookup_attempt(&run_id, &attempt, false)
            .unwrap()
            .capture()
            .is_none()
    );

    {
        let _scope = guard.scoped_hand_over(Arc::clone(&with_capture));
        let during = tiers
            .served
            .lookup_attempt(&run_id, &attempt, false)
            .unwrap();
        assert!(during.capture().is_some());
        assert!(Arc::ptr_eq(&during, &with_capture));
    }

    let after = tiers
        .served
        .lookup_attempt(&run_id, &attempt, false)
        .unwrap();
    assert!(after.capture().is_none());
    assert!(Arc::ptr_eq(&after, &base));

    drop(guard);
    assert!(tiers.table_counts().is_empty());
    live.finish().await;
}

mod replayed_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use crate::sync::{AtomicU64, Ordering};

    use bytes::Bytes;
    use goodfetch_counted_work::CountedWork;
    use goodfetch_engine::CallError;
    use goodfetch_engine::deadline::Enclosing;
    use goodfetch_engine::lease::{LeaseCheck, LeaseEnded};
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_frontier::{DomainKeys, Pace};
    use goodfetch_page::BrowserRun;
    use goodfetch_page::page_value::{RemovedFieldsSlot, ServedDocument};
    use goodfetch_page::url_pattern::UrlPattern;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::CALL_CANCELLED;
    use goodfetch_protocol::foxhound::fetch::KeptResponseUrl;
    use goodfetch_protocol::governor::WorkKind;
    use goodfetch_protocol::page::PageId;
    use goodfetch_protocol::page::events::{BODY_UNAVAILABLE, RESPONSE_BODY};
    use goodfetch_protocol::page::route::UrlMatcher;
    use goodfetch_protocol::page::waits::PAGE_WAIT_FOR_RESPONSE;
    use serde_json::json;
    use tokio::sync::Notify;
    use url::Url;

    use super::{LiveRun, loopback_browser_run_tier};
    use crate::chain::Following;
    use crate::content_types::ContentTypes;
    use crate::discovered_api::{Call as ApiCall, Plan, infer};
    use crate::driver::{Body, Hop, Reuse, Sending, Sent, Transport};
    use crate::gate::{
        ChainHop, FetchAdmission, HandOver, HandOverInputs, HopAnswer, HopChecks, ReservedSend,
        RunHandOver,
    };
    use crate::headers::Headers;
    use crate::kept_responses::KeptResponsesConfig;
    use crate::site_preferences::{RobotsTxtCopies, SitePreferences};
    use crate::tiers::{FetchTiers, calls};
    use crate::untouched::{UntouchedDemand, UntouchedReaders};

    struct WholeBody(Option<Bytes>);

    impl Body for WholeBody {
        fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
            let chunk = self.0.take();
            Box::pin(async move { Ok(chunk) })
        }
    }

    #[derive(Debug)]
    struct AlwaysValidLease;

    impl LeaseCheck for AlwaysValidLease {
        fn check(&self) -> Result<(), LeaseEnded> {
            Ok(())
        }

        fn withheld(&self, ended: LeaseEnded, method: &str) -> CallError {
            CallError::new(&CALL_CANCELLED, format!("lease {ended}: `{method}`"), &())
        }

        fn enclosing(&self) -> Option<Enclosing> {
            None
        }
    }

    struct AllowHops;

    impl HopChecks for AllowHops {
        fn check(&self, _hop: ChainHop) -> HopAnswer<'_> {
            Box::pin(async { Ok(goodfetch_frontier::Hop::Follow) })
        }

        fn rewrite(&self, _hop: ChainHop) -> HopAnswer<'_> {
            Box::pin(async { Ok(goodfetch_frontier::Hop::Follow) })
        }

        fn reached(&self, _hop: ChainHop) -> HopAnswer<'_> {
            Box::pin(async { Ok(goodfetch_frontier::Hop::Follow) })
        }
    }

    fn json_response(body: &str) -> Sent {
        let mut headers = Headers::new();
        headers.push("content-type", "application/json");
        Sent {
            status: 200,
            headers,
            body: Box::new(WholeBody(Some(Bytes::from(body.to_owned())))),
            reused: false,
            decoded: true,
            certificate_exception: None,
            custom_tls: false,
            origin: None,
            forwarded: false,
        }
    }

    fn build_test_hand_over(
        live: &LiveRun,
        run: &Arc<BrowserRun>,
        http: &crate::tiers::HttpTier,
        resolved: &goodfetch_engine::settings::Resolved,
        kept_config: KeptResponsesConfig,
    ) -> Arc<HandOver> {
        let of_run = Arc::new(RunHandOver {
            run: Arc::clone(run),
            keys: DomainKeys::of(resolved),
            politeness: None,
            crawl_delays: None,
            domain_delay: Duration::ZERO,
            domain_concurrency: None,
            adaptive_delay: false,
            pace: Pace::of(resolved),
            site_preferences: SitePreferences::of(resolved),
            robots_txt: RobotsTxtCopies::of(&run.identity, &run.own_robots_txt),
            egress: Arc::new(
                goodfetch_engine::egress::Policy::new(&["*"], &[] as &[&str])
                    .unwrap()
                    .with_private_ranges(&["127.0.0.1"])
                    .unwrap(),
            ),
            hops: Arc::new(AllowHops),
            addresses: Some(http.address_check()),
            following: Following::of(resolved),
            pending_bytes: crate::PendingBytes::for_run(run.identity.metrics()),
        });
        let attempt_bytes = of_run.pending_bytes.attempt();
        let permit = run
            .governor
            .share()
            .try_admit(WorkKind::Http)
            .expect("test run admits one HTTP permit");
        Arc::new(HandOver::new(HandOverInputs {
            of_run,
            crawl_request: "req-1".to_owned(),
            domain_key: "127.0.0.1".to_owned(),
            second_copies: live.second_copies.clone(),
            lease: Arc::new(AlwaysValidLease),
            lease_epoch: 1,
            fetch_admission: FetchAdmission::holding(permit),
            reserved_send: ReservedSend::at(None),
            attempt_bytes,
            page_check: None,
            extractor: None,
            encoding: None,
            content_types: ContentTypes::of(&json!(["text/html"])).unwrap(),
            handle_statuses: std::collections::BTreeSet::new(),
            untouched: Arc::new(UntouchedReaders::of(
                UntouchedDemand::default(),
                &CountedWork::default(),
            )),
            kept_config: Some(kept_config),
            warc: None,
            site_files: None,
            conditional_revisit: None,
            label_settings: Values::default(),
        }))
    }

    fn open_discovered_api_page(
        live: &LiveRun,
        transport: Arc<dyn Transport>,
        plan: Plan,
        kept_config: KeptResponsesConfig,
    ) -> (FetchTiers, PageId) {
        let run_map = json!({ "site_preferences.respect_robots_txt": false });
        let run_layer = Values::read(
            goodfetch_protocol::settings::SettingsLayer::Run,
            run_map.as_object().unwrap(),
            Product::Foxhound,
        )
        .unwrap();
        let resolved = resolve(
            &Layers {
                run: run_layer,
                ..Layers::default()
            },
            Product::Foxhound,
            Product::Foxhound,
        )
        .unwrap();
        let (mut http, _) = loopback_browser_run_tier(&resolved);
        http.with_test_transport(Arc::clone(&transport));
        let run = BrowserRun::of(&live.parts, &live.engine);
        let hand_over = build_test_hand_over(live, &run, &http, &resolved, kept_config);
        let page_id = PageId("document-1".to_owned());
        let feed_url = goodfetch_engine::ParsedUrl::parse("http://127.0.0.1/feed").unwrap();
        let document = Arc::new(ServedDocument {
            run,
            url: feed_url.clone(),
            base_url: feed_url,
            html: bytestring::ByteString::from_static("<html></html>"),
            extractor: None,
            tree: None,
            formats: None,
            removed_fields: Arc::new(RemovedFieldsSlot::default()),
        });
        let tiers = FetchTiers::serving(transport);
        tiers
            .served
            .insert_test_discovered_api_page(&page_id, document, http, hand_over);
        tiers.replay_on(&page_id, plan);
        (tiers, page_id)
    }

    struct StallFirstTransport {
        first_started: Arc<Notify>,
        release_first: Arc<Notify>,
        page1_requests: AtomicU64,
    }

    impl Transport for StallFirstTransport {
        fn send<'a>(&'a self, hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
            let url = hop.url.as_str().to_owned();
            Box::pin(async move {
                if url.ends_with("page=1") {
                    if self.page1_requests.fetch_add(1, Ordering::SeqCst) == 0 {
                        self.first_started.notify_one();
                        self.release_first.notified().await;
                    }
                    return Ok(json_response(r#"{"items":["a"]}"#));
                }
                if url.ends_with("page=2") {
                    return Ok(json_response(r#"{"items":["b"]}"#));
                }
                Ok(json_response(r#"{"items":[]}"#))
            })
        }
    }

    /// Dropping `replayed_kept_response` mid-await while `sent` is in flight
    /// must not corrupt `Replay` or abandon remaining pages in the series; the
    /// next `replayed_kept_responses` retries the in-flight call and completes
    /// the whole series.
    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives async cancel-safety regression test"
    )]
    #[tokio::test]
    async fn replayed_kept_response_is_cancel_safe_across_dropped_step() {
        let live = LiveRun::start().await;
        let first_started = Arc::new(Notify::new());
        let release_first = Arc::new(Notify::new());
        let transport = Arc::new(StallFirstTransport {
            first_started: Arc::clone(&first_started),
            release_first: Arc::clone(&release_first),
            page1_requests: AtomicU64::new(0),
        });
        let doc = Url::parse("http://127.0.0.1/feed").unwrap();
        let plan = infer(
            &doc,
            &[
                ApiCall {
                    url: Url::parse("http://127.0.0.1/api/items?page=1").unwrap(),
                    json: json!({ "items": ["a"] }),
                },
                ApiCall {
                    url: Url::parse("http://127.0.0.1/api/items?page=2").unwrap(),
                    json: json!({ "items": ["b"] }),
                },
            ],
        )
        .expect("page-number plan");
        let kept_config = KeptResponsesConfig::compile(
            &[KeptResponseUrl::Glob("**/api/items*".to_owned())],
            1024 * 1024,
        )
        .unwrap();
        let (tiers, page_id) = open_discovered_api_page(
            &live,
            Arc::clone(&transport) as Arc<dyn Transport>,
            plan,
            kept_config,
        );

        let pattern_page2 = UrlPattern::glob("**/api/items?page=2").unwrap();
        {
            let mut waited = Box::pin(tiers.replayed_kept_response(&page_id, &pattern_page2));
            tokio::select! {
                _ = &mut waited => panic!("expected first fetch to remain stalled"),
                () = first_started.notified() => {
                    // Drop `waited` mid-await while `page=1` is in flight.
                }
            }
        }
        release_first.notify_waiters();

        let listed = tiers
            .replayed_kept_responses(&page_id, None)
            .await
            .expect("cancel-safe replay must retry page=1 and continue to page=2");
        let urls: Vec<&str> = listed.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                "http://127.0.0.1/api/items?page=1",
                "http://127.0.0.1/api/items?page=2",
                "http://127.0.0.1/api/items?page=3",
            ]
        );
        assert_eq!(
            transport.page1_requests.load(Ordering::SeqCst),
            2,
            "the dropped page=1 call must be retried rather than skipped"
        );

        live.finish().await;
    }

    struct LargeJsonTransport(String);

    impl Transport for LargeJsonTransport {
        fn send<'a>(&'a self, _hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
            let body = self.0.clone();
            Box::pin(async move { Ok(json_response(&body)) })
        }
    }

    /// When a `wait_for_response` waiter is armed concurrently with
    /// `kept_response` on `discovered_api`, `response.body` must honour
    /// `fetch.kept_responses.max_size` (returning `body_unavailable`) rather
    /// than serving the uncapped `page.bodies` copy.
    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives async max_size precedence regression test"
    )]
    #[tokio::test]
    async fn replayed_concurrent_wait_for_and_kept_response_enforces_max_size() {
        let live = LiveRun::start().await;
        let payload = r#"{"items":["0123456789abcdef0123456789abcdef0123456789abcdef"]}"#;
        assert!(payload.len() > 16);
        let transport: Arc<dyn Transport> = Arc::new(LargeJsonTransport(payload.to_owned()));
        let doc = Url::parse("http://127.0.0.1/feed").unwrap();
        let plan = infer(
            &doc,
            &[ApiCall {
                url: Url::parse("http://127.0.0.1/api/big").unwrap(),
                json: json!({ "items": ["x"] }),
            }],
        )
        .expect("once plan");
        let kept_config =
            KeptResponsesConfig::compile(&[KeptResponseUrl::Glob("**/api/big*".to_owned())], 16)
                .unwrap();
        let (tiers, page_id) = open_discovered_api_page(&live, transport, plan, kept_config);

        // Arm a matching `page.wait_for_response` waiter so `deliver_replayed`
        // stores in both `page.bodies` and `kept` (as `PastMaxSize`).
        let page = tiers.served_page(&page_id).expect("served page open");
        let matcher = UrlMatcher::Glob {
            pattern: "**/api/big*".to_owned(),
        };
        let waiter = calls::replayed::arm(
            &tiers.served,
            &page_id,
            &page,
            (
                PAGE_WAIT_FOR_RESPONSE.name,
                calls::replayed::WaitKind::Exchange,
            ),
            (Some(&matcher), Some(Some(5_000))),
        );
        drop(page);

        let pattern = UrlPattern::glob("**/api/big*").unwrap();
        let response = tiers
            .replayed_kept_response(&page_id, &pattern)
            .await
            .expect("kept_response receives the response");
        let _exchange = waiter.await.expect("waiter answered concurrently");

        let page = tiers.served_page(&page_id).expect("served page open");
        let body_err = calls::body(
            &tiers.served,
            &page_id,
            page,
            RESPONSE_BODY.name,
            &response.request_id,
        )
        .await
        .expect_err("response.body must enforce fetch.kept_responses.max_size");
        assert_eq!(body_err.code(), BODY_UNAVAILABLE.name);
        assert!(
            body_err
                .to_string()
                .contains("fetch.kept_responses.max_size"),
            "error should name fetch.kept_responses.max_size: {body_err}"
        );

        live.finish().await;
    }

    struct ShiftJisJsonTransport;

    impl Transport for ShiftJisJsonTransport {
        fn send<'a>(&'a self, _hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
            Box::pin(async move {
                let mut headers = Headers::new();
                headers.push("content-type", "application/json; charset=sjis");
                Ok(Sent {
                    status: 200,
                    headers,
                    body: Box::new(WholeBody(Some(Bytes::from_static(br#"{"items":["x"]}"#)))),
                    reused: false,
                    decoded: true,
                    certificate_exception: None,
                    custom_tls: false,
                    origin: None,
                    forwarded: false,
                })
            })
        }
    }

    /// `discovered_api` replayed responses (`deliver_replayed`) preserve their
    /// `Content-Type` header for `BodyHandle.encoding` resolution (ADR 0119).
    /// Covers: `story:11-85`
    #[expect(
        clippy::disallowed_methods,
        reason = "tokio::test drives async discovered_api replay encoding test"
    )]
    #[tokio::test]
    async fn replayed_body_handle_resolves_content_type_charset() {
        let live = LiveRun::start().await;
        let transport: Arc<dyn Transport> = Arc::new(ShiftJisJsonTransport);
        let doc = Url::parse("http://127.0.0.1/feed").unwrap();
        let plan = infer(
            &doc,
            &[ApiCall {
                url: Url::parse("http://127.0.0.1/api/sjis").unwrap(),
                json: json!({ "items": ["x"] }),
            }],
        )
        .expect("once plan");
        let kept_config =
            KeptResponsesConfig::compile(&[KeptResponseUrl::Glob("**/api/sjis*".to_owned())], 1024)
                .unwrap();
        let (tiers, page_id) = open_discovered_api_page(&live, transport, plan, kept_config);

        let pattern = UrlPattern::glob("**/api/sjis*").unwrap();
        let response = tiers
            .replayed_kept_response(&page_id, &pattern)
            .await
            .expect("replayed response arrives");
        let page = tiers.served_page(&page_id).expect("served page open");
        let raw_handle = calls::body(
            &tiers.served,
            &page_id,
            page,
            RESPONSE_BODY.name,
            &response.request_id,
        )
        .await
        .expect("replayed response.body succeeds");
        let handle: goodfetch_protocol::page::BodyHandle =
            serde_json::from_str(raw_handle.get()).expect("BodyHandle JSON");
        assert_eq!(handle.encoding, "Shift_JIS");

        live.finish().await;
    }
}

/// Proof for F2 + F3: browser document `record_own_document` entries in
/// `Pages::pending_bytes` are cleaned up on `detach_browser_page` and
/// `AttemptPages::drop` (`table_counts().pending_bytes == 0`), and
/// oversized browser documents never charge past `max_body_size`.
#[test]
fn browser_reader_cleans_pending_bytes_and_enforces_max_body_size() {
    use goodfetch_page::page_value::{DocumentReader as _, ReadDocument};
    use goodfetch_protocol::page::PageId;

    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let live = LiveRun::start().await;
        let tiers = super::FetchTiers::new();
        let (of_run, second_copies) = test_run_hand_over(&live);
        let pending =
            crate::PendingBytes::untracked_with(crate::BudgetScope::AllBodies, Some(2_048), 1_024);

        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = hand_over_with(
            &test_hand_over(
                &of_run,
                &second_copies,
                "req-browser",
                1,
                Arc::clone(&lease),
            ),
            |inputs| inputs.attempt_bytes = pending.try_reserve_attempt(1, false).unwrap(),
        );
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));

        let reader =
            super::reading::BrowserReader::new(Arc::clone(&tiers.served), Arc::clone(&hand_over));
        let page_id = PageId("browser-page-1".to_owned());
        let headers = vec![("content-type".to_owned(), "text/html".to_owned())];
        let doc = ReadDocument {
            page_id: &page_id,
            request_id: "net-1",
            own: true,
            url: "https://shop.test/page",
            status: 200,
            headers: &headers,
        };
        let body = vec![b'a'; 512];
        let _ = reader.read(&doc, Some(&body));
        assert_eq!(tiers.table_counts().pending_bytes, 1);
        assert_eq!(pending.read(), 512);

        // Detaching the browser page must remove its pending_bytes entry immediately.
        tiers.served.detach_browser_page(&page_id);
        assert_eq!(tiers.table_counts().pending_bytes, 0);
        assert_eq!(pending.read(), 0);

        drop(attempt_pages);
        assert!(tiers.table_counts().is_empty());

        // Oversized browser document (> 1024 B slot) never charges past max_body_size,
        // and AttemptPages drop reclaims its pending_bytes table entry.
        let ho_big = hand_over_with(
            &test_hand_over(&of_run, &second_copies, "req-big", 1, lease),
            |inputs| inputs.attempt_bytes = pending.try_reserve_attempt(1, false).unwrap(),
        );
        let guard_big = tiers.attempt_pages(Arc::clone(&ho_big));
        let reader_big =
            super::reading::BrowserReader::new(Arc::clone(&tiers.served), Arc::clone(&ho_big));
        let page_big = PageId("browser-page-big".to_owned());
        let doc_big = ReadDocument {
            page_id: &page_big,
            request_id: "net-2",
            own: true,
            url: "https://shop.test/big",
            status: 200,
            headers: &headers,
        };
        let big_body = vec![b'z'; 3_000];
        let _ = reader_big.read(&doc_big, Some(&big_body));
        assert_eq!(tiers.table_counts().pending_bytes, 1);
        assert!(pending.read() <= 1_024, "must never exceed max_body_size");
        assert!(pending.peak() <= 2_048, "must never exceed budget");
        drop(guard_big);
        assert!(tiers.table_counts().is_empty());
        assert_eq!(pending.read(), 0);

        live.finish().await;
    });
}

#[derive(Debug)]
struct AlwaysLiveLease;

impl goodfetch_engine::lease::LeaseCheck for AlwaysLiveLease {
    fn check(&self) -> Result<(), goodfetch_engine::lease::LeaseEnded> {
        Ok(())
    }
    fn withheld(
        &self,
        _ended: goodfetch_engine::lease::LeaseEnded,
        _method: &str,
    ) -> goodfetch_engine::CallError {
        unreachable!("lease never ends in this test")
    }
    fn permit_wait(&self, _url: &str) -> goodfetch_engine::lease::PermitWait {
        goodfetch_engine::lease::PermitWait::none()
    }
}

struct MetaRefreshReader(goodfetch_counted_work::CountedWork);

impl crate::chain::Reading for MetaRefreshReader {
    type Read = ();
    type Decoded = crate::driver::Fetched;
    fn decode(&self, fetched: crate::driver::Fetched) -> crate::driver::Fetched {
        fetched
    }
    fn on_pool(&self, _: &crate::driver::Fetched) -> bool {
        true
    }
    fn read(
        &self,
        fetched: crate::driver::Fetched,
        follows: &dyn Fn(&crate::refresh::Refresh) -> bool,
    ) -> crate::chain::HopRead<()> {
        match crate::refresh::in_markup(&fetched.url, &fetched.body, &self.0) {
            Some(refresh) if follows(&refresh) => crate::chain::HopRead::Refresh(refresh),
            Some(_) | None => crate::chain::HopRead::Document(()),
        }
    }
    fn work(&self) -> &goodfetch_counted_work::CountedWork {
        &self.0
    }
}

/// Proof for F5(a): under `all_bodies`, a `<meta http-equiv="refresh">`
/// hop keeps its sole reserved slot across the refresh hop and settles it
/// once on `Step::End`, so peak bytes never exceed `max_body_size`.
#[test]
fn all_bodies_refresh_hop_keeps_reservation_until_final_document() {
    use goodfetch_counted_work::CountedWork;

    use crate::chain::{Following, ReadingRuntime, follow_reading};
    use crate::driver::{FetchFailure, Fetched, Hop};
    use crate::gate::ChainGate;
    use crate::headers::Headers;

    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let live = LiveRun::start().await;
        let layers = goodfetch_engine::settings::Layers {
            run: goodfetch_engine::settings::Values::read(
                goodfetch_protocol::settings::SettingsLayer::Run,
                serde_json::json!({
                    "site_preferences": {
                        "respect_robots_txt": false,
                        "respect_use_signals": false,
                    }
                })
                .as_object()
                .unwrap(),
                goodfetch_protocol::catalog::Product::Foxhound,
            )
            .unwrap(),
            ..goodfetch_engine::settings::Layers::default()
        };
        let (of_run, second_copies) = test_run_hand_over_with(&live, &layers);
        let pending =
            crate::PendingBytes::untracked_with(crate::BudgetScope::AllBodies, Some(1_024), 1_024);
        let hand_over = hand_over_with(
            &test_hand_over(
                &of_run,
                &second_copies,
                "req-refresh-ab",
                1,
                Arc::new(AlwaysLiveLease),
            ),
            |inputs| inputs.attempt_bytes = pending.try_reserve_attempt(1, false).unwrap(),
        );
        assert_eq!(pending.read(), 1_024);

        let gate = ChainGate {
            hand_over: Arc::clone(&hand_over),
        };
        let reading = Arc::new(MetaRefreshReader(CountedWork::default()));
        let following = Following {
            max: 5,
            refresh: true,
            refresh_max_delay: Some(std::time::Duration::from_secs(5)),
            handled: std::collections::BTreeSet::new(),
            retry_after_max: None,
            conditional_revisit: false,
        };
        let first = Hop::get(url::Url::parse("https://shop.test/stub").unwrap());
        let followed = follow_reading(
            first,
            &following,
            &gate,
            ReadingRuntime {
                clock: &live.browser.identity.clock(),
                owner: live.browser.identity.owner(),
                reading: &reading,
            },
            |hop| async move {
                let body: &'static [u8] = if hop.url.path() == "/stub" {
                    br#"<html><head><meta http-equiv="refresh" content="0;url=/final"></head></html>"#
                } else {
                    b"<html><body>final page</body></html>"
                };
                Ok::<_, FetchFailure>(Fetched {
                    url: hop.url,
                    status: 200,
                    headers: Headers::from_pairs(vec![(
                        "content-type".to_owned(),
                        "text/html; charset=utf-8".to_owned(),
                    )]),
                    body: bytes::Bytes::from_static(body),
                    unaccepted: None,
                    text: None,
                    pass: None,
                    certificate_exception: None,
                    origin: None,
                    observed_at: None,
                    forwarded: false,
                })
            },
        )
        .await
        .expect("two-hop meta refresh must succeed");

        assert_eq!(followed.redirects.len(), 1);
        assert_eq!(
            pending.read(),
            u64::try_from(followed.fetched.body.len()).unwrap()
        );
        assert_eq!(pending.peak(), 1_024);
        drop(followed);
        assert_eq!(pending.read(), 0);
        live.finish().await;
    });
}

struct OversizedDomPages(String);

impl goodfetch_page::page_value::BrowserPages for OversizedDomPages {
    fn open<'a>(
        &'a self,
        _run_id: &'a goodfetch_protocol::run::RunId,
        _pooled: &'a goodfetch_page::page_value::PooledSession,
        _own: goodfetch_page::page_value::OwnFetch<'a>,
        _context: &'a goodfetch_engine::CallContext,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<
            (
                goodfetch_protocol::page::PageId,
                goodfetch_protocol::page::Navigated,
            ),
            goodfetch_engine::CallError,
        >,
    > {
        unreachable!("not called by browser_signature")
    }
    fn close<'a>(
        &'a self,
        _page_id: &'a goodfetch_protocol::page::PageId,
    ) -> goodfetch_page::page_value::Opening<'a, ()> {
        Box::pin(std::future::ready(()))
    }
    fn document_request<'a>(
        &'a self,
        _run: &'a goodfetch_engine::run_identity::RunIdentity,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<
            Option<goodfetch_page::document_request::DocumentRequest>,
            goodfetch_page::document_request::Unread,
        >,
    > {
        Box::pin(std::future::ready(Ok(None)))
    }
    fn certificate_exception<'a>(
        &'a self,
        _page_id: &'a goodfetch_protocol::page::PageId,
        _host: &'a str,
    ) -> goodfetch_page::page_value::Opening<'a, Option<goodfetch_engine::tls::ExceptionUsed>> {
        Box::pin(std::future::ready(None))
    }
    fn retire<'a>(
        &'a self,
        _run_id: &'a goodfetch_protocol::run::RunId,
        _pooled: &'a goodfetch_protocol::page::SessionId,
        _context: &'a goodfetch_engine::CallContext,
    ) -> goodfetch_page::page_value::Opening<'a, Result<(), goodfetch_engine::CallError>> {
        Box::pin(std::future::ready(Ok(())))
    }
    fn fetch<'a>(
        &'a self,
        _run_id: &'a goodfetch_protocol::run::RunId,
        _pooled: &'a goodfetch_page::page_value::PooledSession,
        _value: goodfetch_page::page_value::PageValue,
        request: &'a goodfetch_page::page_value::EngineFetch,
        _context: &'a goodfetch_engine::CallContext,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<goodfetch_page::page_value::EngineFetched, goodfetch_engine::CallError>,
    > {
        let url = request.url.clone();
        Box::pin(std::future::ready(Ok(
            goodfetch_page::page_value::EngineFetched {
                url,
                status: 200,
                headers: Vec::new(),
                body: goodfetch_page::page_value::FetchedBody::Whole(Vec::new()),
                forwarded: false,
                observation: goodfetch_page::page_value::FetchObservation::Live,
            },
        )))
    }
    fn read<'a>(
        &'a self,
        _page_id: &'a goodfetch_protocol::page::PageId,
        _function: &'static str,
        _argument: serde_json::Value,
        _cosmetic: goodfetch_page::page_value::CosmeticSelectors,
        _operation: &'static str,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<Option<serde_json::Value>, goodfetch_engine::CallError>,
    > {
        let html = self.0.clone();
        Box::pin(std::future::ready(Ok(Some(serde_json::json!({
            "html": html,
            "base": "https://shop.test/big-dom",
        })))))
    }
    fn formats<'a>(
        &'a self,
        _page_id: &'a goodfetch_protocol::page::PageId,
        _request: goodfetch_protocol::page::FormatsRequest,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<goodfetch_protocol::page::PageFormats, goodfetch_engine::CallError>,
    > {
        unreachable!("not called by browser_signature")
    }
    fn served_formats<'a>(
        &'a self,
        _run: &'a goodfetch_page::BrowserRun,
        _request: goodfetch_protocol::page::FormatsRequest,
        _label: Option<crate::BuiltIn>,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Option<Arc<dyn goodfetch_page::page_value::ServedFormatsAhead>>,
    > {
        Box::pin(std::future::ready(None))
    }
    fn prepare_served_formats(&self, _run: &goodfetch_page::BrowserRun) {}
    fn classify(
        &self,
        _response: &goodfetch_protocol::page::PageResponse,
        _markup: &str,
    ) -> Option<goodfetch_page::blocks::Block> {
        None
    }
}

/// Proof for F8: `FetchTiers::browser_signature` enforces
/// `Limits::judge_rendered_document` under `crawl.analysis.budget_scope: all_bodies`,
/// refusing rendered HTML larger than `network.max_body_size` with
/// `response_limit_exceeded` naming `network.max_body_size`, while succeeding
/// under `waiting`.
#[test]
fn browser_signature_enforces_max_body_size_under_all_bodies() {
    use goodfetch_page::page_value::HandlerPages as _;
    use goodfetch_protocol::page::PageId;
    use goodfetch_protocol::response_limits::{NETWORK_MAX_BODY_SIZE, RESPONSE_LIMIT_EXCEEDED};

    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let big_html = format!(
            "<html><body><main>{}</main></body></html>",
            "x".repeat(2_048)
        );
        let tiers = super::FetchTiers::new();
        tiers.opened(Arc::new(OversizedDomPages(big_html)));
        let page_id = PageId("sig-page-1".to_owned());

        let live_all = LiveRun::start_with(Some(serde_json::json!({
            "crawl": {
                "analysis": {
                    "budget_scope": "all_bodies",
                    "max_pending_bytes": 4_096,
                }
            },
            "network": { "max_body_size": 1_024 },
        })))
        .await;
        let refused = tiers
            .browser_signature(
                &live_all.browser.identity,
                &page_id,
                "https://shop.test/big-dom",
                None,
            )
            .await
            .expect_err("all_bodies must refuse oversized DOM before hashing");
        assert_eq!(refused.code(), RESPONSE_LIMIT_EXCEEDED.name);
        assert!(
            refused.message().contains(NETWORK_MAX_BODY_SIZE.name),
            "refusal must name network.max_body_size: {refused}"
        );
        live_all.finish().await;

        let live_wait = LiveRun::start_with(Some(serde_json::json!({
            "crawl": {
                "analysis": {
                    "budget_scope": "waiting",
                    "max_pending_bytes": 4_096,
                }
            },
            "network": { "max_body_size": 1_024 },
        })))
        .await;
        let allowed = tiers
            .browser_signature(
                &live_wait.browser.identity,
                &page_id,
                "https://shop.test/big-dom",
                None,
            )
            .await
            .expect("waiting must allow oversized DOM signature");
        assert!(allowed.is_some());
        live_wait.finish().await;
    });
}

struct RecordingReadPages(Arc<crate::sync::Mutex<Vec<serde_json::Value>>>);

impl goodfetch_page::page_value::BrowserPages for RecordingReadPages {
    fn open<'a>(
        &'a self,
        _run_id: &'a goodfetch_protocol::run::RunId,
        _pooled: &'a goodfetch_page::page_value::PooledSession,
        _own: goodfetch_page::page_value::OwnFetch<'a>,
        _context: &'a goodfetch_engine::CallContext,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<
            (
                goodfetch_protocol::page::PageId,
                goodfetch_protocol::page::Navigated,
            ),
            goodfetch_engine::CallError,
        >,
    > {
        unreachable!("not called by replace_body test")
    }
    fn close<'a>(
        &'a self,
        _page_id: &'a goodfetch_protocol::page::PageId,
    ) -> goodfetch_page::page_value::Opening<'a, ()> {
        Box::pin(std::future::ready(()))
    }
    fn document_request<'a>(
        &'a self,
        _run: &'a goodfetch_engine::run_identity::RunIdentity,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<
            Option<goodfetch_page::document_request::DocumentRequest>,
            goodfetch_page::document_request::Unread,
        >,
    > {
        Box::pin(std::future::ready(Ok(None)))
    }
    fn certificate_exception<'a>(
        &'a self,
        _page_id: &'a goodfetch_protocol::page::PageId,
        _host: &'a str,
    ) -> goodfetch_page::page_value::Opening<'a, Option<goodfetch_engine::tls::ExceptionUsed>> {
        Box::pin(std::future::ready(None))
    }
    fn retire<'a>(
        &'a self,
        _run_id: &'a goodfetch_protocol::run::RunId,
        _pooled: &'a goodfetch_protocol::page::SessionId,
        _context: &'a goodfetch_engine::CallContext,
    ) -> goodfetch_page::page_value::Opening<'a, Result<(), goodfetch_engine::CallError>> {
        Box::pin(std::future::ready(Ok(())))
    }
    fn fetch<'a>(
        &'a self,
        _run_id: &'a goodfetch_protocol::run::RunId,
        _pooled: &'a goodfetch_page::page_value::PooledSession,
        _value: goodfetch_page::page_value::PageValue,
        request: &'a goodfetch_page::page_value::EngineFetch,
        _context: &'a goodfetch_engine::CallContext,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<goodfetch_page::page_value::EngineFetched, goodfetch_engine::CallError>,
    > {
        let url = request.url.clone();
        Box::pin(std::future::ready(Ok(
            goodfetch_page::page_value::EngineFetched {
                url,
                status: 200,
                headers: Vec::new(),
                body: goodfetch_page::page_value::FetchedBody::Whole(Vec::new()),
                forwarded: false,
                observation: goodfetch_page::page_value::FetchObservation::Live,
            },
        )))
    }
    fn read<'a>(
        &'a self,
        _page_id: &'a goodfetch_protocol::page::PageId,
        _function: &'static str,
        argument: serde_json::Value,
        _cosmetic: goodfetch_page::page_value::CosmeticSelectors,
        _operation: &'static str,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<Option<serde_json::Value>, goodfetch_engine::CallError>,
    > {
        self.0.lock().push(argument);
        Box::pin(std::future::ready(Ok(Some(serde_json::Value::Bool(true)))))
    }
    fn formats<'a>(
        &'a self,
        _page_id: &'a goodfetch_protocol::page::PageId,
        _request: goodfetch_protocol::page::FormatsRequest,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<goodfetch_protocol::page::PageFormats, goodfetch_engine::CallError>,
    > {
        unreachable!("not called by replace_body test")
    }
    fn served_formats<'a>(
        &'a self,
        _run: &'a goodfetch_page::BrowserRun,
        _request: goodfetch_protocol::page::FormatsRequest,
        _label: Option<crate::BuiltIn>,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Option<Arc<dyn goodfetch_page::page_value::ServedFormatsAhead>>,
    > {
        Box::pin(std::future::ready(None))
    }
    fn prepare_served_formats(&self, _run: &goodfetch_page::BrowserRun) {}
    fn classify(
        &self,
        _response: &goodfetch_protocol::page::PageResponse,
        _markup: &str,
    ) -> Option<goodfetch_page::blocks::Block> {
        None
    }
}

/// Regression for `after_response` `{ body }` on live browser pages:
/// - Document pages update the DOM via `document.write` AND serve the
///   replaced bytes from `response.body`.
/// - Non-document/binary pages update the stored bytes for `response.body`
///   and skip `document.write`.
#[test]
fn replace_body_updates_live_browser_response_and_skips_document_write_for_non_document() {
    use goodfetch_page::page_value::HandlerPages as _;
    use goodfetch_protocol::page::PageId;

    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let live = LiveRun::start().await;
        let reads = Arc::new(crate::sync::Mutex::new(Vec::new()));
        let tiers = super::FetchTiers::new();
        tiers.opened(Arc::new(RecordingReadPages(Arc::clone(&reads))));

        let doc_page = PageId("doc-page".to_owned());
        let html = b"<html><body>replaced</body></html>";
        tiers
            .replace_body(
                &live.browser,
                &doc_page,
                Some("req-doc"),
                html.to_vec(),
                goodfetch_engine::run_files::BodyEncodingHint::new(
                    Some("sjis"),
                    Some("text/html; charset=utf-8"),
                ),
            )
            .await;
        assert_eq!(reads.lock().len(), 1);
        assert_eq!(
            reads.lock()[0],
            serde_json::json!("<html><body>replaced</body></html>")
        );
        let Some(super::served::PageCall::Browser(doc_state)) =
            tiers.served.page_call(&doc_page, None)
        else {
            panic!("replaced browser page state present");
        };
        let replaced = (*doc_state)
            .into_call_parts()
            .replaced_body
            .expect("replaced_body recorded for live browser document page");
        assert!(replaced.matches_request("req-doc"));
        let store = replaced.into_store_parts();
        assert_eq!(store.request_id, "req-doc");
        assert_eq!(store.body.as_ref(), html);
        assert_eq!(store.document_encoding.as_deref(), Some("sjis"));
        assert_eq!(
            store.content_type.as_deref(),
            Some("text/html; charset=utf-8")
        );

        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = test_hand_over(&of_run, &second_copies, "req-bin", 1, lease);
        let _attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));
        let bin_page = PageId("bin-page".to_owned());
        tiers.served.learn_browser_not_document(
            &hand_over,
            &bin_page,
            super::served::NotDocument::new(
                "application/octet-stream".to_owned(),
                Some("application/octet-stream; charset=windows-1252".to_owned()),
                "req-bin".to_owned(),
                bytes::Bytes::from_static(b"orig"),
                None,
                Arc::clone(&live.browser),
                None,
            ),
        );
        let replacement = vec![0xFF, 0x00, 0x42];
        tiers
            .replace_body(
                &live.browser,
                &bin_page,
                Some("req-bin"),
                replacement.clone(),
                goodfetch_engine::run_files::BodyEncodingHint::default(),
            )
            .await;
        assert_eq!(
            reads.lock().len(),
            1,
            "non-document browser page must NOT run document.write"
        );
        let Some(super::served::PageCall::Browser(bin_state)) =
            tiers.served.page_call(&bin_page, None)
        else {
            panic!("non-document browser page state present");
        };
        let not_doc = (*bin_state)
            .into_call_parts()
            .not_document
            .expect("not_document state preserved");
        assert!(not_doc.matches_request("req-bin"));
        let bin_store = not_doc.into_store_parts();
        assert_eq!(bin_store.request_id, "req-bin");
        assert_eq!(bin_store.body.as_ref(), replacement.as_slice());
        assert_eq!(
            bin_store.content_type_header.as_deref(),
            Some("application/octet-stream; charset=windows-1252")
        );

        live.finish().await;
    });
}

/// `Reqwest::send_on` collects HTTP response headers into `Headers` with
/// lowercase names, preserved repeated-header order, and lossy UTF-8 value
/// decoding (spec #4974 / #4978).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives a loopback HTTP fixture exercising Reqwest::send_on"
)]
#[expect(
    clippy::disallowed_types,
    reason = "loopback test fixture listener inspecting wire response headers (ADR 0060)"
)]
#[tokio::test]
async fn reqwest_response_headers_preserve_lowercase_repeated_order_and_lossy_utf8() {
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_protocol::catalog::Product;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use url::Url;

    use crate::driver::Hop;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let (run_tier, _bounds) = loopback_browser_run_tier(&resolved);
    let url = Url::parse(&format!("http://{addr}/headers")).unwrap();
    let hop = Hop::get(url);
    let clock = Clock::system();

    let server = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = vec![0_u8; 4096];
        let _ = stream.read(&mut buf).await.unwrap();
        let mut raw = Vec::new();
        raw.extend_from_slice(
            b"HTTP/1.1 200 OK\r\n\
              Content-Type: text/html; charset=utf-8\r\n\
              Set-Cookie: a=1\r\n\
              X-Mixed-Case: val\xff\r\n\
              SET-COOKIE: b=2\r\n\
              X-Order: first\r\n\
              X-Order: second\r\n\
              Content-Length: 2\r\n\
              Connection: close\r\n\r\nok",
        );
        stream.write_all(&raw).await.unwrap();
    };
    let client = async { run_tier.fetch_hop(&hop, &clock).await.unwrap() };
    let ((), fetched) = tokio::join!(server, client);

    assert_eq!(fetched.status, 200);
    assert!(
        fetched
            .headers
            .iter()
            .all(|(name, _)| !name.bytes().any(|b| b.is_ascii_uppercase())),
        "all collected header names must be ASCII lowercase: {:?}",
        fetched.headers
    );
    let cookies: Vec<&str> = fetched.headers.all("set-cookie").collect();
    assert_eq!(cookies, vec!["a=1", "b=2"]);
    let ordered: Vec<&str> = fetched.headers.all("x-order").collect();
    assert_eq!(ordered, vec!["first", "second"]);
    assert_eq!(fetched.headers.get("x-mixed-case"), Some("val\u{FFFD}"));
    assert_eq!(
        fetched.headers.get("content-type"),
        Some("text/html; charset=utf-8")
    );
}

struct RecordingClassifyPages {
    calls: Arc<crate::sync::Mutex<Vec<goodfetch_protocol::page::PageResponse>>>,
}

impl goodfetch_page::page_value::BrowserPages for RecordingClassifyPages {
    fn open<'a>(
        &'a self,
        _run_id: &'a goodfetch_protocol::run::RunId,
        _pooled: &'a goodfetch_page::page_value::PooledSession,
        _own: goodfetch_page::page_value::OwnFetch<'a>,
        _context: &'a goodfetch_engine::CallContext,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<
            (
                goodfetch_protocol::page::PageId,
                goodfetch_protocol::page::Navigated,
            ),
            goodfetch_engine::CallError,
        >,
    > {
        unreachable!("not called by FetchTiers block/serve test")
    }
    fn close<'a>(
        &'a self,
        _page_id: &'a goodfetch_protocol::page::PageId,
    ) -> goodfetch_page::page_value::Opening<'a, ()> {
        Box::pin(std::future::ready(()))
    }
    fn document_request<'a>(
        &'a self,
        _run: &'a goodfetch_engine::run_identity::RunIdentity,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<
            Option<goodfetch_page::document_request::DocumentRequest>,
            goodfetch_page::document_request::Unread,
        >,
    > {
        Box::pin(std::future::ready(Ok(None)))
    }
    fn certificate_exception<'a>(
        &'a self,
        _page_id: &'a goodfetch_protocol::page::PageId,
        _host: &'a str,
    ) -> goodfetch_page::page_value::Opening<'a, Option<goodfetch_engine::tls::ExceptionUsed>> {
        Box::pin(std::future::ready(None))
    }
    fn retire<'a>(
        &'a self,
        _run_id: &'a goodfetch_protocol::run::RunId,
        _pooled: &'a goodfetch_protocol::page::SessionId,
        _context: &'a goodfetch_engine::CallContext,
    ) -> goodfetch_page::page_value::Opening<'a, Result<(), goodfetch_engine::CallError>> {
        Box::pin(std::future::ready(Ok(())))
    }
    fn fetch<'a>(
        &'a self,
        _run_id: &'a goodfetch_protocol::run::RunId,
        _pooled: &'a goodfetch_page::page_value::PooledSession,
        _value: goodfetch_page::page_value::PageValue,
        request: &'a goodfetch_page::page_value::EngineFetch,
        _context: &'a goodfetch_engine::CallContext,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<goodfetch_page::page_value::EngineFetched, goodfetch_engine::CallError>,
    > {
        let url = request.url.clone();
        Box::pin(std::future::ready(Ok(
            goodfetch_page::page_value::EngineFetched {
                url,
                status: 200,
                headers: Vec::new(),
                body: goodfetch_page::page_value::FetchedBody::Whole(Vec::new()),
                forwarded: false,
                observation: goodfetch_page::page_value::FetchObservation::Live,
            },
        )))
    }
    fn read<'a>(
        &'a self,
        _page_id: &'a goodfetch_protocol::page::PageId,
        _function: &'static str,
        _argument: serde_json::Value,
        _cosmetic: goodfetch_page::page_value::CosmeticSelectors,
        _operation: &'static str,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<Option<serde_json::Value>, goodfetch_engine::CallError>,
    > {
        unreachable!("not called by FetchTiers block/serve test")
    }
    fn formats<'a>(
        &'a self,
        _page_id: &'a goodfetch_protocol::page::PageId,
        _request: goodfetch_protocol::page::FormatsRequest,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<goodfetch_protocol::page::PageFormats, goodfetch_engine::CallError>,
    > {
        unreachable!("not called by FetchTiers block/serve test")
    }
    fn served_formats<'a>(
        &'a self,
        _run: &'a goodfetch_page::BrowserRun,
        _request: goodfetch_protocol::page::FormatsRequest,
        _label: Option<crate::BuiltIn>,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Option<Arc<dyn goodfetch_page::page_value::ServedFormatsAhead>>,
    > {
        Box::pin(std::future::ready(None))
    }
    fn prepare_served_formats(&self, _run: &goodfetch_page::BrowserRun) {}
    fn classify(
        &self,
        response: &goodfetch_protocol::page::PageResponse,
        markup: &str,
    ) -> Option<goodfetch_page::blocks::Block> {
        self.calls.lock().push(response.clone());
        (response.status == 403 || markup.contains("blocked-marker")).then_some(
            goodfetch_page::blocks::Block {
                cause: goodfetch_protocol::block::BlockCause::Challenge,
                rule: "test-challenge",
            },
        )
    }
}

struct ScriptedResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: bytes::Bytes,
}

struct RouteTransport {
    routes: std::collections::BTreeMap<String, ScriptedResponse>,
    hits: Arc<crate::sync::Mutex<Vec<crate::driver::Hop>>>,
}

struct TestBody(Option<bytes::Bytes>);

impl crate::driver::Body for TestBody {
    fn chunk(&mut self) -> crate::driver::Sending<'_, Option<bytes::Bytes>> {
        let chunk = self.0.take();
        Box::pin(async move { Ok(chunk) })
    }
}

impl crate::driver::Transport for RouteTransport {
    fn send<'a>(
        &'a self,
        hop: &'a crate::driver::Hop,
        _reuse: crate::driver::Reuse,
    ) -> crate::driver::Sending<'a, crate::driver::Sent> {
        let url = hop.url.as_str();
        self.hits.lock().push(hop.clone());
        let response = self
            .routes
            .get(url)
            .unwrap_or_else(|| panic!("unexpected route {url}"));
        let status = response.status;
        let headers = response
            .headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let body = response.body.clone();
        Box::pin(async move {
            Ok(crate::driver::Sent {
                status,
                headers,
                body: Box::new(TestBody(Some(body))),
                reused: false,
                decoded: false,
                certificate_exception: None,
                custom_tls: false,
                origin: None,
                forwarded: false,
            })
        })
    }
}

fn scripted_fetch_routes() -> std::collections::BTreeMap<String, ScriptedResponse> {
    use bytes::Bytes;

    let mut routes = std::collections::BTreeMap::new();
    routes.insert(
        "http://shop.test/ok".to_owned(),
        ScriptedResponse {
            status: 200,
            headers: vec![
                (
                    "Content-Type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                ),
                ("Cache-Control".to_owned(), "public, max-age=60".to_owned()),
                ("X-Multi".to_owned(), "a=1".to_owned()),
                ("X-Multi".to_owned(), "b=2".to_owned()),
                ("Link".to_owned(), "</next>; rel=\"next\"".to_owned()),
            ],
            body: Bytes::from_static(b"<html><body><main>Hello good page</main></body></html>"),
        },
    );
    routes.insert(
        "http://shop.test/blocked".to_owned(),
        ScriptedResponse {
            status: 403,
            headers: vec![
                (
                    "Content-Type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                ),
                ("Cache-Control".to_owned(), "public, max-age=60".to_owned()),
                ("Retry-After".to_owned(), "30".to_owned()),
                ("X-Tag".to_owned(), "one".to_owned()),
                ("X-Tag".to_owned(), "two".to_owned()),
            ],
            body: Bytes::from_static(b"<html><body>blocked-marker please verify</body></html>"),
        },
    );
    routes.insert(
        "http://shop.test/fallback-blocked".to_owned(),
        ScriptedResponse {
            status: 403,
            headers: vec![
                (
                    "Content-Type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                ),
                ("Cache-Control".to_owned(), "public, max-age=60".to_owned()),
                ("Retry-After".to_owned(), "30".to_owned()),
                ("X-Tag".to_owned(), "alpha".to_owned()),
                ("X-Tag".to_owned(), "beta".to_owned()),
            ],
            body: Bytes::from_static(
                b"<!DOCTYPE html><html><head></head><body>blocked-marker fallback</body></html>",
            ),
        },
    );
    routes.insert(
        "http://shop.test/data.json".to_owned(),
        ScriptedResponse {
            status: 200,
            headers: vec![
                ("Content-Type".to_owned(), "application/json".to_owned()),
                ("X-Item".to_owned(), "first".to_owned()),
                ("X-Item".to_owned(), "second".to_owned()),
            ],
            body: Bytes::from_static(br#"{"ok":true}"#),
        },
    );
    routes.insert(
        "http://shop.test/old".to_owned(),
        ScriptedResponse {
            status: 302,
            headers: vec![("Location".to_owned(), "http://shop.test/final".to_owned())],
            body: Bytes::new(),
        },
    );
    routes.insert(
        "http://shop.test/final".to_owned(),
        ScriptedResponse {
            status: 200,
            headers: vec![
                (
                    "Content-Type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                ),
                ("X-Hop".to_owned(), "h1".to_owned()),
                ("X-Hop".to_owned(), "h2".to_owned()),
                ("Set-Cookie".to_owned(), "s=1".to_owned()),
                ("Set-Cookie".to_owned(), "s=2".to_owned()),
            ],
            body: Bytes::from_static(b"<html><body><main>Final page</main></body></html>"),
        },
    );
    routes.insert(
        "http://shop.test/revisit".to_owned(),
        ScriptedResponse {
            status: 304,
            headers: vec![
                ("ETag".to_owned(), "\"updated\"".to_owned()),
                (
                    "Link".to_owned(),
                    "<https://hub.test/>; rel=\"hub\"".to_owned(),
                ),
            ],
            body: Bytes::new(),
        },
    );
    routes
}

struct ServeFixture {
    live: LiveRun,
    tiers: super::FetchTiers,
    http: super::HttpTier,
    of_run: Arc<crate::gate::RunHandOver>,
    second_copies: goodfetch_engine::admission::SecondCopies,
    classify_calls: Arc<crate::sync::Mutex<Vec<goodfetch_protocol::page::PageResponse>>>,
    hits: Arc<crate::sync::Mutex<Vec<crate::driver::Hop>>>,
    choice: crate::choice::TierChoice,
    session_id: SessionId,
}

impl ServeFixture {
    async fn start(block_classification: bool) -> Self {
        Self::with_cache(block_classification, CacheMode::Replay).await
    }

    async fn with_cache(block_classification: bool, mode: CacheMode) -> Self {
        use goodfetch_engine::settings::{Layers, Values, resolve};
        use goodfetch_page::page_value::HandlerPages as _;
        use goodfetch_protocol::catalog::Product;
        use goodfetch_protocol::foxhound::fetch::FetchTier;
        use serde_json::json;

        use crate::choice::{Forced, TierChoice};

        let hits = Arc::new(crate::sync::Mutex::new(Vec::new()));
        let transport: Arc<dyn crate::driver::Transport> = Arc::new(RouteTransport {
            routes: scripted_fetch_routes(),
            hits: Arc::clone(&hits),
        });
        let live = LiveRun::start_with(Some(json!({
            "site_preferences": { "respect_robots_txt": false },
            "fetch": { "block_classification": block_classification },
            "crawl": { "handle_statuses": [403] },
            "cache": { "mode": mode },
        })))
        .await;
        let classify_calls = Arc::new(crate::sync::Mutex::new(Vec::new()));
        let tiers = super::FetchTiers::serving(Arc::clone(&transport));
        tiers.opened(Arc::new(RecordingClassifyPages {
            calls: Arc::clone(&classify_calls),
        }));
        let run_map = json!({
            "site_preferences.respect_robots_txt": false,
            "crawl.handle_statuses": [403],
            "cache.mode": mode,
        });
        let run_layer = Values::read(
            goodfetch_protocol::settings::SettingsLayer::Run,
            run_map.as_object().unwrap(),
            Product::Foxhound,
        )
        .unwrap();
        let layers = Layers {
            run: run_layer,
            ..Layers::default()
        };
        let resolved = resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap();
        let http = tiers
            .built(&live.browser, &live.context, &resolved, None)
            .await
            .expect("build HttpTier with Response cache");
        let (of_run, second_copies) = test_run_hand_over_with(&live, &layers);
        Self {
            live,
            tiers,
            http,
            of_run,
            second_copies,
            classify_calls,
            hits,
            choice: TierChoice {
                tier: FetchTier::Http,
                forced: Some(Forced {
                    label: None,
                    strict_http: false,
                }),
            },
            session_id: session("serve-session"),
        }
    }

    async fn cache_previous_read(&self, url: &url::Url, control: &str) {
        use bytes::Bytes;
        use goodfetch_engine::response_cache::{CacheRequest, Partition, ResponseHead};

        let run = &self.live.parts.identity;
        let stored = self
            .live
            .engine
            .response_cache()
            .store(
                &Partition {
                    person: goodfetch_engine::CALLER.to_owned(),
                    ..Partition::default()
                },
                &CacheRequest::new("GET", url, &[], Bytes::new()),
                &ResponseHead {
                    status: 200,
                    headers: vec![
                        ("cache-control".to_owned(), control.to_owned()),
                        ("etag".to_owned(), "\"updated\"".to_owned()),
                        (
                            "last-modified".to_owned(),
                            "Tue, 20 Jan 2026 12:00:00 GMT".to_owned(),
                        ),
                    ],
                },
                Bytes::from_static(b"<feed/>"),
                Some(run.id()),
                run.clock().wall(),
            )
            .await;
        assert!(stored);
    }

    fn hand_over(
        &self,
        req_id: &str,
        need_tree: bool,
        content_types: crate::content_types::ContentTypes,
    ) -> Arc<crate::gate::HandOver> {
        use crate::untouched::{UntouchedDemand, UntouchedReaders};

        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let base = test_hand_over(&self.of_run, &self.second_copies, req_id, 1, lease);
        let demand = UntouchedDemand {
            signs: need_tree,
            ..UntouchedDemand::default()
        };
        let work = self.of_run.run.identity.metrics().counted_work();
        hand_over_with(&base, |inputs| {
            inputs.untouched = Arc::new(UntouchedReaders::of(demand, work));
            inputs.content_types = content_types;
        })
    }

    async fn read_feed(
        &self,
        url: &url::Url,
        validators: Option<crate::ConditionalRevisit>,
    ) -> Result<crate::SourceFetched, crate::FetchFailure> {
        let visit = hand_over_with(
            &self.hand_over("feed", false, crate::ContentTypes::default()),
            |inputs| inputs.conditional_revisit = validators,
        );
        self.http
            .fetch_source(crate::SourceKind::Syndication, url, &visit)
            .await
    }

    async fn serve_page(
        &self,
        req_id: &'static str,
        url: &str,
        need_tree: bool,
        content_types: crate::content_types::ContentTypes,
    ) -> (goodfetch_protocol::page::PageId, super::AttemptPages) {
        let ho = self.hand_over(req_id, need_tree, content_types);
        self.try_serve_page(req_id, url, ho)
            .await
            .unwrap_or_else(|e| panic!("serve {url}: {e:?}"))
    }

    async fn try_serve_page(
        &self,
        req_id: &'static str,
        url: &str,
        ho: Arc<crate::HandOver>,
    ) -> Result<(goodfetch_protocol::page::PageId, super::AttemptPages), crate::Unfollowed> {
        use std::collections::BTreeMap;

        use goodfetch_protocol::foxhound::crawl::CrawlRequest;
        use goodfetch_protocol::foxhound::frontier::HttpMethod;

        use crate::redundant::Requester;

        let guard = self.tiers.attempt_pages(Arc::clone(&ho));
        let request = CrawlRequest {
            id: req_id.to_owned(),
            url: url.to_owned(),
            label: "default".to_owned(),
            method: HttpMethod::parse("GET").unwrap(),
            headers: BTreeMap::new(),
            body: None,
            payload: None,
            depth: 0,
        };
        let requester = Requester {
            request_id: req_id,
            session: &self.session_id,
            label: "default",
            domain_key: "shop.test",
            second_copies: &self.second_copies,
            declares_effect: false,
            paid: false,
        };
        let page_id = self
            .tiers
            .serve(
                &self.http,
                &self.live.browser,
                super::ServeRequest {
                    request: &request,
                    parsed_url: None,
                },
                &requester,
                &self.choice,
                &ho,
            )
            .await?;
        Ok((page_id, guard))
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives the in-memory HTTP tier and Run"
)]
#[tokio::test]
async fn a_first_feed_read_rejects_an_unsolicited_304() {
    let fx = ServeFixture::start(false).await;
    let url = url::Url::parse("http://shop.test/revisit").unwrap();

    let answer = fx.read_feed(&url, None).await;
    fx.live.finish().await;

    let requests = fx.hits.lock();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].headers.get("if-none-match"), None);
    assert_eq!(requests[0].headers.get("if-modified-since"), None);
    assert_eq!(answer.unwrap_err().error().code(), "response_not_ok");
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives the in-memory HTTP tier and Run"
)]
#[tokio::test]
async fn only_a_conditional_feed_read_accepts_a_304_and_refreshes_validators() {
    use crate::{ConditionalRevisit, SourceFetched};

    let fx = ServeFixture::start(false).await;
    let url = url::Url::parse("http://shop.test/revisit").unwrap();
    let validators = ConditionalRevisit {
        etag: Some("\"old\"".to_owned()),
        last_modified: Some("Tue, 20 Jan 2026 12:00:00 GMT".to_owned()),
    };

    let answer = fx.read_feed(&url, Some(validators.clone())).await;
    fx.live.finish().await;

    let requests = fx.hits.lock();
    assert_eq!(requests.len(), 1);
    let headers = &requests[0].headers;
    assert_eq!(headers.get("if-none-match"), validators.etag.as_deref());
    assert_eq!(
        headers.get("if-modified-since"),
        validators.last_modified.as_deref()
    );
    let SourceFetched::NotModified { headers } = answer.unwrap() else {
        panic!("a 304 carries no new feed body");
    };
    let (etag, _) = headers.revisit.validators(None);
    assert_eq!(etag.as_deref(), Some("\"updated\""));
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives the in-memory HTTP tier and Run"
)]
#[tokio::test]
async fn a_stale_cache_entry_cannot_consume_a_feed_revisits_304() {
    use crate::{ConditionalRevisit, SourceFetched};

    let fx = ServeFixture::with_cache(false, CacheMode::Revalidate).await;
    let url = url::Url::parse("http://shop.test/revisit").unwrap();
    fx.cache_previous_read(&url, "max-age=0").await;
    let validators = ConditionalRevisit {
        etag: Some("\"updated\"".to_owned()),
        last_modified: None,
    };

    let answer = fx.read_feed(&url, Some(validators)).await;
    fx.live.finish().await;

    let SourceFetched::NotModified { headers } = answer.unwrap() else {
        panic!("a 304 must skip parsing the stored feed");
    };
    assert_eq!(headers.link, ["<https://hub.test/>; rel=\"hub\""]);
    let requests = fx.hits.lock();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].headers.get("if-none-match"),
        Some("\"updated\"")
    );
    assert!(!requests[0].headers.contains("if-modified-since"));
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives the in-memory HTTP tier and Run"
)]
#[tokio::test]
async fn a_fresh_cache_entry_cannot_hide_a_page_revisits_304() {
    use goodfetch_counted_work::Row;

    use crate::{ConditionalRevisit, Stop, Unfollowed};

    let fx = ServeFixture::with_cache(false, CacheMode::Revalidate).await;
    let url = url::Url::parse("http://shop.test/revisit").unwrap();
    fx.cache_previous_read(&url, "max-age=3600").await;
    let modified = "Sun, 18 Jan 2026 10:00:00 GMT";
    let revisit = hand_over_with(
        &fx.hand_over("next", true, crate::content_types::ContentTypes::default()),
        |inputs| {
            inputs.conditional_revisit = Some(ConditionalRevisit {
                etag: None,
                last_modified: Some(modified.to_owned()),
            });
        },
    );

    let answer = fx.try_serve_page("next", url.as_str(), revisit).await;
    let parses = fx
        .live
        .parts
        .identity
        .metrics()
        .counted_work()
        .read(Row::PageParses);
    fx.live.finish().await;

    assert!(matches!(
        answer,
        Err(Unfollowed {
            stop: Stop::NotModified { .. },
            ..
        })
    ));
    assert_eq!(parses, 0);
    let requests = fx.hits.lock();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].headers.get("if-modified-since"), Some(modified));
    assert!(!requests[0].headers.contains("if-none-match"));
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives the in-memory HTTP tier and Run"
)]
#[tokio::test]
async fn explicit_cache_replay_serves_a_feed_revisit_without_a_request() {
    use crate::{ConditionalRevisit, SourceFetched};

    let fx = ServeFixture::with_cache(false, CacheMode::Replay).await;
    let url = url::Url::parse("http://shop.test/ok").unwrap();
    let first = fx.read_feed(&url, None).await;
    let validators = ConditionalRevisit {
        etag: Some("\"previous\"".to_owned()),
        last_modified: None,
    };

    let replayed = fx.read_feed(&url, Some(validators)).await;
    fx.live.finish().await;

    let SourceFetched::Modified { body, .. } = first.unwrap() else {
        panic!("the initial read must supply the feed");
    };
    let SourceFetched::Modified { body: copy, .. } = replayed.unwrap() else {
        panic!("replay must return the original response");
    };
    assert_eq!(copy, body);
    assert_eq!(fx.hits.lock().len(), 1);
}

/// Behavioral coverage for spec #4974 / #4978: read-ahead unblocked pages,
/// read-ahead blocked pages, fallback-classified blocked pages, and
/// `fetch.block_classification: false` preserve `PageResponse`, `Block`,
/// `CallError` details, and Response cache inclusion/exclusion.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives in-memory FetchTiers serve/block behavioral tests"
)]
#[tokio::test]
async fn fetch_tiers_block_preserves_read_ahead_fallback_verdicts_and_cache_exclusion() {
    use goodfetch_protocol::block::BlockCause;
    use goodfetch_protocol::page::{BLOCKED, BlockedDetails};

    use crate::content_types::ContentTypes;

    let fx = ServeFixture::start(true).await;

    // 1. Read-ahead unblocked page: zero extra classify in block(), metadata & links intact,
    //    and cacheable response commits to Response cache.
    let (page_ok, _g_ok) = fx
        .serve_page(
            "req-ok",
            "http://shop.test/ok",
            true,
            ContentTypes::default(),
        )
        .await;
    assert_eq!(fx.classify_calls.lock().len(), 1);
    assert!(fx.tiers.block(&page_ok).await.is_none());
    assert_eq!(fx.classify_calls.lock().len(), 1);
    let resp_ok = fx.tiers.facts(&page_ok).unwrap().response.unwrap();
    assert_eq!(resp_ok.url, "http://shop.test/ok");
    assert_eq!(resp_ok.status, 200);
    assert_eq!(resp_ok.status_text, "OK");
    assert_eq!(resp_ok.request_id, format!("{}-response", page_ok.0));
    assert_eq!(resp_ok.encoding.as_deref(), Some("UTF-8"));
    assert_eq!(
        resp_ok.headers.get("x-multi").map(String::as_str),
        Some("a=1, b=2")
    );
    assert_eq!(
        fx.tiers.served.page_links(&page_ok).get("link"),
        Some("</next>; rel=\"next\"")
    );
    assert_eq!(resp_ok.redirect_chain.len(), 0);
    fx.tiers.commit_cached(&page_ok).await;
    let hits_before = fx.hits.lock().len();
    let _cached = fx
        .serve_page(
            "req-ok-2",
            "http://shop.test/ok",
            true,
            ContentTypes::default(),
        )
        .await;
    assert_eq!(
        fx.hits.lock().len(),
        hits_before,
        "unblocked page commits to cache"
    );

    // 2. Read-ahead blocked page: zero extra classify, Retry-After in CallError, excluded from cache.
    fx.classify_calls.lock().clear();
    let (page_blk, _g_blk) = fx
        .serve_page(
            "req-blk",
            "http://shop.test/blocked",
            true,
            ContentTypes::default(),
        )
        .await;
    assert_eq!(fx.classify_calls.lock().len(), 1);
    let (blk, blk_err) = fx.tiers.block(&page_blk).await.expect("read-ahead block");
    assert_eq!(fx.classify_calls.lock().len(), 1);
    assert_eq!(
        (&blk.cause, blk.rule, blk_err.code()),
        (&BlockCause::Challenge, "test-challenge", BLOCKED.name)
    );
    let details: BlockedDetails = serde_json::from_value(serde_json::Value::Object(
        blk_err.details().expect("blocked details").clone(),
    ))
    .unwrap();
    assert_eq!(details.cause, BlockCause::Challenge);
    assert_eq!(details.url, "http://shop.test/blocked");
    assert_eq!(details.status, Some(403));
    assert!(details.retry_after.is_some());
    assert_eq!(
        fx.tiers
            .facts(&page_blk)
            .unwrap()
            .response
            .unwrap()
            .headers
            .get("x-tag")
            .map(String::as_str),
        Some("one, two")
    );
    fx.tiers.commit_cached(&page_blk).await;
    let hits_before = fx.hits.lock().len();
    let _retry = fx
        .serve_page(
            "req-blk-2",
            "http://shop.test/blocked",
            true,
            ContentTypes::default(),
        )
        .await;
    assert_eq!(
        fx.hits.lock().len(),
        hits_before + 1,
        "blocked page excluded from cache"
    );
    fx.live.finish().await;
}

/// Behavioral coverage for spec #4974 / #4978: streaming (`Classified::NotRead`)
/// pages classify on the fallback path in `FetchTiers::block` (excluding
/// blocked responses from the Response cache) and skip classification when
/// `fetch.block_classification` is disabled.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives in-memory FetchTiers fallback block behavioral test"
)]
#[tokio::test]
async fn fetch_tiers_block_fallback_classifies_streaming_pages_and_respects_setting() {
    use goodfetch_counted_work::Row;
    use goodfetch_protocol::block::BlockCause;
    use goodfetch_protocol::page::{BLOCKED, BlockedDetails};

    use crate::content_types::ContentTypes;

    let fx = ServeFixture::start(true).await;
    let (page_fb, _g_fb) = fx
        .serve_page(
            "req-fb",
            "http://shop.test/fallback-blocked",
            false,
            ContentTypes::default(),
        )
        .await;
    assert_eq!(fx.classify_calls.lock().len(), 0);
    let (fb_blk, fb_err) = fx.tiers.block(&page_fb).await.expect("fallback block");
    assert_eq!(fx.classify_calls.lock().len(), 1);
    assert_eq!(
        (&fb_blk.cause, fb_blk.rule, fb_err.code()),
        (&BlockCause::Challenge, "test-challenge", BLOCKED.name)
    );
    let details: BlockedDetails = serde_json::from_value(serde_json::Value::Object(
        fb_err.details().expect("fallback blocked details").clone(),
    ))
    .unwrap();
    assert_eq!(details.cause, BlockCause::Challenge);
    assert_eq!(details.url, "http://shop.test/fallback-blocked");
    assert_eq!(details.status, Some(403));
    assert!(details.retry_after.is_some());
    fx.tiers.commit_cached(&page_fb).await;
    let hits_before = fx.hits.lock().len();
    let _retry_fb = fx
        .serve_page(
            "req-fb-2",
            "http://shop.test/fallback-blocked",
            false,
            ContentTypes::default(),
        )
        .await;
    assert_eq!(
        fx.hits.lock().len(),
        hits_before + 1,
        "fallback blocked page excluded from cache"
    );
    fx.live.finish().await;

    let fx_off = ServeFixture::start(false).await;
    let (page_off, _g_off) = fx_off
        .serve_page(
            "req-off",
            "http://shop.test/fallback-blocked",
            false,
            ContentTypes::default(),
        )
        .await;
    assert!(fx_off.tiers.block(&page_off).await.is_none());
    assert_eq!(fx_off.classify_calls.lock().len(), 0);
    assert_eq!(
        fx_off
            .live
            .browser
            .identity
            .metrics()
            .counted_work()
            .read(Row::PageBlockClassifications),
        0
    );
    fx_off.live.finish().await;
}

/// Behavioral coverage for spec #4974 / #4978: non-document responses,
/// redirect chains with repeated headers, and `serve_saved` with read-ahead
/// preserve `PageResponse` metadata (`url`, `request_id`, `encoding`,
/// `redirect_chain`, and joined repeated headers).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives in-memory FetchTiers open_served behavioral tests"
)]
#[tokio::test]
async fn fetch_tiers_open_served_preserves_non_document_redirects_and_saved_responses() {
    use bytes::Bytes;
    use serde_json::json;
    use url::Url;

    use crate::content_types::ContentTypes;

    let fx = ServeFixture::start(true).await;

    // 1. Non-document response: block() returns None without classifying; metadata intact.
    let (page_json, _g_json) = fx
        .serve_page(
            "req-json",
            "http://shop.test/data.json",
            true,
            ContentTypes::of(&json!(["application/json"])).unwrap(),
        )
        .await;
    assert!(fx.tiers.block(&page_json).await.is_none());
    assert_eq!(fx.classify_calls.lock().len(), 0);
    let facts_json = fx.tiers.facts(&page_json).unwrap();
    assert_eq!(facts_json.not_document.as_deref(), Some("application/json"));
    let resp_json = facts_json.response.unwrap();
    assert_eq!(resp_json.encoding, None);
    assert_eq!(
        resp_json.headers.get("x-item").map(String::as_str),
        Some("first, second")
    );

    // 2. Redirect chain + repeated headers + read-ahead.
    let (page_redir, _g_redir) = fx
        .serve_page(
            "req-redir",
            "http://shop.test/old",
            true,
            ContentTypes::default(),
        )
        .await;
    assert_eq!(fx.classify_calls.lock().len(), 1);
    assert!(fx.tiers.block(&page_redir).await.is_none());
    assert_eq!(fx.classify_calls.lock().len(), 1);
    let resp_redir = fx.tiers.facts(&page_redir).unwrap().response.unwrap();
    assert_eq!(resp_redir.url, "http://shop.test/final");
    assert_eq!(resp_redir.request_id, format!("{}-response", page_redir.0));
    assert_eq!(resp_redir.encoding.as_deref(), Some("UTF-8"));
    assert_eq!(
        resp_redir.headers.get("x-hop").map(String::as_str),
        Some("h1, h2")
    );
    assert_eq!(
        resp_redir.headers.get("set-cookie").map(String::as_str),
        Some("s=1, s=2")
    );
    assert_eq!(resp_redir.redirect_chain.len(), 1);
    assert_eq!(resp_redir.redirect_chain[0].url, "http://shop.test/old");
    assert_eq!(resp_redir.redirect_chain[0].status, 302);
    assert!(!resp_redir.redirect_chain[0].refresh);

    // 3. serve_saved with read-ahead (opened == None entering open_served, on_pool == true).
    fx.classify_calls.lock().clear();
    let ho_saved = fx.hand_over("req-saved", true, ContentTypes::default());
    let _g_saved = fx.tiers.attempt_pages(Arc::clone(&ho_saved));
    let page_saved = fx
        .tiers
        .serve_saved(
            &fx.http,
            &fx.live.browser,
            &fx.choice,
            &ho_saved,
            Url::parse("http://shop.test/saved").unwrap(),
            200,
            vec![
                (
                    "Content-Type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                ),
                ("X-Dup".to_owned(), "v1".to_owned()),
                ("X-Dup".to_owned(), "v2".to_owned()),
            ],
            Bytes::from_static(b"<html><body><main>Saved body</main></body></html>"),
            None,
        )
        .await
        .expect("serve_saved");
    assert_eq!(fx.classify_calls.lock().len(), 1);
    assert!(fx.tiers.block(&page_saved).await.is_none());
    assert_eq!(fx.classify_calls.lock().len(), 1);
    let resp_saved = fx.tiers.facts(&page_saved).unwrap().response.unwrap();
    assert_eq!(resp_saved.url, "http://shop.test/saved");
    assert_eq!(resp_saved.request_id, format!("{}-response", page_saved.0));
    assert_eq!(resp_saved.encoding.as_deref(), Some("UTF-8"));
    assert_eq!(
        resp_saved.headers.get("x-dup").map(String::as_str),
        Some("v1, v2")
    );
    assert_eq!(
        fx.tiers.served.open_for_fields(&page_saved).unwrap().2,
        None,
        "undated inline SavedResponse must leave observed_at None"
    );

    // 4. Inline SavedResponse with HTTP Date header keeps observed_at on HTTP tier (browser parity).
    let expected_date = goodfetch_engine::response_recording::http_date_from_headers(&[(
        "Date".to_owned(),
        "Sat, 10 Jan 2026 08:30:00 GMT".to_owned(),
    )])
    .expect("valid HTTP Date");
    let ho_dated = fx.hand_over("req-saved-dated", true, ContentTypes::default());
    let _g_dated = fx.tiers.attempt_pages(Arc::clone(&ho_dated));
    let page_dated = fx
        .tiers
        .serve_saved(
            &fx.http,
            &fx.live.browser,
            &fx.choice,
            &ho_dated,
            Url::parse("http://shop.test/saved-dated").unwrap(),
            200,
            vec![
                (
                    "Content-Type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                ),
                (
                    "Date".to_owned(),
                    "Sat, 10 Jan 2026 08:30:00 GMT".to_owned(),
                ),
            ],
            Bytes::from_static(b"<html><body><main>Dated body</main></body></html>"),
            None,
        )
        .await
        .expect("serve_saved dated");
    assert_eq!(
        fx.tiers.served.open_for_fields(&page_dated).unwrap().2,
        Some(expected_date),
        "inline SavedResponse with HTTP Date header must set observed_at on HTTP tier"
    );

    fx.live.finish().await;
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CookieEchoRecord {
    path: String,
    cookie: Option<String>,
    accept_language: Option<String>,
}

struct CookieEchoTransport {
    seen: Arc<crate::sync::Mutex<Vec<CookieEchoRecord>>>,
}

impl crate::driver::Transport for CookieEchoTransport {
    fn tier(&self) -> goodfetch_protocol::foxhound::fetch::FetchTier {
        goodfetch_protocol::foxhound::fetch::FetchTier::Http
    }

    fn send<'a>(
        &'a self,
        hop: &'a crate::driver::Hop,
        _reuse: crate::driver::Reuse,
    ) -> crate::driver::Sending<'a, crate::driver::Sent> {
        let path = hop.url.path().to_owned();
        let cookie = hop.headers.get("cookie").map(str::to_owned);
        let accept_language = hop.headers.get("accept-language").map(str::to_owned);
        self.seen.lock().push(CookieEchoRecord {
            path: path.clone(),
            cookie,
            accept_language,
        });
        let mut headers = crate::headers::Headers::new();
        headers.push("content-type", "text/plain");
        if path == "/login" {
            headers.push("set-cookie", "sid=alpha; Path=/");
        }
        Box::pin(async move {
            Ok(crate::driver::Sent {
                status: 200,
                headers,
                body: Box::new(TestBody(Some(bytes::Bytes::from_static(b"ok")))),
                reused: false,
                decoded: false,
                certificate_exception: None,
                custom_tls: false,
                origin: None,
                forwarded: false,
            })
        })
    }

    fn presents(&self, _url: &url::Url) -> crate::headers::Headers {
        let mut headers = crate::headers::Headers::new();
        headers.push("accept-language", "en-US");
        headers
    }
}

/// [`HttpTier::keeping_cookies_of`] caches each Session's [`WithJar`] wrapper
/// (and [`HttpTier::deferred_transport`] reuses it when Response caching is
/// off), isolates cookies across distinct Sessions (ADR 0021), rebuilds the
/// wrapper while preserving the Session's jar when the underlying transport
/// changes, and drops both jar and cached wrapper on
/// [`HttpTier::forget_session`] (issue #5016).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async fetch_hop and forget_session over an in-memory transport"
)]
#[tokio::test]
async fn keeping_cookies_of_reuses_cached_with_jar_isolates_sessions_and_rebuilds_on_transport_change()
 {
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_protocol::catalog::Product;
    use url::Url;

    use crate::driver::Hop;
    use crate::sync::Mutex;

    let seen = Arc::new(Mutex::new(Vec::new()));
    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let (mut run_tier, _bounds) = loopback_browser_run_tier(&resolved);
    run_tier.with_test_transport(Arc::new(CookieEchoTransport {
        seen: Arc::clone(&seen),
    }));

    let s1 = session("s-cache-1");
    let s2 = session("s-cache-2");
    let clock = Clock::system();
    let login = Hop::get(Url::parse("http://127.0.0.1/login").unwrap());
    let next = Hop::get(Url::parse("http://127.0.0.1/next").unwrap());

    // Repeated calls for the same Session reuse the cached WithJar across both
    // `keeping_cookies_of` and `deferred_transport`, and every clone/derived
    // tier shares the same `Arc<HttpTierConfig>`.
    let cloned = run_tier.clone();
    assert!(std::ptr::eq(run_tier.following(), cloned.following()));
    let s1_first = run_tier.keeping_cookies_of(&s1);
    let s1_second = run_tier.keeping_cookies_of(&s1);
    let s1_nested = s1_first.keeping_cookies_of(&s1);
    assert!(std::ptr::eq(run_tier.following(), s1_first.following()));
    assert!(std::ptr::eq(run_tier.following(), s1_nested.following()));
    let s1_first_transport = s1_first.deferred_transport(s1_first.following()).0;
    assert!(Arc::ptr_eq(
        &s1_first_transport,
        &s1_second.deferred_transport(s1_second.following()).0
    ));
    assert!(Arc::ptr_eq(
        &s1_first_transport,
        &s1_nested.deferred_transport(s1_nested.following()).0
    ));

    // A distinct Session gets its own WithJar and never sees s1's cookies.
    let s2_tier = run_tier.keeping_cookies_of(&s2);
    assert!(!Arc::ptr_eq(
        &s1_first_transport,
        &s2_tier.deferred_transport(s2_tier.following()).0
    ));

    s1_first.fetch_hop(&login, &clock).await.unwrap();
    s1_second.fetch_hop(&next, &clock).await.unwrap();
    s2_tier.fetch_hop(&next, &clock).await.unwrap();

    // Changing the underlying transport (locale override) rebuilds WithJar over
    // the new transport while preserving the Session's existing cookies and
    // sharing the run-level config Arc.
    let s1_locale = run_tier
        .of_session(&s1, None, None, Some("fr-FR"))
        .unwrap()
        .keeping_cookies_of(&s1);
    assert!(std::ptr::eq(run_tier.following(), s1_locale.following()));
    assert!(!Arc::ptr_eq(
        &s1_first_transport,
        &s1_locale.deferred_transport(s1_locale.following()).0
    ));
    s1_locale.fetch_hop(&next, &clock).await.unwrap();

    // Retiring the Session drops both its cached WithJar and its cookie jar.
    run_tier.forget_session(&s1).await;
    let s1_after = run_tier.keeping_cookies_of(&s1);
    assert!(!Arc::ptr_eq(
        &s1_first_transport,
        &s1_after.deferred_transport(s1_after.following()).0
    ));
    s1_after.fetch_hop(&next, &clock).await.unwrap();

    let rec = |path: &str, cookie: Option<&str>, lang: &str| CookieEchoRecord {
        path: path.to_owned(),
        cookie: cookie.map(str::to_owned),
        accept_language: Some(lang.to_owned()),
    };
    assert_eq!(
        *seen.lock(),
        vec![
            rec("/login", None, "en-US"),
            rec("/next", Some("sid=alpha"), "en-US"),
            rec("/next", None, "en-US"),
            rec("/next", Some("sid=alpha"), "fr-FR"),
            rec("/next", None, "en-US"),
        ]
    );
}

/// With Response caching active, [`HttpTier::keeping_cookies_of`] reuses the
/// cached per-Session [`WithJar`] and Session cache partition across repeated
/// calls (including re-wrapping a Session-scoped tier), isolates distinct
/// Sessions, and drops the cached entry on [`HttpTier::forget_session`]
/// (ADR 0046; issue #5016).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test runs LiveRun and async forget_session for cached WithJar reuse"
)]
#[tokio::test]
async fn keeping_cookies_of_with_response_cache_reuses_cached_with_jar_per_session() {
    let fx = ServeFixture::start(false).await;
    let s1 = session("s-cached-1");
    let s2 = session("s-cached-2");

    let s1_a = fx.http.keeping_cookies_of(&s1);
    let s1_b = fx.http.keeping_cookies_of(&s1);
    let s1_re = s1_a.keeping_cookies_of(&s1);
    let s2_a = fx.http.keeping_cookies_of(&s2);
    assert!(std::ptr::eq(fx.http.following(), s1_a.following()));
    assert!(std::ptr::eq(fx.http.following(), s2_a.following()));

    let t1_a = s1_a.engine_transport();
    assert!(Arc::ptr_eq(&t1_a, &s1_b.engine_transport()));
    assert!(Arc::ptr_eq(&t1_a, &s1_re.engine_transport()));
    assert!(!Arc::ptr_eq(&t1_a, &s2_a.engine_transport()));

    fx.http.forget_session(&s1).await;
    let s1_after = fx.http.keeping_cookies_of(&s1);
    assert!(!Arc::ptr_eq(&t1_a, &s1_after.engine_transport()));

    fx.live.finish().await;
}

/// [`super::http_tier::PageRequestTransport::Secret`] routes `page.request`
/// through the engine's uncached transport so plaintext Secrets never read
/// from or store into the Response cache (ADRs 0033 and 0092; ticket #689).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async send_page_request over ServeFixture's cached HttpTier"
)]
#[tokio::test]
async fn secret_page_request_transport_bypasses_response_cache() {
    use super::http_tier::PageRequestTransport;
    use crate::driver::Hop;

    let fx = ServeFixture::start(false).await;
    let clock = fx.live.browser.identity.clock();
    let url = url::Url::parse("http://shop.test/ok").unwrap();

    // Two Secret requests to the same cacheable URL both hit the upstream
    // transport directly (never reading or populating the Response cache).
    let first = fx
        .http
        .send_page_request(&Hop::get(url.clone()), &clock, PageRequestTransport::Secret)
        .await
        .expect("first secret page.request succeeds");
    let second = fx
        .http
        .send_page_request(&Hop::get(url.clone()), &clock, PageRequestTransport::Secret)
        .await
        .expect("second secret page.request succeeds");
    assert_eq!(first.status, 200);
    assert_eq!(second.status, 200);
    assert_eq!(
        fx.hits.lock().len(),
        2,
        "Secret transport must bypass the Response cache on every hop"
    );

    // By contrast, Standard transport populates and replays the Response cache.
    let _ = fx
        .http
        .send_page_request(
            &Hop::get(url.clone()),
            &clock,
            PageRequestTransport::Standard,
        )
        .await
        .expect("first standard page.request populates cache");
    let _ = fx
        .http
        .send_page_request(&Hop::get(url), &clock, PageRequestTransport::Standard)
        .await
        .expect("second standard page.request replays cache");
    assert_eq!(
        fx.hits.lock().len(),
        3,
        "Standard transport hits upstream once and serves the repeat from cache"
    );

    fx.live.finish().await;
}

/// [`HttpTier::secret_hop_access`] flags `https:` and `wss:` hosts covered by
/// `tls.accept_invalid_certs` (`null` or `"any"`) on the very first hop, while
/// leaving plain `http:` and non-exception hosts clear (ADR 0042).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async HttpTier::build with LiveRun"
)]
#[tokio::test]
async fn http_tier_secret_hop_access_flags_https_and_wss_certificate_exceptions_only() {
    use serde_json::json;
    use url::Url;

    let live = LiveRun::start_with(Some(json!({
        "tls": { "accept_invalid_certs": { "certificates.test": null } }
    })))
    .await;
    let resolved = live.browser.identity.settings().unwrap().resolved();
    let tier =
        super::http_tier::HttpTier::build(None, None, &live.browser, &live.context, resolved, None)
            .await
            .expect("HttpTier::build succeeds");

    let https_expired = Url::parse("https://expired.certificates.test/api").unwrap();
    let wss_expired = Url::parse("wss://expired.certificates.test/ws").unwrap();
    let plain_http_expired = Url::parse("http://expired.certificates.test/api").unwrap();
    let https_other = Url::parse("https://canaries.test/api").unwrap();

    assert!(tier.secret_hop_access(&https_expired).tls_exception);
    assert!(tier.secret_hop_access(&wss_expired).tls_exception);
    assert!(!tier.secret_hop_access(&plain_http_expired).tls_exception);
    assert!(!tier.secret_hop_access(&https_other).tls_exception);
    assert!(!tier.secret_hop_access(&https_expired).other_code_may_read);

    drop(tier);
    live.finish().await;
}

enum PooledSourceCase {
    InheritRun,
    Fresh,
    Own(goodfetch_protocol::settings::session_source::SessionSource),
}

/// [`HttpTier::in_browser`] sets `other_code_may_read` whenever the Session's
/// effective `SessionSource` (`pooled.source` falling back to Run
/// `session.source`) is a Borrowed browser other code may read
/// (`RunningBrowser` or non-exclusive `CdpUrl`), and clears it for exclusive
/// `CdpUrl`, `SavedIdentity`, or fresh Sessions (ADR 0092).
#[rstest::rstest]
#[case::pooled_running_browser(
    None,
    PooledSourceCase::Own(goodfetch_protocol::settings::session_source::SessionSource::RunningBrowser {
        browser: goodfetch_protocol::settings::session_source::BrowserName::Chrome,
        domains: vec!["canaries.test".to_owned()],
        path: None,
    }),
    true,
)]
#[case::pooled_shared_cdp_url_default(
    None,
    PooledSourceCase::Own(goodfetch_protocol::settings::session_source::SessionSource::CdpUrl {
        url: "ws://127.0.0.1:9222/devtools/browser/abc".to_owned(),
        headers: None,
        domains: Some(vec!["canaries.test".to_owned()]),
        exclusive: None,
    }),
    true,
)]
#[case::pooled_shared_cdp_url_false(
    None,
    PooledSourceCase::Own(goodfetch_protocol::settings::session_source::SessionSource::CdpUrl {
        url: "ws://127.0.0.1:9222/devtools/browser/abc".to_owned(),
        headers: None,
        domains: Some(vec!["canaries.test".to_owned()]),
        exclusive: Some(false),
    }),
    true,
)]
#[case::pooled_exclusive_cdp_url(
    None,
    PooledSourceCase::Own(goodfetch_protocol::settings::session_source::SessionSource::CdpUrl {
        url: "ws://127.0.0.1:9222/devtools/browser/abc".to_owned(),
        headers: None,
        domains: Some(vec!["canaries.test".to_owned()]),
        exclusive: Some(true),
    }),
    false,
)]
#[case::pooled_saved_identity(
    None,
    PooledSourceCase::Own(goodfetch_protocol::settings::session_source::SessionSource::SavedIdentity {
        name: "account".to_owned(),
    }),
    false,
)]
#[case::run_running_browser_inherited(
    Some(serde_json::json!({
        "session": {
            "source": {
                "kind": "running_browser",
                "browser": "chrome",
                "domains": ["canaries.test"],
            }
        }
    })),
    PooledSourceCase::InheritRun,
    true,
)]
#[case::pooled_fresh_overrides_run_running_browser(
    Some(serde_json::json!({
        "session": {
            "source": {
                "kind": "running_browser",
                "browser": "chrome",
                "domains": ["canaries.test"],
            }
        }
    })),
    PooledSourceCase::Fresh,
    false,
)]
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async HttpTier::build with LiveRun"
)]
#[tokio::test]
async fn http_tier_in_browser_flags_borrowed_browser_other_code_may_read(
    #[case] run_settings: Option<serde_json::Value>,
    #[case] pooled_source: PooledSourceCase,
    #[case] expected: bool,
) {
    use goodfetch_engine::lease::{LeaseCheck, LeaseEnded};
    use goodfetch_page::page_value::{HeldPlace, PooledSession, ReleaseOptions};
    use url::Url;

    #[derive(Debug)]
    struct LiveLease;
    impl LeaseCheck for LiveLease {
        fn check(&self) -> Result<(), LeaseEnded> {
            Ok(())
        }
        fn withheld(&self, _ended: LeaseEnded, _method: &str) -> goodfetch_engine::CallError {
            unreachable!()
        }
    }

    let live = LiveRun::start_with(run_settings).await;
    let resolved = live.browser.identity.settings().unwrap().resolved();
    let (of_run, second_copies) = test_run_hand_over(&live);
    let hand_over = test_hand_over(&of_run, &second_copies, "req-1", 1, Arc::new(LiveLease));
    let pages: Arc<dyn goodfetch_page::page_value::BrowserPages> = Arc::new(
        CountingDocumentRequestPages::none(Arc::new(crate::sync::AtomicU64::new(0))),
    );
    let base =
        super::http_tier::HttpTier::build(None, None, &live.browser, &live.context, resolved, None)
            .await
            .expect("HttpTier::build succeeds");
    let pooled = PooledSession {
        id: session("s-browser-fetch"),
        source: match pooled_source {
            PooledSourceCase::InheritRun => None,
            PooledSourceCase::Fresh => Some(None),
            PooledSourceCase::Own(source) => Some(Some(source)),
        },
        source_origin: None,
        address_ordinal: None,
        proxy_kind: None,
        place: HeldPlace::default(),
        local_cdp: None,
    };
    let in_browser = base.in_browser(
        pages,
        &live.browser.identity,
        &pooled,
        &hand_over,
        &live.context,
        ReleaseOptions::default(),
    );
    let url = Url::parse("https://canaries.test/api").unwrap();
    assert_eq!(
        in_browser.secret_hop_access(&url).other_code_may_read,
        expected
    );
    drop((in_browser, base, hand_over, of_run, second_copies));
    live.finish().await;
}

/// Both [`HttpTier::secret_page_request_transport`] and
/// [`HttpTier::secret_hop_transport`] preserve a Session's [`WithLocale`]
/// `Accept-Language` override when `fetch.backend` is configured (ADR 0021).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async HttpTier::build with LiveRun"
)]
#[tokio::test]
async fn secret_transports_preserve_session_locale_when_fetch_backend_is_configured() {
    use goodfetch_engine::browser_cache::BuildPlatform;
    use goodfetch_page::document_request::DocumentRequest;
    use goodfetch_page::page_value::BrowserPages;
    use serde_json::json;
    use url::Url;

    let live = LiveRun::start_with(Some(json!({
        "fetch": { "backend": "stub-backend" }
    })))
    .await;
    let resolved = live.browser.identity.settings().unwrap().resolved();
    let doc = DocumentRequest::of_build("141.0.7390.54-linux64", BuildPlatform::LinuxX64).unwrap();
    let pages: Arc<dyn BrowserPages> = Arc::new(CountingDocumentRequestPages {
        calls: Arc::new(crate::sync::AtomicU64::new(0)),
        document: Some(doc),
    });
    let tier = super::http_tier::HttpTier::build(
        Some(&pages),
        None,
        &live.browser,
        &live.context,
        resolved,
        None,
    )
    .await
    .expect("HttpTier::build succeeds");
    assert!(tier.has_backend());

    let sid = session("s-fr-backend");
    let session_tier = tier
        .of_session(&sid, None, None, Some("fr-FR"))
        .expect("of_session succeeds")
        .keeping_cookies_of(&sid);

    let url = Url::parse("https://canaries.test/api").unwrap();
    let page_req_transport = session_tier.secret_page_request_transport();
    assert_eq!(
        page_req_transport.presents(&url).get("accept-language"),
        Some("fr-FR"),
        "secret_page_request_transport must preserve Session WithLocale when fetch.backend is set"
    );
    let serve_transport = session_tier.engine_transport();
    let hop_transport = session_tier.secret_hop_transport(&serve_transport);
    assert_eq!(
        hop_transport.presents(&url).get("accept-language"),
        Some("fr-FR"),
        "secret_hop_transport must preserve Session WithLocale when fetch.backend is set"
    );
    assert_eq!(
        serve_transport.presents(&url).get("accept-language"),
        Some("fr-FR"),
        "engine_transport must preserve Session WithLocale when fetch.backend is set"
    );

    drop((
        hop_transport,
        serve_transport,
        page_req_transport,
        session_tier,
        tier,
    ));
    live.finish().await;
}

async fn live_backend_tier() -> (LiveRun, super::http_tier::HttpTier) {
    use goodfetch_engine::browser_cache::BuildPlatform;
    use goodfetch_page::document_request::DocumentRequest;
    use goodfetch_page::page_value::BrowserPages;
    use serde_json::json;

    let live = LiveRun::start_with(Some(json!({
        "fetch": { "backend": "stub-backend" }
    })))
    .await;
    let resolved = live.browser.identity.settings().unwrap().resolved();
    let doc = DocumentRequest::of_build("141.0.7390.54-linux64", BuildPlatform::LinuxX64).unwrap();
    let pages: Arc<dyn BrowserPages> = Arc::new(CountingDocumentRequestPages {
        calls: Arc::new(crate::sync::AtomicU64::new(0)),
        document: Some(doc),
    });
    let tier = super::http_tier::HttpTier::build(
        Some(&pages),
        None,
        &live.browser,
        &live.context,
        resolved,
        None,
    )
    .await
    .expect("HttpTier::build succeeds");
    assert!(tier.has_backend());
    (live, tier)
}

#[derive(Debug)]
struct StaticLiveLease;

impl goodfetch_engine::lease::LeaseCheck for StaticLiveLease {
    fn check(&self) -> Result<(), goodfetch_engine::lease::LeaseEnded> {
        Ok(())
    }

    fn withheld(
        &self,
        _ended: goodfetch_engine::lease::LeaseEnded,
        _method: &str,
    ) -> goodfetch_engine::CallError {
        unreachable!()
    }
}

/// Calling [`HttpTier::of_session`] with `locale: None` on a tier carrying a
/// prior Session `Accept-Language` override and `fetch.backend` clears
/// `Accept-Language` across ordinary, secret, attempt-bound, `without_backend`,
/// and engine transports (spec #5181 / #5183).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async HttpTier::build with LiveRun"
)]
#[tokio::test]
async fn backend_http_tier_clears_locale_on_none() {
    use goodfetch_engine::lease::LeaseCheck;
    use goodfetch_engine::settings::Values;
    use url::Url;

    let (live, tier) = live_backend_tier().await;
    let sid = session("s-backend-clear");
    let lease: Arc<dyn LeaseCheck> = Arc::new(StaticLiveLease);
    let label_values = Values::default();
    let url = Url::parse("https://canaries.test/api").unwrap();
    let default_lang = tier
        .engine_transport()
        .presents(&url)
        .get("accept-language")
        .expect("default browser document request presents Accept-Language")
        .to_owned();
    assert_ne!(default_lang, "fr-FR");

    let cleared = tier
        .of_session(&sid, None, None, Some("fr-FR"))
        .unwrap()
        .keeping_cookies_of(&sid)
        .with_attempt(lease, &label_values)
        .of_session(&sid, None, None, None)
        .unwrap();

    let (deferred, _) = cleared.deferred_transport(cleared.following());
    let engine = cleared.engine_transport();
    let secret_pr = cleared.secret_page_request_transport();
    let secret_hop = cleared.secret_hop_transport(&engine);
    let no_backend = cleared.without_backend();
    assert!(!no_backend.has_backend());
    let assert_default_locale = |transport: &dyn crate::driver::Transport, label: &str| {
        assert_eq!(
            transport.presents(&url).get("accept-language"),
            Some(default_lang.as_str()),
            "{label} must revert Accept-Language to the default"
        );
    };
    assert_default_locale(deferred.as_ref(), "deferred");
    assert_default_locale(engine.as_ref(), "engine");
    assert_default_locale(secret_pr.as_ref(), "secret_page_request");
    assert_default_locale(secret_hop.as_ref(), "secret_hop");
    assert_default_locale(no_backend.engine_transport().as_ref(), "without_backend");

    drop((no_backend, cleared, tier));
    live.finish().await;
}

/// Builder call order of `of_session`, `keeping_cookies_of`,
/// `with_warc_capture`, `with_attempt`, and `without_backend` yields identical
/// transport composition, and distinct `with_attempt` bindings invalidate the
/// cached per-Session `WithJar` chain (spec #5181 / #5183).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async HttpTier::build with LiveRun"
)]
#[tokio::test]
async fn backend_http_tier_is_builder_order_invariant_and_invalidates_per_attempt() {
    use goodfetch_engine::lease::LeaseCheck;
    use goodfetch_engine::mask::Masks;
    use goodfetch_engine::settings::Values;
    use goodfetch_protocol::foxhound::warc::WarcContent;
    use url::Url;

    let (live, tier) = live_backend_tier().await;
    let sid = session("s-backend-order");
    let lease: Arc<dyn LeaseCheck> = Arc::new(StaticLiveLease);
    let label_values = Values::default();
    let url = Url::parse("https://canaries.test/api").unwrap();
    let masks = Masks::new();
    let cap = warc_capture(WarcContent::All, &masks, live.browser.identity.clock());

    let order_a = tier
        .of_session(&sid, None, None, Some("de-DE"))
        .unwrap()
        .keeping_cookies_of(&sid)
        .with_warc_capture(cap.clone())
        .with_attempt(Arc::clone(&lease), &label_values)
        .without_backend();
    let order_b = tier
        .without_backend()
        .with_attempt(Arc::clone(&lease), &label_values)
        .with_warc_capture(cap)
        .keeping_cookies_of(&sid)
        .of_session(&sid, None, None, Some("de-DE"))
        .unwrap();
    assert!(!order_a.has_backend());
    assert!(!order_b.has_backend());
    assert_eq!(
        order_a
            .engine_transport()
            .presents(&url)
            .get("accept-language"),
        Some("de-DE")
    );
    assert_eq!(
        order_b
            .engine_transport()
            .presents(&url)
            .get("accept-language"),
        Some("de-DE")
    );

    let attempt_1 = tier
        .of_session(&sid, None, None, Some("de-DE"))
        .unwrap()
        .keeping_cookies_of(&sid)
        .with_attempt(Arc::clone(&lease), &label_values);
    let attempt_2 = tier
        .of_session(&sid, None, None, Some("de-DE"))
        .unwrap()
        .keeping_cookies_of(&sid)
        .with_attempt(lease, &label_values);
    assert!(!Arc::ptr_eq(
        &attempt_1.deferred_transport(attempt_1.following()).0,
        &attempt_2.deferred_transport(attempt_2.following()).0
    ));

    drop((attempt_1, attempt_2, order_a, order_b, tier));
    live.finish().await;
}

/// Send-level verification that `SecretCrawlDocument` and
/// `PageRequestTransport::Secret` bypass a configured `fetch.backend` while
/// preserving Session `Accept-Language`, Session cookies, and Response
/// recording replay when `replaying()` is true, and that `SiteFile` /
/// `BypassBackend` hops do not evict the Session's cached backend `WithJar`
/// chain (spec #5181 / #5183).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async HttpTier sends with LiveRun and WARC replay"
)]
#[tokio::test]
async fn secret_hops_skip_configured_fetch_backend_and_preserve_replay() {
    use bytes::Bytes;
    use goodfetch_engine::browser_cache::BuildPlatform;
    use goodfetch_engine::deadline::Deadline;
    use goodfetch_engine::mask::Masks;
    use goodfetch_engine::response_limits::Limits;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_page::document_request::DocumentRequest;
    use goodfetch_page::page_value::BrowserPages;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::foxhound::provenance::ResponseOrigin;
    use goodfetch_protocol::response_limits::DEFAULT_MAX_DECOMPRESSION_RATIO;
    use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_FIRST_BYTE, TIMEOUT_NAVIGATION};
    use serde_json::json;
    use url::Url;

    use super::http_tier::{HopPurpose, HttpTier, PageRequestTransport};
    use crate::driver::{Body, FetchBounds, Hop, Reuse, Sending, Sent, Transport, fetch};
    use crate::headers::Headers;

    struct StaticBody(Option<Bytes>);

    impl Body for StaticBody {
        fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
            let chunk = self.0.take();
            Box::pin(async move { Ok(chunk) })
        }
    }

    #[derive(Clone, Debug)]
    struct SeenRequest {
        path: String,
        accept_language: Option<String>,
        cookie: Option<String>,
    }

    struct RecordingSite {
        seen: Arc<crate::sync::Mutex<Vec<SeenRequest>>>,
    }

    impl Transport for RecordingSite {
        fn tier(&self) -> FetchTier {
            FetchTier::Http
        }

        fn send<'a>(&'a self, hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
            let path = hop.url.path().to_owned();
            let accept_language = hop.headers.get("accept-language").map(str::to_owned);
            let cookie = hop.headers.get("cookie").map(str::to_owned);
            self.seen.lock().push(SeenRequest {
                path: path.clone(),
                accept_language,
                cookie,
            });
            let mut headers = Headers::new();
            headers.push("content-type", "text/plain");
            if path == "/set-cookie" {
                headers.push("set-cookie", "sid=secret-live; Path=/");
            }
            Box::pin(async move {
                Ok(Sent {
                    status: 200,
                    headers,
                    body: Box::new(StaticBody(Some(Bytes::from_static(b"live-ok")))),
                    reused: false,
                    decoded: false,
                    certificate_exception: None,
                    custom_tls: false,
                    origin: None,
                    forwarded: false,
                })
            })
        }

        fn presents(&self, _url: &Url) -> Headers {
            let mut headers = Headers::new();
            headers.push("accept-language", "en-US");
            headers
        }
    }

    const SECRET_REPLAY_WARC: &str = concat!(
        "WARC/1.1\r\n",
        "WARC-Type: warcinfo\r\n",
        "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000011>\r\n",
        "WARC-Date: 2026-01-05T09:00:00Z\r\n",
        "Content-Type: application/warc-fields\r\n",
        "Content-Length: 23\r\n\r\n",
        "software: goodfetch/0.1\r\n\r\n",
        "WARC/1.1\r\n",
        "WARC-Type: response\r\n",
        "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000012>\r\n",
        "WARC-Date: 2026-01-05T09:00:01Z\r\n",
        "WARC-Target-URI: https://cache.test/page\r\n",
        "Content-Type: application/http; msgtype=response\r\n",
        "Content-Length: 55\r\n\r\n",
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<p>warc</p>\r\n\r\n",
    );

    let bounds = FetchBounds {
        first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, 30_000, SettingsLayer::Run),
        navigation: Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Run),
        limits: Limits::default(),
    };

    // 1. Live mode with configured `fetch.backend`: non-secret hops hit the
    //    backend (failing on nonexistent plugin), while Secret hops bypass it
    //    and preserve Session locale and cookies.
    let live = LiveRun::start_with(Some(json!({
        "fetch": { "backend": "nonexistent-backend" }
    })))
    .await;
    let resolved = live.browser.identity.settings().unwrap().resolved();
    let doc = DocumentRequest::of_build("141.0.7390.54-linux64", BuildPlatform::LinuxX64).unwrap();
    let pages: Arc<dyn BrowserPages> = Arc::new(CountingDocumentRequestPages {
        calls: Arc::new(crate::sync::AtomicU64::new(0)),
        document: Some(doc),
    });
    let mut tier = HttpTier::build(
        Some(&pages),
        None,
        &live.browser,
        &live.context,
        resolved,
        None,
    )
    .await
    .expect("HttpTier::build succeeds");
    assert!(tier.has_backend());
    assert!(!tier.replaying());

    let seen = Arc::new(crate::sync::Mutex::new(Vec::new()));
    tier.with_test_transport(Arc::new(RecordingSite {
        seen: Arc::clone(&seen),
    }));
    let sid = session("s-secret-backend");
    let session_tier = tier
        .of_session(&sid, None, None, Some("fr-FR"))
        .unwrap()
        .keeping_cookies_of(&sid);
    let clock = live.browser.identity.clock();

    // Interleaving `SiteFile` and `BypassBackend` does not evict the cached
    // backend `WithJar` chain for `Ordinary` hops.
    let ordinary_before = session_tier.resolve_transport(HopPurpose::Ordinary);
    let _site_file = session_tier.engine_transport();
    let _bypass = session_tier
        .resolve_transport(HopPurpose::PageRequest(PageRequestTransport::BypassBackend));
    let ordinary_after = session_tier.resolve_transport(HopPurpose::Ordinary);
    assert!(
        Arc::ptr_eq(&ordinary_before, &ordinary_after),
        "SiteFile and BypassBackend must not evict cached backend WithJar chain"
    );

    let set_cookie_url = Url::parse("https://canaries.test/set-cookie").unwrap();
    let check_url = Url::parse("https://canaries.test/secret").unwrap();

    // Non-secret hops attempt the configured backend and fail without reaching site.
    assert!(
        session_tier
            .fetch_hop(&Hop::get(check_url.clone()), &clock)
            .await
            .is_err(),
        "ordinary hop must invoke configured fetch.backend"
    );
    assert!(
        session_tier
            .send_page_request(
                &Hop::get(check_url.clone()),
                &clock,
                PageRequestTransport::Standard,
            )
            .await
            .is_err(),
        "Standard page.request must invoke configured fetch.backend"
    );
    assert!(
        seen.lock().is_empty(),
        "non-secret backend failures must not fall through to direct site transport"
    );

    // Secret `page.request` and `SecretCrawlDocument` bypass backend and share
    // Session locale + cookies.
    let secret_pr = session_tier
        .send_page_request(
            &Hop::get(set_cookie_url),
            &clock,
            PageRequestTransport::Secret,
        )
        .await
        .expect("Secret page.request must bypass configured fetch.backend");
    assert_eq!(secret_pr.status, 200);
    assert_eq!(secret_pr.body.as_ref(), b"live-ok");

    let serve_transport = session_tier.engine_transport();
    let secret_hop = session_tier.secret_hop_transport(&serve_transport);
    let secret_doc = fetch(secret_hop.as_ref(), &Hop::get(check_url), &bounds, &clock)
        .await
        .expect("SecretCrawlDocument must bypass configured fetch.backend");
    assert_eq!(secret_doc.status, 200);
    assert_eq!(secret_doc.body.as_ref(), b"live-ok");

    let recorded = seen.lock().clone();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].path, "/set-cookie");
    assert_eq!(recorded[0].accept_language.as_deref(), Some("fr-FR"));
    assert_eq!(recorded[1].path, "/secret");
    assert_eq!(recorded[1].accept_language.as_deref(), Some("fr-FR"));
    assert_eq!(recorded[1].cookie.as_deref(), Some("sid=secret-live"));

    drop((
        secret_hop,
        serve_transport,
        ordinary_before,
        ordinary_after,
        session_tier,
        tier,
    ));
    live.finish().await;

    // 2. Replaying mode with configured `fetch.backend`: both Secret hops
    //    answer from the Response recording with zero live hits and zero
    //    backend invocations.
    let replay_live = LiveRun::start_with(Some(json!({
        "fetch": { "backend": "nonexistent-backend" }
    })))
    .await;
    let warc_file = replay_live.env.folder().join("secret-replay.warc");
    std::fs::write(&warc_file, SECRET_REPLAY_WARC.as_bytes()).unwrap();
    let warc_path = warc_file.to_string_lossy().into_owned();
    let replay_owner = TaskOwner::root(BlockingPolicy::Inline);
    let replayed = replay_live
        .engine
        .recordings()
        .open_replay(
            &warc_path,
            Masks::new(),
            DEFAULT_MAX_DECOMPRESSION_RATIO,
            &replay_owner,
        )
        .await
        .expect("open_replay succeeds");
    replay_live
        .engine
        .recordings()
        .attach(replay_live.browser.identity.id().clone(), replayed);

    let replay_resolved = replay_live.browser.identity.settings().unwrap().resolved();
    let mut replay_tier = HttpTier::build(
        Some(&pages),
        None,
        &replay_live.browser,
        &replay_live.context,
        replay_resolved,
        None,
    )
    .await
    .expect("replaying HttpTier::build succeeds");
    assert!(replay_tier.has_backend());
    assert!(replay_tier.replaying());

    let replay_seen = Arc::new(crate::sync::Mutex::new(Vec::new()));
    replay_tier.with_test_transport(Arc::new(RecordingSite {
        seen: Arc::clone(&replay_seen),
    }));
    let replay_sid = session("s-secret-replay");
    let replay_session = replay_tier
        .of_session(&replay_sid, None, None, Some("fr-FR"))
        .unwrap()
        .keeping_cookies_of(&replay_sid);
    let replay_clock = replay_live.browser.identity.clock();
    let recorded_url = Url::parse("https://cache.test/page").unwrap();

    let replayed_pr = replay_session
        .send_page_request(
            &Hop::get(recorded_url.clone()),
            &replay_clock,
            PageRequestTransport::Secret,
        )
        .await
        .expect("replaying Secret page.request succeeds without backend");
    assert_eq!(replayed_pr.body.as_ref(), b"<p>warc</p>");
    assert!(matches!(
        replayed_pr.origin,
        Some(ResponseOrigin::ResponseRecording { .. })
    ));

    let replay_serve = replay_session.engine_transport();
    let replay_secret_hop = replay_session.secret_hop_transport(&replay_serve);
    let replayed_doc = fetch(
        replay_secret_hop.as_ref(),
        &Hop::get(recorded_url),
        &bounds,
        &replay_clock,
    )
    .await
    .expect("replaying SecretCrawlDocument succeeds without backend");
    assert_eq!(replayed_doc.body.as_ref(), b"<p>warc</p>");
    assert!(matches!(
        replayed_doc.origin,
        Some(ResponseOrigin::ResponseRecording { .. })
    ));
    assert!(
        replay_seen.lock().is_empty(),
        "replaying secret hops must not hit live transport"
    );

    drop((replay_secret_hop, replay_serve, replay_session, replay_tier));
    replay_live.finish().await;
}

/// [`HttpTier::in_browser`] excludes Response caching, cookie jars, locale
/// overrides, and Fetch backends while preserving `other_code_may_read` and
/// WARC capture regardless of `with_warc_capture` call order (spec #5181 / #5183).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async HttpTier::in_browser with ServeFixture"
)]
#[tokio::test]
async fn in_browser_excludes_cache_cookies_and_backend_while_preserving_warc_and_guard() {
    use goodfetch_engine::lease::{LeaseCheck, LeaseEnded};
    use goodfetch_engine::mask::Masks;
    use goodfetch_page::page_value::{HeldPlace, PooledSession, ReleaseOptions};
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::foxhound::warc::WarcContent;
    use goodfetch_protocol::settings::session_source::{BrowserName, SessionSource};
    use url::Url;

    #[derive(Debug)]
    struct LiveLease;
    impl LeaseCheck for LiveLease {
        fn check(&self) -> Result<(), LeaseEnded> {
            Ok(())
        }
        fn withheld(&self, _ended: LeaseEnded, _method: &str) -> goodfetch_engine::CallError {
            unreachable!()
        }
    }

    let fx = ServeFixture::start(false).await;
    let (of_run, second_copies) = test_run_hand_over(&fx.live);
    let hand_over = test_hand_over(&of_run, &second_copies, "req-bf", 1, Arc::new(LiveLease));
    let pages: Arc<dyn goodfetch_page::page_value::BrowserPages> = Arc::new(
        CountingDocumentRequestPages::none(Arc::new(crate::sync::AtomicU64::new(0))),
    );
    let sid = session("s-in-browser-exclusions");
    let pooled = PooledSession {
        id: sid.clone(),
        source: Some(Some(SessionSource::RunningBrowser {
            browser: BrowserName::Chrome,
            domains: vec!["shop.test".to_owned()],
            path: None,
        })),
        source_origin: None,
        address_ordinal: None,
        proxy_kind: None,
        place: HeldPlace::default(),
        local_cdp: None,
    };
    let masks = Masks::new();
    let cap_before = warc_capture(WarcContent::All, &masks, fx.live.browser.identity.clock());
    let cap_after = warc_capture(WarcContent::All, &masks, fx.live.browser.identity.clock());

    let prepared = fx
        .http
        .of_session(&sid, None, None, Some("fr-FR"))
        .unwrap()
        .keeping_cookies_of(&sid);
    let warc_then_browser = prepared.with_warc_capture(cap_before).in_browser(
        Arc::clone(&pages),
        &fx.live.browser.identity,
        &pooled,
        &hand_over,
        &fx.live.context,
        ReleaseOptions::default(),
    );
    let browser_then_warc = prepared
        .in_browser(
            pages,
            &fx.live.browser.identity,
            &pooled,
            &hand_over,
            &fx.live.context,
            ReleaseOptions::default(),
        )
        .with_warc_capture(cap_after);

    let url = Url::parse("https://shop.test/ok").unwrap();
    let assert_in_browser_invariants = |tier: &super::HttpTier| {
        assert!(!tier.has_backend());
        assert!(!tier.replaying());
        assert_eq!(tier.sent_on(FetchTier::Http), FetchTier::BrowserFetch);
        assert!(tier.secret_hop_access(&url).other_code_may_read);
        assert_eq!(tier.engine_transport().presents(&url).get("cookie"), None);
        assert_eq!(
            tier.engine_transport()
                .presents(&url)
                .get("accept-language"),
            None
        );
        // `deferred_transport` and `engine_transport` share the single `WarcTap`.
        let (deferred, _) = tier.deferred_transport(tier.following());
        assert!(Arc::ptr_eq(&tier.engine_transport(), &deferred));
    };
    assert_in_browser_invariants(&warc_then_browser);
    assert_in_browser_invariants(&browser_then_warc);

    drop((
        warc_then_browser,
        browser_then_warc,
        prepared,
        hand_over,
        of_run,
        second_copies,
    ));
    fx.live.finish().await;
}

fn warc_run_tier() -> (super::HttpTier, crate::driver::FetchBounds) {
    use bytes::Bytes;
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::foxhound::fetch::FetchTier;

    use crate::driver::{Hop, Reuse, Sending, Sent, Transport};
    use crate::headers::Headers;

    struct OkTransport;

    impl Transport for OkTransport {
        fn tier(&self) -> FetchTier {
            FetchTier::Http
        }

        fn send<'a>(&'a self, _hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
            let mut headers = Headers::new();
            headers.push("content-type", "text/plain");
            Box::pin(async move {
                Ok(Sent {
                    status: 200,
                    headers,
                    body: Box::new(TestBody(Some(Bytes::from_static(b"ok")))),
                    reused: false,
                    decoded: false,
                    certificate_exception: None,
                    custom_tls: false,
                    origin: None,
                    forwarded: false,
                })
            })
        }
    }

    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let (mut run_tier, bounds) = loopback_browser_run_tier(&resolved);
    run_tier.with_test_transport(Arc::new(OkTransport));
    (run_tier, bounds)
}

fn warc_capture(
    content: goodfetch_protocol::foxhound::warc::WarcContent,
    masks: &goodfetch_engine::mask::Masks,
    clock: Clock,
) -> crate::warc::WarcCapture {
    use goodfetch_engine::mask::Redaction;
    use goodfetch_engine::sync::StateOwner;

    crate::warc::WarcCapture::new(
        content,
        masks.for_run(Redaction::On),
        clock,
        StateOwner::new(|| {}),
    )
}

/// [`HttpTier::with_warc_capture`] and [`HttpTier::deferred_transport`] share
/// the run-level `Arc<HttpTierConfig>`, preserve cached `WithJar` reuse when
/// WARC captures documents only, and never double-wrap `WarcTap` when
/// `warc.content` is `all` or replaced (ADRs 0105 and 0122; issue #5016).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async fetch over an in-memory transport"
)]
#[tokio::test]
async fn with_warc_capture_and_deferred_transport_avoid_double_wrapping() {
    use goodfetch_engine::mask::Masks;
    use goodfetch_protocol::foxhound::warc::WarcContent;
    use url::Url;

    use crate::driver::{Hop, fetch};

    let (run_tier, bounds) = warc_run_tier();
    let s1 = session("s-warc-1");
    let clock = Clock::system();
    let masks = Masks::new();
    let hop = Hop::get(Url::parse("http://127.0.0.1/doc").unwrap());
    let session_tier = run_tier.keeping_cookies_of(&s1);
    let cached_with_jar = session_tier.deferred_transport(session_tier.following()).0;

    // `WarcContent::Documents`: non-document `engine_transport` reuses the
    // cached `WithJar` directly; `deferred_transport` wraps it once.
    let docs_capture = warc_capture(WarcContent::Documents, &masks, clock);
    let docs_tier = session_tier.with_warc_capture(docs_capture.clone());
    assert!(std::ptr::eq(run_tier.following(), docs_tier.following()));
    assert!(Arc::ptr_eq(&cached_with_jar, &docs_tier.engine_transport()));
    docs_tier.fetch_hop(&hop, &clock).await.unwrap();
    assert_eq!(docs_capture.take().len(), 0);
    let (docs_deferred, _) = docs_tier.deferred_transport(docs_tier.following());
    fetch(docs_deferred.as_ref(), &hop, &bounds, &clock)
        .await
        .unwrap();
    assert_eq!(docs_capture.take().len(), 1);

    // `WarcContent::All`: `transport` is already wrapped once, so
    // `deferred_transport` reuses it without double-capturing.
    let all_capture = warc_capture(WarcContent::All, &masks, clock);
    let all_tier = session_tier.with_warc_capture(all_capture.clone());
    assert!(std::ptr::eq(run_tier.following(), all_tier.following()));
    let (all_deferred, _) = all_tier.deferred_transport(all_tier.following());
    assert!(Arc::ptr_eq(&all_tier.engine_transport(), &all_deferred));
    fetch(all_deferred.as_ref(), &hop, &bounds, &clock)
        .await
        .unwrap();
    assert_eq!(all_capture.take().len(), 1);

    // Replacing an existing `All` capture unwraps the previous `WarcTap` so the
    // old capture records nothing and the replacement records exactly once.
    let replacement = warc_capture(WarcContent::All, &masks, clock);
    let replaced_tier = all_tier.with_warc_capture(replacement.clone());
    replaced_tier.fetch_hop(&hop, &clock).await.unwrap();
    assert_eq!(all_capture.take().len(), 0);
    assert_eq!(replacement.take().len(), 1);
}

#[rstest::rstest]
#[case::ordinary_hop(false, 0)]
#[case::document_on_the_secret_transport(true, 1)]
fn narrowing_warc_capture_to_documents_replaces_the_previous_capture(
    #[case] via_secret_transport: bool,
    #[case] expected_documents: usize,
) {
    use goodfetch_engine::mask::Masks;
    use goodfetch_protocol::foxhound::warc::WarcContent;
    use url::Url;

    use crate::driver::{Hop, fetch};

    goodfetch_test_support::runtime().block_on(async {
        let (run_tier, bounds) = warc_run_tier();
        let clock = Clock::system();
        let masks = Masks::new();
        let hop = Hop::get(Url::parse("http://127.0.0.1/doc").unwrap());
        let all_capture = warc_capture(WarcContent::All, &masks, clock);
        let docs_capture = warc_capture(WarcContent::Documents, &masks, clock);
        let narrowed = run_tier
            .keeping_cookies_of(&session("s-warc-1"))
            .with_warc_capture(all_capture.clone())
            .with_warc_capture(docs_capture.clone());

        if via_secret_transport {
            let secret = narrowed.secret_hop_transport(&narrowed.engine_transport());
            fetch(secret.as_ref(), &hop, &bounds, &clock).await.unwrap();
        } else {
            narrowed.fetch_hop(&hop, &clock).await.unwrap();
        }

        assert_eq!(all_capture.take().len(), 0);
        assert_eq!(docs_capture.take().len(), expected_documents);
    });
}

/// Answers TCP DNS `A` queries over `listener` with `127.0.0.1` and empty
/// `NOERROR` for other record types so loopback `AddressCheck` tests stay offline.
#[expect(
    clippy::disallowed_types,
    reason = "loopback test fixture TCP DNS stub verifying SessionUpstream isolation (ADR 0060)"
)]
async fn serve_loopback_dns(listener: tokio::net::TcpListener) -> ! {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            std::future::pending::<()>().await;
            unreachable!();
        };
        let mut len_buf = [0u8; 2];
        if stream.read_exact(&mut len_buf).await.is_err() {
            continue;
        }
        let len = usize::from(u16::from_be_bytes(len_buf));
        let mut buf = vec![0u8; len];
        if stream.read_exact(&mut buf).await.is_err() || len < 12 {
            continue;
        }
        let mut offset = 12;
        while offset < len && buf[offset] != 0 {
            offset += 1 + usize::from(buf[offset]);
        }
        if offset + 5 > len {
            continue;
        }
        let qtype = u16::from_be_bytes([buf[offset + 1], buf[offset + 2]]);
        let qend = offset + 5;
        let mut reply = Vec::with_capacity(qend + 16);
        reply.extend_from_slice(&buf[..2]);
        reply.extend_from_slice(&[0x81, 0x80, 0x00, 0x01]);
        if qtype == 1 {
            reply.extend_from_slice(&[0x00, 0x01, 0x00, 0x00, 0x00, 0x00]);
            reply.extend_from_slice(&buf[12..qend]);
            reply.extend_from_slice(&[
                0xc0, 0x0c, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x3c, 0x00, 0x04, 127, 0, 0,
                1,
            ]);
        } else {
            reply.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
            reply.extend_from_slice(&buf[12..qend]);
        }
        if let Ok(reply_len) = u16::try_from(reply.len()) {
            let _ = stream.write_all(&reply_len.to_be_bytes()).await;
            let _ = stream.write_all(&reply).await;
        }
    }
}

/// A Session bound to its own [`LocalSource`] overrides [`HttpTier::address_check`]
/// and [`HttpTier::bridge_upstream`] via `SessionUpstream` without mutating
/// `HttpTierConfig`'s default seen by the Run tier or sibling Sessions (ADR 0044;
/// issue #5016).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives async loopback DNS/TCP isolation assertions"
)]
#[expect(
    clippy::disallowed_types,
    reason = "loopback test fixture listeners verifying SessionUpstream isolation (ADR 0060)"
)]
#[tokio::test]
async fn session_local_source_upstream_overrides_are_isolated_from_sibling_and_run_defaults() {
    use std::net::{IpAddr, Ipv6Addr};
    use std::time::Duration;

    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_protocol::catalog::Product;
    use tokio::net::TcpListener;
    use url::Url;

    use super::HttpTier;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tcp_port = listener.local_addr().unwrap().port();
    let dns_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dns_addr = dns_listener.local_addr().unwrap();

    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let mut cfg = config();
    cfg.egress = Policy::new(&["*"], &[] as &[&str])
        .unwrap()
        .with_private_ranges(&["127.0.0.1"])
        .unwrap();
    cfg.resolver = ResolverConfiguration::name_servers([dns_addr]).into();
    // IPv4-only Run default keeps Route::LocalAddress active on every OS.
    cfg.local = Some(LocalSource {
        ipv4: Some(Ipv4Addr::LOCALHOST),
        ipv6: None,
        interface: None,
    });
    let (run_tier, _bounds) = HttpTier::with_config(&resolved, cfg, None);

    let s_override_id = session("s-upstream-override");
    let s_default_id = session("s-upstream-default");
    let ipv6_only = LocalSource {
        ipv4: None,
        ipv6: Some(Ipv6Addr::LOCALHOST),
        interface: None,
    };

    let s_override = run_tier
        .of_session(&s_override_id, None, Some(&ipv6_only), None)
        .unwrap();
    let s_default = run_tier
        .of_session(&s_default_id, None, None, None)
        .unwrap();
    assert!(std::ptr::eq(run_tier.following(), s_override.following()));
    assert!(std::ptr::eq(run_tier.following(), s_default.following()));

    let clock = Clock::system();
    let url = Url::parse("http://isolated.test/").unwrap();
    let deadline = Duration::from_secs(1);
    let ipv4_target = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
    let expected_v4 = Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);

    let assertions = async {
        // `s_override` (IPv6-only `LocalSource`) drops the IPv4 name server and
        // skips IPv4 TCP targets, while `s_default` and `run_tier` continue
        // using `HttpTierConfig`'s IPv4 default (including after `keeping_cookies_of`).
        let s_override_cookies = s_override.keeping_cookies_of(&s_override_id);
        let s_default_cookies = s_default.keeping_cookies_of(&s_default_id);
        for tier in [&s_override, &s_override_cookies] {
            assert_eq!(tier.address_check().connectable(&url).await, Err(None));
            assert!(
                tier.bridge_upstream()
                    .connect_tcp(&ipv4_target, tcp_port, &clock, deadline)
                    .await
                    .is_none()
            );
        }
        for tier in [&s_default, &s_default_cookies, &run_tier] {
            assert_eq!(tier.address_check().connectable(&url).await, expected_v4);
            assert!(
                tier.bridge_upstream()
                    .connect_tcp(&ipv4_target, tcp_port, &clock, deadline)
                    .await
                    .is_some()
            );
        }
        run_tier.forget_session(&s_override_id).await;
        run_tier.forget_session(&s_default_id).await;
    };

    tokio::select! {
        biased;
        () = assertions => {}
        _ = serve_loopback_dns(dns_listener) => {}
    }
    drop(listener);
}

/// When a mandatory proxy Permit cannot be acquired during `HttpTier::robots_txt`,
/// `HttpTier::robots_txt` returns `Answer::Withheld` (zero proxy hits, never
/// `Answer::Unreachable`), `SitePreferences` returns `NotAllowed::Withheld`
/// (never `RefusedBy::UnreachableRobotsTxt` / `SkipReason::RobotsTxt`), and
/// `RobotsTxtCopies` never caches the transient local withholding (#4904).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives in-memory HttpTier + SitePreferences with loopback proxy listener"
)]
#[expect(
    clippy::disallowed_types,
    reason = "loopback TcpListener asserts zero connections reached the proxy (ADR 0060)"
)]
#[tokio::test]
async fn http_tier_robots_txt_withheld_proxy_permit_preserves_local_failure_without_caching() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::Home;
    use goodfetch_engine::politeness::{
        PolitenessOptions, PolitenessTables, RunPoliteness, RunPolitenessParts, SharedPoliteness,
        SharedPolitenessParts,
    };
    use goodfetch_engine::robots_txt::Answer;
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;
    use goodfetch_protocol::settings::SettingsLayer;
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use url::Url;

    use super::HttpTier;
    use crate::site_preferences::{NotAllowed, Request, RobotsTxtCopies, SitePreferences};

    let live = LiveRun::start().await;
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&proxy_hits);
    let proxy_task = tokio::spawn(async move {
        while proxy_listener.accept().await.is_ok() {
            hits_c.fetch_add(1, Ordering::SeqCst);
        }
    });

    // Broken Politeness store path -> SessionProxy opens in `OpenFailed`.
    let broken_dir = live.env.home().join("robots-txt-broken-store");
    std::fs::create_dir_all(&broken_dir).unwrap();
    let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let tables = PolitenessTables {
        name: "goodfetch-page",
        statements: &["CREATE TABLE IF NOT EXISTS proxy_limits (
            key TEXT NOT NULL PRIMARY KEY,
            ready_at INTEGER,
            backoff INTEGER,
            ceiling INTEGER,
            ceiling_changed_at INTEGER,
            last_start INTEGER
        ) STRICT"],
        prepared: &[],
    };
    let home = Home::new(live.env.home().to_path_buf());
    let secrets = goodfetch_engine::secrets::Secrets::new(
        goodfetch_engine::secrets::Carried {
            environment: std::collections::BTreeMap::new(),
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: home.clone(),
            entropy: Entropy::seeded(1),
        },
        Arc::new(goodfetch_engine::audit::AuditLog::of(
            &home,
            None,
            Arc::clone(&store_owner),
        )),
        Arc::clone(&store_owner),
        live.parts.identity.clock(),
    );
    let shared = Arc::new(SharedPoliteness::new(SharedPolitenessParts {
        path: broken_dir,
        options: PolitenessOptions::default(),
        tables: vec![tables],
        holder_gone: |_, _| false,
        engine: "test-robots-txt".to_owned(),
        clock: live.parts.identity.clock(),
        secrets,
        owner: store_owner.part("Politeness store"),
    }));
    let politeness = RunPoliteness::new(RunPolitenessParts {
        shared,
        run_id: live.parts.identity.id().to_string(),
        epoch: 1,
        folder: live.parts.identity.folder().to_owned(),
        admits: false,
        on_storage_failures: Box::new(|_, _| {}),
        on_store_degraded: None,
        owner: live.parts.identity.owner().state_owner(),
    });
    let mut parts = live.parts.clone();
    parts.politeness = politeness;
    let browser_run = goodfetch_page::BrowserRun::of(&parts, &live.engine);

    let Value::Object(run_map) = json!({
        "proxy": { "server": format!("http://{proxy_addr}") },
        "politeness": { "proxy": { "concurrency": 1 } },
        "network": { "resolve": { "proxied.test": ["127.0.0.1"] } },
        "egress": { "private_ranges": ["127.0.0.0/8"] },
    }) else {
        unreachable!()
    };
    let settings = resolve(
        &Layers {
            run: Values::read(SettingsLayer::Run, &run_map, Product::Foxhound).unwrap(),
            ..Layers::default()
        },
        Product::Foxhound,
        Product::Foxhound,
    )
    .unwrap();
    let http_tier = HttpTier::build(None, None, &browser_run, &live.context, &settings, None)
        .await
        .expect("HttpTier builds with OpenFailed SessionProxy");

    let robots_url = Url::parse("http://proxied.test/robots.txt").unwrap();
    let answer = http_tier
        .robots_txt(&browser_run.identity, &robots_url)
        .await;
    match &answer {
        Answer::Withheld(withheld) => {
            assert_eq!(withheld.0.code(), RUN_STATE_UNAVAILABLE.name);
            assert!(!withheld.0.retryable());
        }
        other => panic!("expected Answer::Withheld, got {other:?}"),
    }
    assert_eq!(
        proxy_hits.load(Ordering::SeqCst),
        0,
        "withheld robots.txt must send zero bytes to proxy"
    );

    // SitePreferences propagates `NotAllowed::Withheld` (never `UnreachableRobotsTxt`)
    // and never caches the withheld result in `RobotsTxtCopies`.
    let preferences = SitePreferences::of(&settings);
    let copies = RobotsTxtCopies::of(&browser_run.identity, &live.parts.own_robots_txt);
    let page_url = Url::parse("http://proxied.test/articles/1").unwrap();
    let fetch_calls = Arc::new(AtomicUsize::new(0));
    let check_withheld_uncached = |expected_calls: usize| {
        let calls = Arc::clone(&fetch_calls);
        let observed = Arc::clone(&fetch_calls);
        let tier = http_tier.clone();
        let identity = browser_run.identity.clone();
        let preferences = &preferences;
        let copies = &copies;
        let trace = &live.parts.trace;
        let page_url = &page_url;
        async move {
            let reading = preferences
                .read_robots_txt(copies, trace, page_url, |loc| async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    tier.robots_txt(&identity, &loc).await
                })
                .await;
            let err = preferences
                .judged(
                    Request::CrawlRequest,
                    page_url,
                    reading.as_ref(),
                    |_| async { unreachable!("judged must stop at Withheld robots.txt") },
                )
                .await
                .expect_err("withheld robots.txt must fail judged with NotAllowed::Withheld");
            match err {
                NotAllowed::Withheld(withheld) => {
                    assert_eq!(withheld.0.code(), RUN_STATE_UNAVAILABLE.name);
                }
                other => panic!("expected NotAllowed::Withheld, got {other:?}"),
            }
            assert_eq!(
                observed.load(Ordering::SeqCst),
                expected_calls,
                "withheld robots.txt must never be cached"
            );
        }
    };
    check_withheld_uncached(1).await;
    check_withheld_uncached(2).await;
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 0);

    proxy_task.abort();
    store_owner.stop().await;
    drop((http_tier, browser_run, parts));
    live.finish().await;
}

/// Run-level `HttpTier::build` (without `of_session`) wires the Run's
/// `SessionProxies::of_run()` into `FetchBackendTransport`, so Run-level
/// `fetch_hop` and `websub_subscribe` withhold proxied hops unsent under both
/// Politeness store-open failure and permit-take failure (`IoFault::Full`)
/// while `proxy.bypass` still reaches the Fetch backend (#4904, B1 + S1).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives in-memory HttpTier with loopback proxy listener and CrashVfs"
)]
#[expect(
    clippy::disallowed_types,
    reason = "loopback TcpListener asserts zero connections reached the proxy (ADR 0060)"
)]
#[tokio::test]
async fn run_level_http_tier_with_fetch_backend_withholds_proxied_hops_unsent() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::Home;
    use goodfetch_engine::politeness::{
        PolitenessOptions, PolitenessTables, RunPoliteness, RunPolitenessParts, SharedPoliteness,
        SharedPolitenessParts,
    };
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;
    use goodfetch_protocol::settings::SettingsLayer;
    use goodfetch_test_support::{CrashVfs, IoFault};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use url::Url;

    use super::{HttpTier, WebSubSubscribeError};
    use crate::driver::Hop;

    let live = LiveRun::start().await;
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&proxy_hits);
    let proxy_task = tokio::spawn(async move {
        while proxy_listener.accept().await.is_ok() {
            hits_c.fetch_add(1, Ordering::SeqCst);
        }
    });

    let make_politeness =
        |path: std::path::PathBuf, owner: &Arc<TaskOwner>, vfs: Option<String>| {
            let tables = PolitenessTables {
                name: "goodfetch-page",
                statements: &["CREATE TABLE IF NOT EXISTS proxy_limits (
                    key TEXT NOT NULL PRIMARY KEY,
                    ready_at INTEGER,
                    backoff INTEGER,
                    ceiling INTEGER,
                    ceiling_changed_at INTEGER,
                    last_start INTEGER
                ) STRICT"],
                prepared: &[],
            };
            let home = Home::new(live.env.home().to_path_buf());
            let secrets = goodfetch_engine::secrets::Secrets::new(
                goodfetch_engine::secrets::Carried {
                    environment: std::collections::BTreeMap::new(),
                    keychain: goodfetch_engine::secrets::Keychain::absent(),
                    home: home.clone(),
                    entropy: Entropy::seeded(1),
                },
                Arc::new(goodfetch_engine::audit::AuditLog::of(
                    &home,
                    None,
                    Arc::clone(owner),
                )),
                Arc::clone(owner),
                live.parts.identity.clock(),
            );
            let shared = Arc::new(SharedPoliteness::new(SharedPolitenessParts {
                path,
                options: PolitenessOptions {
                    vfs,
                    ..PolitenessOptions::default()
                },
                tables: vec![tables],
                holder_gone: |_, _| false,
                engine: "test-run-level-backend".to_owned(),
                clock: live.parts.identity.clock(),
                secrets,
                owner: owner.part("Politeness store"),
            }));
            RunPoliteness::new(RunPolitenessParts {
                shared,
                run_id: live.parts.identity.id().to_string(),
                epoch: 1,
                folder: live.parts.identity.folder().to_owned(),
                admits: false,
                on_storage_failures: Box::new(|_, _| {}),
                on_store_degraded: None,
                owner: live.parts.identity.owner().state_owner(),
            })
        };

    let Value::Object(run_map) = json!({
        "proxy": {
            "server": format!("http://{proxy_addr}"),
            "bypass": "direct.test",
        },
        "fetch": { "backend": "nonexistent-backend" },
        "politeness": { "delegation": false, "proxy": { "concurrency": 1 } },
        "network": { "resolve": { "proxied.test": ["127.0.0.1"], "direct.test": ["127.0.0.1"] } },
        "egress": { "private_ranges": ["127.0.0.0/8"] },
    }) else {
        unreachable!()
    };
    let settings = resolve(
        &Layers {
            run: Values::read(SettingsLayer::Run, &run_map, Product::Foxhound).unwrap(),
            ..Layers::default()
        },
        Product::Foxhound,
        Product::Foxhound,
    )
    .unwrap();
    let clock = live.parts.identity.clock();
    let proxied_url = Url::parse("http://proxied.test/websub").unwrap();
    let bypass_url = Url::parse("http://direct.test/websub").unwrap();

    // 1. Store-open failure on Run-level HttpTier (no `of_session`) withholds
    //    `fetch_hop` and `websub_subscribe` unsent before invoking the backend,
    //    while `proxy.bypass` still reaches the Fetch backend.
    let store_owner_open = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let broken_dir = live.env.home().join("run-backend-broken-store");
    std::fs::create_dir_all(&broken_dir).unwrap();
    let mut open_parts = live.parts.clone();
    open_parts.politeness = make_politeness(broken_dir, &store_owner_open, None);
    let open_run = goodfetch_page::BrowserRun::of(&open_parts, &live.engine);
    let open_tier = HttpTier::build(None, None, &open_run, &live.context, &settings, None)
        .await
        .expect("Run-level HttpTier builds under OpenFailed");

    let hop_err = open_tier
        .fetch_hop(&Hop::get(proxied_url.clone()), &clock)
        .await
        .expect_err("Run-level fetch_hop must withhold proxied hop under OpenFailed");
    assert_eq!(hop_err.error().code(), RUN_STATE_UNAVAILABLE.name);
    assert!(!hop_err.error().retryable());

    let sub_err = open_tier
        .websub_subscribe(&proxied_url, b"hub.mode=subscribe".to_vec(), &clock)
        .await
        .expect_err("Run-level websub_subscribe must withhold proxied hop under OpenFailed");
    match sub_err {
        WebSubSubscribeError::Transport { code, .. } => {
            assert_eq!(code, RUN_STATE_UNAVAILABLE.name);
        }
        other @ WebSubSubscribeError::UnexpectedStatus { .. } => {
            panic!("expected WebSubSubscribeError::Transport, got {other:?}");
        }
    }

    let bypass_err = open_tier
        .fetch_hop(&Hop::get(bypass_url), &clock)
        .await
        .expect_err("proxy.bypass hop reaches nonexistent backend instead of withholding");
    assert_ne!(
        bypass_err.error().code(),
        RUN_STATE_UNAVAILABLE.name,
        "proxy.bypass must not be withheld by proxy Permit"
    );
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 0);

    // 2. Permit-take failure (`IoFault::Full`) on Run-level HttpTier (no `of_session`)
    //    also withholds `fetch_hop` and `websub_subscribe` unsent.
    let store_owner_take = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let vfs = CrashVfs::register(
        &live.env.unique_name("run-level-backend-take"),
        live.env.seed(),
    )
    .unwrap();
    let mut take_parts = live.parts.clone();
    take_parts.politeness = make_politeness(
        live.env.home().join("run-backend-take.sqlite"),
        &store_owner_take,
        Some(vfs.name().to_owned()),
    );
    let take_run = goodfetch_page::BrowserRun::of(&take_parts, &live.engine);
    let take_tier = HttpTier::build(None, None, &take_run, &live.context, &settings, None)
        .await
        .expect("Run-level HttpTier builds with CrashVfs");

    // Warm the store open (first hop grants Permit, then fails on missing backend).
    let warmup_err = take_tier
        .fetch_hop(&Hop::get(proxied_url.clone()), &clock)
        .await
        .expect_err("warmup hop reaches nonexistent backend after acquiring Permit");
    assert_ne!(warmup_err.error().code(), RUN_STATE_UNAVAILABLE.name);

    // Inject IoFault::Full -> Run-level `fetch_hop` and `websub_subscribe` withhold unsent.
    vfs.fail_at(vfs.operations(), IoFault::Full);
    let take_err = take_tier
        .fetch_hop(&Hop::get(proxied_url.clone()), &clock)
        .await
        .expect_err("Run-level fetch_hop must withhold on IoFault::Full");
    assert_eq!(take_err.error().code(), RUN_STATE_UNAVAILABLE.name);
    assert!(!take_err.error().retryable());

    let take_sub_err = take_tier
        .websub_subscribe(&proxied_url, b"hub.mode=subscribe".to_vec(), &clock)
        .await
        .expect_err("Run-level websub_subscribe must withhold on IoFault::Full");
    match take_sub_err {
        WebSubSubscribeError::Transport { code, .. } => {
            assert_eq!(code, RUN_STATE_UNAVAILABLE.name);
        }
        other @ WebSubSubscribeError::UnexpectedStatus { .. } => {
            panic!("expected WebSubSubscribeError::Transport, got {other:?}");
        }
    }
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 0);

    proxy_task.abort();
    store_owner_open.stop().await;
    store_owner_take.stop().await;
    drop((
        open_tier, open_run, open_parts, take_tier, take_run, take_parts,
    ));
    live.finish().await;
}

/// Regression test for F7: an untyped `%PDF-` response accepted with
/// `fetch.refresh = true` must record zero `Row::PageParses` and ignore any
/// embedded `<meta http-equiv="refresh">` bytes, while an untyped `text/plain`
/// refresh stub still follows refresh.
#[test]
fn untyped_pdf_with_fetch_refresh_records_zero_page_parses_and_ignores_meta_refresh() {
    use goodfetch_counted_work::Row;

    use super::decoding::{OpenedReading, ReadAhead};
    use crate::chain::{Following, ReadingRuntime, follow_reading};
    use crate::driver::{FetchFailure, Fetched, Hop};
    use crate::gate::ChainGate;
    use crate::headers::Headers;
    use crate::untouched::{UntouchedDemand, UntouchedReaders};

    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let live = LiveRun::start().await;
        let layers = goodfetch_engine::settings::Layers {
            run: goodfetch_engine::settings::Values::read(
                goodfetch_protocol::settings::SettingsLayer::Run,
                serde_json::json!({
                    "site_preferences": {
                        "respect_robots_txt": false,
                        "respect_use_signals": false,
                    }
                })
                .as_object()
                .unwrap(),
                goodfetch_protocol::catalog::Product::Foxhound,
            )
            .unwrap(),
            ..goodfetch_engine::settings::Layers::default()
        };
        let (of_run, second_copies) = test_run_hand_over_with(&live, &layers);
        let hand_over = test_hand_over(
            &of_run,
            &second_copies,
            "req-untyped-pdf-refresh",
            1,
            Arc::new(AlwaysLiveLease),
        );
        let gate = ChainGate {
            hand_over: Arc::clone(&hand_over),
        };
        let reading = Arc::new(OpenedReading::new(
            Arc::clone(&live.browser),
            None,
            None,
            Arc::new(UntouchedReaders::of(
                UntouchedDemand::default(),
                live.browser.identity.metrics().counted_work(),
            )),
            ReadAhead::default(),
        ));
        let following = Following {
            max: 5,
            refresh: true,
            refresh_max_delay: Some(std::time::Duration::from_secs(5)),
            handled: std::collections::BTreeSet::new(),
            retry_after_max: None,
            conditional_revisit: false,
        };

        // 1. Untyped `%PDF-` response containing an embedded `<meta http-equiv="refresh">`.
        let pdf_hop = Hop::get(url::Url::parse("https://docs.test/report").unwrap());
        let pdf_followed = follow_reading(
            pdf_hop,
            &following,
            &gate,
            ReadingRuntime {
                clock: &live.browser.identity.clock(),
                owner: live.browser.identity.owner(),
                reading: &reading,
            },
            |hop| async move {
                let body: &'static [u8] =
                    b"%PDF-1.7\n%<meta http-equiv=\"refresh\" content=\"0;url=/hijack\">\n%%EOF\n";
                Ok::<_, FetchFailure>(Fetched {
                    url: hop.url,
                    status: 200,
                    headers: Headers::from_pairs(Vec::new()),
                    body: bytes::Bytes::from_static(body),
                    unaccepted: None,
                    text: None,
                    pass: None,
                    certificate_exception: None,
                    origin: None,
                    observed_at: None,
                    forwarded: false,
                })
            },
        )
        .await
        .expect("untyped PDF hop must succeed");

        assert!(
            pdf_followed.redirects.is_empty(),
            "binary PDF must not follow embedded meta refresh"
        );
        let pdf_parts = pdf_followed
            .read
            .expect("OpenedReading produces Opened")
            .into_parts();
        assert_eq!(pdf_parts.not_document.as_deref(), Some("application/pdf"));
        assert_eq!(
            live.browser
                .identity
                .metrics()
                .counted_work()
                .read(Row::PageParses),
            0,
            "untyped PDF must trigger zero HTML Row::PageParses"
        );

        // 2. Untyped `text/plain` refresh stub still follows `<meta http-equiv="refresh">`.
        let stub_hop = Hop::get(url::Url::parse("https://docs.test/stub").unwrap());
        let stub_followed = follow_reading(
            stub_hop,
            &following,
            &gate,
            ReadingRuntime {
                clock: &live.browser.identity.clock(),
                owner: live.browser.identity.owner(),
                reading: &reading,
            },
            |hop| async move {
                let body: &'static [u8] = if hop.url.path() == "/stub" {
                    br#"<meta http-equiv="refresh" content="0;url=/landing">"#
                } else {
                    b"<!doctype html><html><body>Landed</body></html>"
                };
                Ok::<_, FetchFailure>(Fetched {
                    url: hop.url,
                    status: 200,
                    headers: Headers::from_pairs(Vec::new()),
                    body: bytes::Bytes::from_static(body),
                    unaccepted: None,
                    text: None,
                    pass: None,
                    certificate_exception: None,
                    origin: None,
                    observed_at: None,
                    forwarded: false,
                })
            },
        )
        .await
        .expect("untyped text/plain refresh stub must succeed");

        assert_eq!(stub_followed.redirects.len(), 1);
        assert_eq!(stub_followed.fetched.url.path(), "/landing");

        live.finish().await;
    });
}

struct CountingDocumentRequestPages {
    calls: Arc<crate::sync::AtomicU64>,
    document: Option<goodfetch_page::document_request::DocumentRequest>,
}

impl CountingDocumentRequestPages {
    fn none(calls: Arc<crate::sync::AtomicU64>) -> Self {
        Self {
            calls,
            document: None,
        }
    }
}

impl goodfetch_page::page_value::BrowserPages for CountingDocumentRequestPages {
    fn open<'a>(
        &'a self,
        _run_id: &'a goodfetch_protocol::run::RunId,
        _pooled: &'a goodfetch_page::page_value::PooledSession,
        _own: goodfetch_page::page_value::OwnFetch<'a>,
        _context: &'a goodfetch_engine::CallContext,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<
            (
                goodfetch_protocol::page::PageId,
                goodfetch_protocol::page::Navigated,
            ),
            goodfetch_engine::CallError,
        >,
    > {
        unreachable!("strict_http must never open a browser page")
    }
    fn close<'a>(
        &'a self,
        _page_id: &'a goodfetch_protocol::page::PageId,
    ) -> goodfetch_page::page_value::Opening<'a, ()> {
        Box::pin(std::future::ready(()))
    }
    fn document_request<'a>(
        &'a self,
        _run: &'a goodfetch_engine::run_identity::RunIdentity,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<
            Option<goodfetch_page::document_request::DocumentRequest>,
            goodfetch_page::document_request::Unread,
        >,
    > {
        self.calls.fetch_add(1, crate::sync::Ordering::SeqCst);
        Box::pin(std::future::ready(Ok(self.document.clone())))
    }
    fn certificate_exception<'a>(
        &'a self,
        _page_id: &'a goodfetch_protocol::page::PageId,
        _host: &'a str,
    ) -> goodfetch_page::page_value::Opening<'a, Option<goodfetch_engine::tls::ExceptionUsed>> {
        Box::pin(std::future::ready(None))
    }
    fn retire<'a>(
        &'a self,
        _run_id: &'a goodfetch_protocol::run::RunId,
        _pooled: &'a goodfetch_protocol::page::SessionId,
        _context: &'a goodfetch_engine::CallContext,
    ) -> goodfetch_page::page_value::Opening<'a, Result<(), goodfetch_engine::CallError>> {
        Box::pin(std::future::ready(Ok(())))
    }
    fn fetch<'a>(
        &'a self,
        _run_id: &'a goodfetch_protocol::run::RunId,
        _pooled: &'a goodfetch_page::page_value::PooledSession,
        _value: goodfetch_page::page_value::PageValue,
        _request: &'a goodfetch_page::page_value::EngineFetch,
        _context: &'a goodfetch_engine::CallContext,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<goodfetch_page::page_value::EngineFetched, goodfetch_engine::CallError>,
    > {
        unreachable!("strict_http must never run browser_fetch")
    }
    fn read<'a>(
        &'a self,
        _page_id: &'a goodfetch_protocol::page::PageId,
        _function: &'static str,
        _argument: serde_json::Value,
        _cosmetic: goodfetch_page::page_value::CosmeticSelectors,
        _operation: &'static str,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<Option<serde_json::Value>, goodfetch_engine::CallError>,
    > {
        unreachable!("strict_http must never read browser DOM")
    }
    fn formats<'a>(
        &'a self,
        _page_id: &'a goodfetch_protocol::page::PageId,
        _request: goodfetch_protocol::page::FormatsRequest,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<goodfetch_protocol::page::PageFormats, goodfetch_engine::CallError>,
    > {
        unreachable!("strict_http must never call browser formats")
    }
    fn served_formats<'a>(
        &'a self,
        _run: &'a goodfetch_page::BrowserRun,
        _request: goodfetch_protocol::page::FormatsRequest,
        _label: Option<crate::BuiltIn>,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Option<Arc<dyn goodfetch_page::page_value::ServedFormatsAhead>>,
    > {
        Box::pin(std::future::ready(None))
    }
    fn prepare_served_formats(&self, _run: &goodfetch_page::BrowserRun) {}
    fn classify(
        &self,
        _response: &goodfetch_protocol::page::PageResponse,
        _markup: &str,
    ) -> Option<goodfetch_page::blocks::Block> {
        None
    }
}

fn resolve_foxhound_run(run_json: &serde_json::Value) -> goodfetch_engine::settings::Resolved {
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::settings::SettingsLayer;

    let layers = Layers {
        run: Values::read(
            SettingsLayer::Run,
            run_json.as_object().unwrap(),
            Product::Foxhound,
        )
        .unwrap(),
        ..Layers::default()
    };
    resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap()
}

/// `FetchTiers::check_without_context` rejects every browser-requiring Run
/// setting under `fetch.strict_http: true` before dispatch (Spec #4754 / #4850).
#[rstest::rstest]
#[case::default_consent_answer(
    &serde_json::json!({ "fetch": { "strict_http": true } }),
    "consent.handling", "default"
)]
#[case::consent_detect(
    &serde_json::json!({
        "fetch": { "strict_http": true },
        "consent": { "handling": "detect" }
    }),
    "consent.handling", "run"
)]
#[case::consent_on_wall_ask(
    &serde_json::json!({
        "fetch": { "strict_http": true },
        "consent": { "handling": "off", "on_wall": "ask" }
    }),
    "consent.on_wall", "run"
)]
#[case::tier_race(
    &serde_json::json!({
        "fetch": { "strict_http": true, "tier_race": true },
        "consent": { "handling": "off" }
    }),
    "fetch.tier_race", "run"
)]
#[case::light_browser(
    &serde_json::json!({
        "fetch": { "strict_http": true, "light_browser": true },
        "consent": { "handling": "off" }
    }),
    "fetch.light_browser", "run"
)]
#[case::run_tier_browser(
    &serde_json::json!({
        "fetch": { "strict_http": true, "tier": "browser" },
        "consent": { "handling": "off" }
    }),
    "fetch.tier", "run"
)]
#[case::run_tier_discovered_api(
    &serde_json::json!({
        "fetch": { "strict_http": true, "tier": "discovered_api" },
        "consent": { "handling": "off" }
    }),
    "fetch.tier", "run"
)]
#[case::run_http_from_browser(
    &serde_json::json!({
        "fetch": { "strict_http": true, "http_from": "browser" },
        "consent": { "handling": "off" }
    }),
    "fetch.http_from", "run"
)]
#[case::run_session_source_cdp(
    &serde_json::json!({
        "fetch": { "strict_http": true },
        "consent": { "handling": "off" },
        "session": {
            "source": {
                "kind": "cdp_url",
                "url": "ws://127.0.0.1:9222/devtools/browser/1"
            }
        }
    }),
    "session.source", "run"
)]
#[case::run_pool_sources_installed(
    &serde_json::json!({
        "fetch": { "strict_http": true },
        "consent": { "handling": "off" },
        "session": {
            "pool": {
                "sources": [{
                    "kind": "installed_browser",
                    "browser": "chromium",
                    "domains": ["shop.test"]
                }]
            }
        }
    }),
    "session.pool.sources", "run"
)]
fn strict_http_rejects_early_run_conflicts(
    #[case] run_json: &serde_json::Value,
    #[case] expected_key: &str,
    #[case] expected_layer: &str,
) {
    use std::collections::BTreeMap;

    let empty_labels = crate::choice::LabelSettings::of(&BTreeMap::new()).unwrap();
    let resolved = resolve_foxhound_run(run_json);
    let err = super::FetchTiers::check_without_context(&resolved, &empty_labels)
        .expect_err("strict_http conflict must be refused");
    assert_eq!(err.code(), "setting_not_applicable", "{err}");
    assert_eq!(
        err.details()
            .and_then(|d| d.get("key"))
            .and_then(|v| v.as_str()),
        Some(expected_key),
        "{err}"
    );
    assert_eq!(
        err.details().expect("conflict details")["layer"],
        expected_layer
    );
}

/// `FetchTiers::check` rejects browser-requiring Label settings under
/// `fetch.strict_http: true` and accepts non-browser `session.source`
/// (Spec #4754 / #4850).
#[test]
fn strict_http_rejects_label_conflicts_and_accepts_cookie_header_source() {
    use std::collections::BTreeMap;

    use goodfetch_protocol::foxhound::crawl::LabelDeclaration;
    use serde_json::json;

    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let live = LiveRun::start().await;
        let empty_labels = crate::choice::LabelSettings::of(&BTreeMap::new()).unwrap();
        let valid_strict = resolve_foxhound_run(&json!({
            "fetch": { "strict_http": true },
            "consent": { "handling": "off" }
        }));
        let bad_tier_labels = crate::choice::LabelSettings::of(&BTreeMap::from([(
            "browser_label".to_owned(),
            LabelDeclaration {
                payload: None,
                settings: json!({ "fetch": { "tier": "browser" } })
                    .as_object()
                    .unwrap()
                    .clone(),
            },
        )]))
        .unwrap();
        let err = super::FetchTiers::check(&valid_strict, &bad_tier_labels, &live.context)
            .expect_err("label forcing browser must be refused");
        assert_eq!(err.code(), "setting_not_applicable");
        assert_eq!(
            err.details(),
            json!({
                "key": "fetch.tier",
                "layer": "run",
                "fix": "`fetch.tier: http` or `fetch.strict_http: false`"
            })
            .as_object()
        );

        let bad_from_labels = crate::choice::LabelSettings::of(&BTreeMap::from([(
            "from_browser".to_owned(),
            LabelDeclaration {
                payload: None,
                settings: json!({ "fetch": { "http_from": "browser" } })
                    .as_object()
                    .unwrap()
                    .clone(),
            },
        )]))
        .unwrap();
        let err = super::FetchTiers::check(&valid_strict, &bad_from_labels, &live.context)
            .expect_err("label setting fetch.http_from: browser must be refused");
        assert_eq!(err.code(), "setting_not_applicable");
        assert_eq!(
            err.details(),
            json!({
                "key": "fetch.http_from",
                "layer": "run",
                "fix": "`fetch.http_from: learned` or `fetch.strict_http: false`"
            })
            .as_object()
        );

        let with_cookies = resolve_foxhound_run(&json!({
            "fetch": { "strict_http": true, "tier": "http" },
            "consent": { "handling": "off" },
            "session": {
                "source": {
                    "kind": "cookie_header",
                    "header": "sid=acct-a",
                    "domain": "shop.test"
                }
            }
        }));
        super::FetchTiers::check(&with_cookies, &empty_labels, &live.context)
            .expect("strict_http with consent.handling=off and cookie_header must succeed");

        let identified_run = resolve_foxhound_run(&json!({
            "browser": { "access_mode": "identified" },
            "identified": {
                "signing_key": "env:TEST_SIGNING_KEY",
                "signature_agent": "https://bot.example",
            }
        }));
        let label_state_file =
            goodfetch_protocol::settings::session_source::SessionSource::StateFile {
                path: Some("/tmp/state.json".into()),
                upload: None,
                domains: Some(vec!["shop.test".to_owned()]),
                format: None,
                key: None,
            };
        let err = super::FetchTiers::check_with_label_sources(
            &identified_run,
            &empty_labels,
            &[label_state_file],
            &live.context,
        )
        .expect_err("identified Run with Label state_file source must fail at start");
        assert_eq!(err.code(), "setting_not_applicable", "{err}");

        live.finish().await;
    });
}

/// Forcing `fetch.tier: "light_browser"` on a Run whose Session pool holds a
/// `session.source` or `session.pool.sources` (such as a direct-egress Saved
/// identity) is refused with `setting_not_applicable` naming `fetch.tier`,
/// whereas `fetch.tier: "auto"` with `fetch.light_browser: true` stays allowed
/// so non-login Labels can still use Lightpanda while login pools skip it
/// (ADRs 0020, 0035 and 0056; #1194).
///
/// Covers: `story:8-236`, `setting:fetch.tier`, `setting:fetch.light_browser`, `setting:session.source`, `setting:session.pool.sources`, `error:setting_not_applicable`
#[test]
fn forced_light_browser_refused_on_run_login_sources_while_auto_is_allowed() {
    use serde_json::json;

    let empty_labels = crate::choice::LabelSettings::default();
    let saved = json!({ "kind": "saved_identity", "name": "alice-light" });

    let forced_with_source = resolve_foxhound_run(&json!({
        "fetch": { "tier": "light_browser", "light_browser": true },
        "session": { "source": saved }
    }));
    let err = super::FetchTiers::check_without_context(&forced_with_source, &empty_labels)
        .expect_err("forced light_browser with Run session.source must be refused");
    assert_eq!(err.code(), "setting_not_applicable", "{err}");
    assert_eq!(
        err.details(),
        json!({
            "key": "fetch.tier",
            "layer": "run",
            "fix": "`fetch.tier: browser` or `fetch.tier: auto`"
        })
        .as_object()
    );

    let forced_with_pool_sources = resolve_foxhound_run(&json!({
        "fetch": { "tier": "light_browser", "light_browser": true },
        "session": { "pool": { "sources": [saved] } }
    }));
    let err = super::FetchTiers::check_without_context(&forced_with_pool_sources, &empty_labels)
        .expect_err("forced light_browser with Run session.pool.sources must be refused");
    assert_eq!(err.code(), "setting_not_applicable", "{err}");
    assert_eq!(
        err.details().and_then(|d| d.get("key")),
        Some(&json!("fetch.tier"))
    );

    let auto_with_source = resolve_foxhound_run(&json!({
        "fetch": { "tier": "auto", "light_browser": true },
        "session": { "source": saved }
    }));
    super::FetchTiers::check_without_context(&auto_with_source, &empty_labels)
        .expect("auto with fetch.light_browser: true and direct-egress Saved identity must pass start checks");
}

/// `HttpTier::build` skips `BrowserPages::document_request` (zero `--version`
/// discovery/probes) under `fetch.strict_http: true` while keeping ordinary
/// forced HTTP intact (Spec #4754 / #4850).
#[test]
fn strict_http_skips_browser_version_discovery_while_forced_http_keeps_it() {
    use serde_json::json;

    use crate::sync::{AtomicU64, Ordering};

    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let live = LiveRun::start().await;
        let valid_strict = resolve_foxhound_run(&json!({
            "fetch": { "strict_http": true },
            "consent": { "handling": "off" }
        }));

        let strict_calls = Arc::new(AtomicU64::new(0));
        let strict_pages: Arc<dyn goodfetch_page::page_value::BrowserPages> = Arc::new(
            CountingDocumentRequestPages::none(Arc::clone(&strict_calls)),
        );
        let _strict_tier = super::HttpTier::build(
            Some(&strict_pages),
            None,
            &live.browser,
            &live.context,
            &valid_strict,
            None,
        )
        .await
        .expect("strict_http HttpTier must build without browser version discovery");
        assert_eq!(
            strict_calls.load(Ordering::SeqCst),
            0,
            "fetch.strict_http: true must never invoke BrowserPages::document_request"
        );

        let control_forced_http = resolve_foxhound_run(&json!({
            "fetch": { "tier": "http" },
            "consent": { "handling": "off" }
        }));
        let control_calls = Arc::new(AtomicU64::new(0));
        let control_pages: Arc<dyn goodfetch_page::page_value::BrowserPages> = Arc::new(
            CountingDocumentRequestPages::none(Arc::clone(&control_calls)),
        );
        let _control_tier = super::HttpTier::build(
            Some(&control_pages),
            None,
            &live.browser,
            &live.context,
            &control_forced_http,
            None,
        )
        .await
        .expect("ordinary forced HTTP HttpTier must build");
        assert_eq!(
            control_calls.load(Ordering::SeqCst),
            1,
            "ordinary forced HTTP (strict_http=false) keeps browser document_request probe intact"
        );

        live.finish().await;
    });
}

/// Builds a minimal valid single-page PDF containing `text` for `SelectedPdf`
/// analysis-pool offloading unit tests (`#4865`).
fn minimal_one_page_pdf(text: &str) -> bytes::Bytes {
    use std::fmt::Write as _;

    let escaped = text
        .replace('\\', "\\\\")
        .replace('(', "\\(")
        .replace(')', "\\)");
    let stream = format!("BT /F1 12 Tf 72 720 Td ({escaped}) Tj ET\n");
    let objects = [
        "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_owned(),
        "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n".to_owned(),
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>\nendobj\n".to_owned(),
        "4 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n".to_owned(),
        format!(
            "5 0 obj\n<< /Length {} >>\nstream\n{stream}endstream\nendobj\n",
            stream.len()
        ),
    ];
    let mut out = String::from("%PDF-1.4\n");
    let mut offsets = vec![0usize];
    for obj in &objects {
        offsets.push(out.len());
        out.push_str(obj);
    }
    let xref_offset = out.len();
    let _ = writeln!(out, "xref\n0 {}", offsets.len());
    out.push_str("0000000000 65535 f \n");
    for offset in offsets.iter().skip(1) {
        let _ = writeln!(out, "{offset:010} 00000 n ");
    }
    let _ = write!(
        out,
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
        offsets.len()
    );
    bytes::Bytes::from(out.into_bytes())
}

/// `SelectedBuiltinDoc::formats_with_options` offloads the cold parse +
/// projection in one `owner().analysis` handoff (`F1.analysis_handoffs = 1`,
/// `F1.document_parses = 1`), keeps plain warm-cache reads zero-handoff without
/// cloning `ParsedDocument`, and offloads warm-cache CPU-heavy reads
/// (`passages`, `resolve`, `numbered_links`) onto `owner().handler_analysis`
/// (`#4865`, `#5152`).
#[test]
fn selected_pdf_formats_offloads_cpu_work_without_reparse_or_plain_handler_handoff() {
    use goodfetch_counted_work::Row;
    use goodfetch_protocol::page::{
        Asked, FormatsRequest, MarkdownContent, MarkdownFormat, MarkdownOptions,
    };

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let pdf_bytes =
            minimal_one_page_pdf("Audit summary [ref](https://example.test/ref) holds.");
        let selected = super::selected_doc::SelectedBuiltinDoc::new(
            "application/pdf".to_owned(),
            "https://docs.test/audit.pdf".to_owned(),
            None,
            None,
            pdf_bytes,
            Arc::clone(&live.browser),
        );
        let work = live.browser.identity.metrics().counted_work().clone();

        // 1. Cold-cache `passages` request: single `analysis` handoff parses AND projects.
        let first = selected
            .clone()
            .formats_with_options(
                FormatsRequest {
                    passages: Some(Asked),
                    ..FormatsRequest::default()
                },
                None,
                None,
            )
            .await
            .expect("cold passages succeeds");
        let cite = first.passages.as_ref().expect("passages present").passages[0]
            .citation
            .clone();
        assert_eq!(work.read(Row::PageDocumentParses), 1);
        assert_eq!(work.read(Row::PageAnalysisHandoffs), 1);
        assert_eq!(work.read(Row::HandlerAnalysisHandoffs), 0);

        // 2. Warm-cache plain read: borrows cached Arc<ParsedDocument> with zero extra handoff.
        let plain = selected
            .clone()
            .formats_with_options(
                FormatsRequest {
                    text: Some(Asked),
                    markdown: Some(MarkdownFormat::Asked(Asked)),
                    ..FormatsRequest::default()
                },
                None,
                None,
            )
            .await
            .expect("warm plain read succeeds");
        assert!(
            plain
                .text
                .as_deref()
                .unwrap_or_default()
                .contains("Audit summary")
        );
        assert_eq!(work.read(Row::PageDocumentParses), 1);
        assert_eq!(work.read(Row::PageAnalysisHandoffs), 1);
        assert_eq!(work.read(Row::HandlerAnalysisHandoffs), 0);

        // 3. Warm-cache `resolve` offloads onto `handler_analysis` without re-parsing.
        let resolved = selected
            .clone()
            .formats_with_options(FormatsRequest::default(), Some(cite), None)
            .await
            .expect("warm resolve succeeds");
        assert_eq!(resolved.resolved.as_ref().and_then(|r| r.page), Some(1));
        assert_eq!(work.read(Row::PageDocumentParses), 1);
        assert_eq!(work.read(Row::PageAnalysisHandoffs), 1);
        assert_eq!(work.read(Row::HandlerAnalysisHandoffs), 1);

        // 4. Warm-cache `numbered_links` markdown offloads onto `handler_analysis`.
        let numbered = selected
            .clone()
            .formats_with_options(
                FormatsRequest {
                    markdown: Some(MarkdownFormat::Options(MarkdownOptions {
                        content: MarkdownContent::Full,
                        numbered_links: true,
                    })),
                    ..FormatsRequest::default()
                },
                None,
                None,
            )
            .await
            .expect("warm numbered_links succeeds");
        assert!(
            numbered
                .markdown
                .as_deref()
                .unwrap_or_default()
                .contains("[1]: https://example.test/ref")
        );
        assert_eq!(work.read(Row::PageDocumentParses), 1);
        assert_eq!(work.read(Row::PageAnalysisHandoffs), 1);
        assert_eq!(work.read(Row::HandlerAnalysisHandoffs), 2);

        live.finish().await;
    });
}

/// Frame-scoped locators must never silently drop `locator.frames` and read or
/// wait against the main HTML document:
/// - `FetchTiers::links` refuses frame locators with `invalid_params` on both
///   HTTP-served and browser pages without invoking `BrowserPages::read`;
/// - `FetchTiers::discover_links_by_clicking` refuses frame locators with
///   `invalid_params`;
/// - HTTP-tier `locator.wait_for` / `locator.wait_for_count` escalates/refuses
///   frame locators via `tiers.unserved` even when the inner selector matches
///   in the main HTML document.
#[test]
fn frame_locators_never_fall_back_to_main_document_in_links_or_http_waits() {
    use goodfetch_engine::ParsedUrl;
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_page::page_value::{HandlerPages as _, RemovedFieldsSlot, ServedDocument};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::foxhound::frontier::{
        CRAWL_REQUEST_ENQUEUE_LINKS, CRAWL_REQUEST_LINKS,
    };
    use goodfetch_protocol::page::waits::{
        Count, ElementState, LocatorWaitForParams, WaitForCountParams,
    };
    use goodfetch_protocol::page::{FrameLocator, Locator, PageId};

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let reads = Arc::new(crate::sync::Mutex::new(Vec::new()));
        let tiers = super::FetchTiers::new();
        tiers.opened(Arc::new(RecordingReadPages(Arc::clone(&reads))));

        let work = live.browser.identity.metrics().counted_work().clone();
        let browser_page = PageId("browser-frame-page".to_owned());
        let owner_loc = FrameLocator::new(browser_page.clone(), Some("#child")).locator("a.link");
        let any_loc = FrameLocator::new(browser_page.clone(), None).locator("a.link");

        // 1. Browser-tier `FetchTiers::links` refuses frame locators without touching `BrowserPages::read`.
        for loc in [&owner_loc, &any_loc] {
            let err = tiers
                .links(loc, CRAWL_REQUEST_LINKS.name, &work)
                .await
                .expect("browser tier is attached")
                .expect_err("frame locator must be refused on browser_links");
            match err {
                super::LinksUnread::Page(call_err) => {
                    assert_eq!(call_err.code(), "invalid_params");
                }
                super::LinksUnread::Selector(other) => {
                    panic!("expected invalid_params CallError, got Selector({other})");
                }
            }
        }
        assert!(
            reads.lock().is_empty(),
            "browser_links must not call BrowserPages::read for frame locators"
        );

        // 2. `discover_links_by_clicking` refuses frame locators directly.
        let click_err = tiers
            .discover_links_by_clicking(&owner_loc, &live.context)
            .await
            .expect_err("frame locator must be refused by discover_links_by_clicking");
        assert_eq!(click_err.code(), "invalid_params");

        // 3. HTTP-served page containing matching `<a class="link">` and `<button id="shared">`:
        //    - `FetchTiers::links` refuses frame locators with `invalid_params` instead of reading main HTML.
        //    - `calls::locator_wait_for` / `calls::locator_wait_for_count` refuse/escalate
        //      frame locators instead of returning `Reached {}` from the main HTML document.
        let (of_run, second_copies) = test_run_hand_over(&live);
        let hand_over = test_hand_over(
            &of_run,
            &second_copies,
            "req-served",
            1,
            Arc::new(ToggleLease {
                released: crate::sync::Mutex::new(false),
            }),
        );
        let hand_over_count = test_hand_over(
            &of_run,
            &second_copies,
            "req-served-count",
            1,
            Arc::new(ToggleLease {
                released: crate::sync::Mutex::new(false),
            }),
        );
        let http_page = PageId("served-frame-page".to_owned());
        let http_page_count = PageId("served-frame-page-count".to_owned());
        let doc_url = ParsedUrl::parse("https://site.test/").unwrap();
        let document = Arc::new(ServedDocument {
            run: Arc::clone(&live.browser),
            url: doc_url.clone(),
            base_url: doc_url,
            html: bytestring::ByteString::from_static(
                r#"<!doctype html><html><body><a class="link" href="/main">Main</a><button id="shared">Main</button></body></html>"#,
            ),
            extractor: None,
            tree: None,
            formats: None,
            removed_fields: Arc::new(RemovedFieldsSlot::default()),
        });
        let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
        let (http, _) = loopback_browser_run_tier(&resolved);
        tiers.served.insert_test_discovered_api_page(
            &http_page,
            Arc::clone(&document),
            http.clone(),
            hand_over,
        );
        tiers.served.insert_test_discovered_api_page(
            &http_page_count,
            document,
            http,
            hand_over_count,
        );

        let served_link_loc =
            FrameLocator::new(http_page.clone(), Some("#child")).locator("a.link");
        let served_err = tiers
            .links(&served_link_loc, CRAWL_REQUEST_ENQUEUE_LINKS.name, &work)
            .await
            .expect("served page is open")
            .expect_err("HTTP-tier links must refuse frame locators");
        match served_err {
            super::LinksUnread::Page(call_err) => {
                assert_eq!(call_err.code(), "invalid_params");
            }
            super::LinksUnread::Selector(other) => {
                panic!("expected invalid_params CallError, got Selector({other})");
            }
        }

        // Control: plain `#shared` matches in the main document on the HTTP tier.
        let plain_wait = LocatorWaitForParams {
            locator: Locator::new(http_page.clone(), "#shared"),
            state: Some(ElementState::Attached),
            timeout: None,
        };
        let served_page = tiers.served_page(&http_page).expect("served page open");
        super::calls::locator_wait_for(&tiers.served, &http_page, Arc::clone(&served_page), &plain_wait)
            .await
            .expect("plain #shared matches in the main HTML document");

        // Frame-scoped `#shared` must NOT match main HTML; it escalates/refuses via `tiers.unserved`.
        let wait_params = LocatorWaitForParams {
            locator: FrameLocator::new(http_page.clone(), Some("#child")).locator("#shared"),
            state: Some(ElementState::Attached),
            timeout: None,
        };
        let wait_err = super::calls::locator_wait_for(&tiers.served, &http_page, served_page, &wait_params)
            .await
            .expect_err("HTTP-tier locator.wait_for must not match main document for frame locator");
        assert_ne!(wait_err.code(), "invalid_params");

        let count_params = WaitForCountParams {
            locator: FrameLocator::new(http_page_count.clone(), Some("#child")).locator("#shared"),
            count: Count {
                min: Some(1),
                max: None,
            },
            timeout: None,
        };
        let served_page_count = tiers
            .served_page(&http_page_count)
            .expect("second served page open");
        let count_err = super::calls::locator_wait_for_count(
            &tiers.served,
            &http_page_count,
            served_page_count,
            &count_params,
        )
        .await
        .expect_err(
            "HTTP-tier locator.wait_for_count must not match main document for frame locator",
        );
        assert_ne!(count_err.code(), "invalid_params");

        live.finish().await;
    });
}

/// HTTP-tier `locator.wait_for` with `ElementState::Enabled` resolves at once
/// when static markup proves the unique matched element (following `<label>`)
/// is enabled, and refuses (`browser_required` on this forced tier)
/// when disabled, `aria-disabled="true"`, absent, or frame-scoped.
#[rstest::rstest]
#[case::enabled_button(None, "#ready", true)]
#[case::enabled_label_control(None, "#lbl-ready", true)]
#[case::disabled_button(None, "#off", false)]
#[case::aria_disabled_button(None, "#aria-off", false)]
#[case::disabled_label_control(None, "#lbl-off", false)]
#[case::missing_target(None, "#missing", false)]
#[case::frame_scoped_enabled(Some("#child"), "#ready", false)]
fn http_tier_locator_wait_for_enabled_serves_enabled_and_escalates_disabled(
    #[case] frame_selector: Option<&str>,
    #[case] selector: &str,
    #[case] expect_served: bool,
) {
    use goodfetch_engine::ParsedUrl;
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_page::page_value::{RemovedFieldsSlot, ServedDocument};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::page::waits::{ElementState, LocatorWaitForParams};
    use goodfetch_protocol::page::{FrameLocator, Locator, PageId};

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let tiers = super::FetchTiers::new();
        let (of_run, second_copies) = test_run_hand_over(&live);
        let doc_url = ParsedUrl::parse("https://site.test/").unwrap();
        let document = Arc::new(ServedDocument {
            run: Arc::clone(&live.browser),
            url: doc_url.clone(),
            base_url: doc_url,
            html: bytestring::ByteString::from_static(
                r#"<!doctype html><html><body>
                    <button id="ready">Ready</button>
                    <button id="off" disabled>Off</button>
                    <button id="aria-off" aria-disabled="true">Aria Off</button>
                    <label id="lbl-ready" for="cb-ready">Enabled check</label>
                    <input id="cb-ready" type="checkbox">
                    <label id="lbl-off" for="cb-off">Disabled check</label>
                    <input id="cb-off" type="checkbox" disabled>
                </body></html>"#,
            ),
            extractor: None,
            tree: None,
            formats: None,
            removed_fields: Arc::new(RemovedFieldsSlot::default()),
        });
        let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
        let (http, _) = loopback_browser_run_tier(&resolved);

        let page_id = PageId("enabled-http-page".to_owned());
        let hand_over = test_hand_over(
            &of_run,
            &second_copies,
            "req-enabled-http",
            1,
            Arc::new(ToggleLease {
                released: crate::sync::Mutex::new(false),
            }),
        );
        tiers
            .served
            .insert_test_discovered_api_page(&page_id, document, http, hand_over);
        let served_page = tiers.served_page(&page_id).expect("served page open");
        let locator = match frame_selector {
            Some(frame) => FrameLocator::new(page_id.clone(), Some(frame)).locator(selector),
            None => Locator::new(page_id.clone(), selector),
        };
        let params = LocatorWaitForParams {
            locator,
            state: Some(ElementState::Enabled),
            timeout: None,
        };
        let result =
            super::calls::locator_wait_for(&tiers.served, &page_id, served_page, &params).await;
        if expect_served {
            result
                .unwrap_or_else(|err| panic!("expected `{selector}` to resolve enabled: {err:?}"));
        } else {
            let err =
                result.expect_err("expected non-enabled or frame-scoped wait to escalate/refuse");
            assert_eq!(err.code(), "browser_required");
        }

        live.finish().await;
    });
}

/// Plain locator waits on document tiers MUST validate selector syntax via
/// `goodfetch_page::locator::validate` before matching or escalating, returning
/// `selector_invalid` immediately (never `Ok` via `dom_query::HasText` and
/// never `browser_required` / escalation).
#[rstest::rstest]
#[case::has_text("button:has-text(\"Ready\")")]
#[case::text_engine("text=Ready")]
#[case::role_engine("role=button")]
#[case::css_engine("css=button")]
#[case::internal_engine("internal:text=Ready")]
#[case::chain_combinator("body >> button")]
#[case::visible_pseudo("button:visible")]
#[case::empty_xpath("xpath=")]
#[case::empty_selector("")]
fn http_tier_locator_waits_reject_invalid_plain_selectors_with_selector_invalid(
    #[case] selector: &str,
) {
    use goodfetch_engine::ParsedUrl;
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_page::page_value::{RemovedFieldsSlot, ServedDocument};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::page::waits::{
        Count, ElementState, LocatorWaitForParams, WaitForCountParams,
    };
    use goodfetch_protocol::page::{Locator, PageId};

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let tiers = super::FetchTiers::new();
        let (of_run, second_copies) = test_run_hand_over(&live);
        let doc_url = ParsedUrl::parse("https://site.test/").unwrap();
        let document = Arc::new(ServedDocument {
            run: Arc::clone(&live.browser),
            url: doc_url.clone(),
            base_url: doc_url,
            html: bytestring::ByteString::from_static(
                r#"<!doctype html><html><body><button id="ready">Ready</button></body></html>"#,
            ),
            extractor: None,
            tree: None,
            formats: None,
            removed_fields: Arc::new(RemovedFieldsSlot::default()),
        });
        let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
        let (http, _) = loopback_browser_run_tier(&resolved);

        let page_id = PageId("invalid-selector-http-page".to_owned());
        let hand_over = test_hand_over(
            &of_run,
            &second_copies,
            "req-invalid-selector",
            1,
            Arc::new(ToggleLease {
                released: crate::sync::Mutex::new(false),
            }),
        );
        tiers
            .served
            .insert_test_discovered_api_page(&page_id, document, http, hand_over);
        let served_page = tiers.served_page(&page_id).expect("served page open");

        for state in [ElementState::Attached, ElementState::Enabled] {
            let wait_params = LocatorWaitForParams {
                locator: Locator::new(page_id.clone(), selector),
                state: Some(state),
                timeout: None,
            };
            let wait_err = super::calls::locator_wait_for(
                &tiers.served,
                &page_id,
                Arc::clone(&served_page),
                &wait_params,
            )
            .await
            .expect_err("invalid plain selector must fail locator_wait_for");
            assert_eq!(
                wait_err.code(),
                "selector_invalid",
                "locator_wait_for({selector:?}, {state:?}) returned {wait_err:?}"
            );
        }

        let count_params = WaitForCountParams {
            locator: Locator::new(page_id.clone(), selector),
            count: Count {
                min: Some(1),
                max: None,
            },
            timeout: None,
        };
        let count_err = super::calls::locator_wait_for_count(
            &tiers.served,
            &page_id,
            served_page,
            &count_params,
        )
        .await
        .expect_err("invalid plain selector must fail locator_wait_for_count");
        assert_eq!(
            count_err.code(),
            "selector_invalid",
            "locator_wait_for_count({selector:?}) returned {count_err:?}"
        );
        assert!(
            tiers
                .served_page(&page_id)
                .expect("page remains open")
                .escalated()
                .is_none(),
            "validation failure must not escalate the page"
        );

        live.finish().await;
    });
}

/// Selectors using pseudo-classes `dom_query` does not faithfully match
/// (stateful `:not(:disabled)`, non-standard `:contains(...)`) MUST escalate
/// (`browser_required` on a forced tier, `attempt_ended` under `auto`) across
/// `locator_wait_for` and `locator_wait_for_count`.
#[rstest::rstest]
#[case::not_disabled_forced("button:not(:disabled)", true)]
#[case::not_disabled_auto("button:not(:disabled)", false)]
#[case::contains_forced("button:contains(\"Ready\")", true)]
#[case::contains_auto("button:contains(\"Ready\")", false)]
fn http_tier_locator_waits_escalate_unsupported_css_pseudos(
    #[case] selector: &str,
    #[case] forced: bool,
) {
    use bytes::Bytes;
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::page::Locator;
    use goodfetch_protocol::page::waits::{
        Count, ElementState, LocatorWaitForParams, WaitForCountParams,
    };
    use url::Url;

    use crate::choice::{Forced, TierChoice};
    use crate::untouched::{UntouchedDemand, UntouchedReaders};

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let tiers = super::FetchTiers::new();
        let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
        let http = tiers
            .built(&live.browser, &live.context, &resolved, None)
            .await
            .expect("build HttpTier");
        let (of_run, second_copies) = test_run_hand_over(&live);
        let work = of_run.run.identity.metrics().counted_work();
        let choice = TierChoice {
            tier: FetchTier::Http,
            forced: forced.then_some(Forced {
                label: None,
                strict_http: false,
            }),
        };
        let expected_code = if forced {
            "browser_required"
        } else {
            "attempt_ended"
        };
        let html = Bytes::from_static(
            br#"<!doctype html><html><body><button id="off" disabled>Ready</button></body></html>"#,
        );

        for (idx, is_count) in [(0, false), (1, true)] {
            let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
                released: crate::sync::Mutex::new(false),
            });
            let ho = hand_over_with(
                &test_hand_over(
                    &of_run,
                    &second_copies,
                    &format!("req-pseudo-{idx}"),
                    1,
                    lease,
                ),
                |ho| {
                    ho.untouched = Arc::new(UntouchedReaders::of(UntouchedDemand::default(), work));
                },
            );
            let _guard = tiers.attempt_pages(Arc::clone(&ho));
            let page_id = tiers
                .serve_saved(
                    &http,
                    &live.browser,
                    &choice,
                    &ho,
                    Url::parse("https://site.test/").unwrap(),
                    200,
                    vec![("Content-Type".to_owned(), "text/html".to_owned())],
                    html.clone(),
                    None,
                )
                .await
                .expect("serve_saved html");
            let served_page = tiers.served_page(&page_id).expect("served page open");

            let err = if is_count {
                let params = WaitForCountParams {
                    locator: Locator::new(page_id.clone(), selector),
                    count: Count {
                        min: Some(1),
                        max: None,
                    },
                    timeout: None,
                };
                super::calls::locator_wait_for_count(&tiers.served, &page_id, served_page, &params)
                    .await
                    .expect_err("unsupported CSS pseudo must escalate wait_for_count")
            } else {
                let params = LocatorWaitForParams {
                    locator: Locator::new(page_id.clone(), selector),
                    state: Some(ElementState::Attached),
                    timeout: None,
                };
                super::calls::locator_wait_for(&tiers.served, &page_id, served_page, &params)
                    .await
                    .expect_err("unsupported CSS pseudo must escalate wait_for")
            };
            assert_eq!(
                err.code(),
                expected_code,
                "selector={selector:?} forced={forced} is_count={is_count} returned {err:?}"
            );
        }

        live.finish().await;
    });
}

async fn send_rpc_reply(
    writer: &mut goodfetch_engine::transport::ConnectionWriter,
    lines: &mut tokio::io::Lines<
        tokio::io::BufReader<goodfetch_engine::transport::ConnectionReader>,
    >,
    msg: &serde_json::Value,
) -> serde_json::Value {
    use tokio::io::AsyncWriteExt as _;

    let mut bytes = serde_json::to_vec(msg).unwrap();
    bytes.push(b'\n');
    writer.write_all(&bytes).await.unwrap();
    writer.flush().await.unwrap();
    let line = lines.next_line().await.unwrap().unwrap();
    serde_json::from_str(&line).unwrap()
}

/// Starts a live in-memory Foxhound engine with `goodfetch_page` wired to `tiers`,
/// so JSON-RPC calls (`page.read`, `page.formats`, `page.locate_text`,
/// `page.suggest_related`) traverse the real `FetchTiers` guard and `ServedDocument` seam.
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture runs an in-memory engine task on the test runtime"
)]
#[expect(
    clippy::disallowed_types,
    reason = "test fixture captures RunParts once across a oneshot channel"
)]
async fn start_live_with_pages(tiers: super::FetchTiers) -> LiveRun {
    use goodfetch_engine::transport::{self, Network};
    use goodfetch_engine::{
        CallContext, CallError, Channel, Composition, Contribution, Engine, Handler, Identity,
    };
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use serde_json::{Value, json};
    use tokio::io::AsyncBufReadExt as _;

    let env = goodfetch_test_support::TestEnv::new();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let slot: CapturedRunSlot = Arc::new(std::sync::Mutex::new(Some(tx)));
    let capture = Contribution::new("test").with_handler(Handler::new(
        &CAPTURE_RUN,
        move |params: Value, context: CallContext| {
            let slot = Arc::clone(&slot);
            async move {
                let captured = capture_run_parts(&context, params.get("settings")).await;
                if let Some(tx) = slot.lock().unwrap().take() {
                    let _ = tx.send(captured);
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
            .with(goodfetch_frontier::contribution())
            .with(goodfetch_page::contribution_with(
                (Vec::new(), goodfetch_page::Launcher::Executable),
                tiers,
                Arc::new(TestNoBlocks),
            ))
            .with(capture),
    )
    .unwrap();

    let dependencies =
        test_live_dependencies(&env, std::collections::BTreeMap::new(), Clock::system());
    let (network, dialer) = transport::in_memory();
    let server = tokio::spawn(async move {
        engine
            .run_attached(Network::InMemory(network), dependencies)
            .await
            .unwrap();
    });

    let (reader, mut writer) = dialer.connect().await.unwrap().split();
    let mut lines = tokio::io::BufReader::new(reader).lines();
    send_rpc(
        &mut writer,
        &mut lines,
        &json!({
            "jsonrpc": "2.0", "id": 1, "method": "hello",
            "params": {
                "protocol_version": "0.1", "surface": "rust",
                "needs": "foxhound", "product_version": "1.4.0",
            },
        }),
    )
    .await;
    send_rpc(
        &mut writer,
        &mut lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "test.capture_run",
            "params": {
                "settings": {
                    "site_preferences": { "respect_robots_txt": false },
                    "fetch": { "block_classification": false },
                }
            }
        }),
    )
    .await;
    let (parts, engine_ctx, context, second_copies) = rx.await.unwrap();
    let browser = goodfetch_page::BrowserRun::of(&parts, &engine_ctx);
    LiveRun {
        parts,
        browser,
        engine: engine_ctx,
        context,
        second_copies,
        env,
        writer,
        lines,
        next_id: 4,
        server,
    }
}

/// Non-document responses on both the HTTP document tier and a browser-held
/// `NotDocument` page refuse `page.locate_text`, `page.suggest_related`, and
/// `page.read` immediately with `response_not_document` and zero escalation
/// (Spec #4756 / ADR 0119).
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives in-memory FetchTiers + goodfetch-page RPC check"
)]
#[tokio::test]
async fn not_document_refuses_locate_text_suggest_related_and_read_with_zero_escalation() {
    use bytes::Bytes;
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::page::PageId;
    use serde_json::json;
    use url::Url;

    use crate::choice::TierChoice;
    use crate::content_types::ContentTypes;
    use crate::untouched::{UntouchedDemand, UntouchedReaders};

    let hits = Arc::new(crate::sync::Mutex::new(Vec::new()));
    let transport: Arc<dyn crate::driver::Transport> = Arc::new(RouteTransport {
        routes: scripted_fetch_routes(),
        hits,
    });
    let tiers = super::FetchTiers::serving(transport);
    let mut live = start_live_with_pages(tiers.clone()).await;

    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let http = tiers
        .built(&live.browser, &live.context, &resolved, None)
        .await
        .expect("build HttpTier");
    let (of_run, second_copies) = test_run_hand_over(&live);
    let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
        released: crate::sync::Mutex::new(false),
    });
    let base = test_hand_over(&of_run, &second_copies, "req-json", 1, lease);
    let work = of_run.run.identity.metrics().counted_work();
    let ho = hand_over_with(&base, |inputs| {
        inputs.untouched = Arc::new(UntouchedReaders::of(UntouchedDemand::default(), work));
        inputs.content_types = ContentTypes::of(&json!(["application/json"])).unwrap();
    });
    let guard = tiers.attempt_pages(Arc::clone(&ho));

    // 1. Served non-document page (`application/json`, unforced `auto` tier).
    let choice_auto = TierChoice {
        tier: FetchTier::Http,
        forced: None,
    };
    let json_page = tiers
        .serve_saved(
            &http,
            &live.browser,
            &choice_auto,
            &ho,
            Url::parse("http://shop.test/data.json").unwrap(),
            200,
            vec![("Content-Type".to_owned(), "application/json".to_owned())],
            Bytes::from_static(br#"{"price": 19.99}"#),
            None,
        )
        .await
        .expect("serve_saved json");

    let locate_err = send_rpc_reply(
        &mut live.writer,
        &mut live.lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "page.locate_text",
            "params": {
                "page_id": json_page.0,
                "query": { "kind": "literal", "needle": "19.99" }
            }
        }),
    )
    .await;
    assert_eq!(
        locate_err["error"]["data"]["code"], "response_not_document",
        "{locate_err}"
    );
    assert_eq!(
        locate_err["error"]["data"]["content_type"],
        "application/json"
    );
    assert_eq!(locate_err["error"]["data"]["call"], "page.locate_text");

    let suggest_err = send_rpc_reply(
        &mut live.writer,
        &mut live.lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "page.suggest_related",
            "params": {
                "page_id": json_page.0,
                "example": {
                    "revision": "rev-1",
                    "locator": { "kind": "selector", "selector": "span.price" }
                }
            }
        }),
    )
    .await;
    assert_eq!(
        suggest_err["error"]["data"]["code"], "response_not_document",
        "{suggest_err}"
    );
    assert_eq!(
        suggest_err["error"]["data"]["content_type"],
        "application/json"
    );
    assert_eq!(suggest_err["error"]["data"]["call"], "page.suggest_related");

    let read_err = send_rpc_reply(
        &mut live.writer,
        &mut live.lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "page.read",
            "params": {
                "page_id": json_page.0,
                "fields": {
                    "title": { "locator": { "kind": "css", "selector": "h1" } }
                }
            }
        }),
    )
    .await;
    assert_eq!(
        read_err["error"]["data"]["code"], "response_not_document",
        "{read_err}"
    );
    assert_eq!(read_err["error"]["data"]["call"], "page.read");
    assert_eq!(
        tiers
            .served
            .served_page(&json_page)
            .expect("served json page")
            .escalated(),
        None,
        "response_not_document must never escalate"
    );

    // 2. Browser-held `NotDocument` (`application/octet-stream`) refuses both too.
    let bin_page = PageId("browser-bin-4756".to_owned());
    tiers.served.learn_browser_not_document(
        &ho,
        &bin_page,
        super::served::NotDocument::new(
            "application/octet-stream".to_owned(),
            None,
            "req-bin-4756".to_owned(),
            Bytes::from_static(b"\x00\x01\x02"),
            None,
            Arc::clone(&live.browser),
            None,
        ),
    );
    let bin_locate = send_rpc_reply(
        &mut live.writer,
        &mut live.lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "page.locate_text",
            "params": {
                "page_id": bin_page.0,
                "query": { "kind": "literal", "needle": "x" }
            }
        }),
    )
    .await;
    assert_eq!(
        bin_locate["error"]["data"]["code"], "response_not_document",
        "{bin_locate}"
    );
    assert_eq!(
        bin_locate["error"]["data"]["content_type"],
        "application/octet-stream"
    );

    let bin_suggest = send_rpc_reply(
        &mut live.writer,
        &mut live.lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "page.suggest_related",
            "params": {
                "page_id": bin_page.0,
                "example": {
                    "revision": "rev-1",
                    "locator": { "kind": "element", "element_index": 0 }
                }
            }
        }),
    )
    .await;
    assert_eq!(
        bin_suggest["error"]["data"]["code"], "response_not_document",
        "{bin_suggest}"
    );
    assert_eq!(
        bin_suggest["error"]["data"]["content_type"],
        "application/octet-stream"
    );

    drop(guard);
    live.finish().await;
}

/// HTTP document-tier matrix (`#2402` + Spec `#4756`): 1-field and 20-field
/// `page.read` (including repeated cards keeping a partial row intact, XPath,
/// attributes, regex captures, transforms, fallbacks, and an absent field),
/// `page.formats` (`tables.expand_grid` on a malformed table with both an
/// overlap and a hole), `page.locate_text`, and `page.suggest_related` all
/// execute on the HTTP tier with zero escalation and zero extra parses after
/// `KeptTree` creation.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives in-memory FetchTiers + goodfetch-page RPC matrix"
)]
#[tokio::test]
async fn http_tier_one_and_twenty_field_matrix_with_cards_malformed_table_and_selectors_zero_escalation()
 {
    use bytes::Bytes;
    use goodfetch_counted_work::Row;
    use goodfetch_engine::settings::{Layers, resolve};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::page::PageFormats;
    use goodfetch_protocol::page::read::{PageRead, UnreadReason};
    use goodfetch_protocol::page::selectors::{
        LocateTextResult, MatchSelector, SuggestRelatedResult,
    };
    use goodfetch_protocol::page::tables::{TableAnomaly, TableGridOutcome, TableGridSlot};
    use serde_json::json;
    use url::Url;

    use crate::choice::TierChoice;
    use crate::content_types::ContentTypes;
    use crate::untouched::{UntouchedDemand, UntouchedReaders};

    const MATRIX_HTML: &str = r#"<!doctype html>
<html>
<head>
  <title>Catalog Matrix</title>
  <meta name="description" content="European hardware catalog">
  <link rel="canonical" href="/hardware/matrix">
</head>
<body>
  <header>
    <h1 class="page-title">European Hardware Matrix</h1>
    <span class="sku" data-sku="HW-9000">SKU: HW-9000</span>
    <span class="brand">NordicNet</span>
    <span class="category">Networking</span>
    <data class="unit-price" value="149.50">$149.50</data>
    <span class="currency">EUR</span>
    <time class="updated" datetime="2026-11-15">November 15, 2026</time>
    <span class="stock" data-qty="42">In stock (42)</span>
    <span class="rating">4.8 / 5</span>
    <span class="warranty">24 months</span>
    <span class="origin">Finland</span>
    <span class="weight">320 g</span>
    <a class="spec-sheet" href="/docs/hw-9000.pdf">Datasheet</a>
    <img class="hero" src="/img/hw-9000.png" alt="Hardware hero">
    <span class="fallback-only">Fallback Value</span>
    <ul class="tags"><li>fiber</li><li>poe</li><li>rack</li></ul>
  </header>
  <main>
    <section id="catalog">
      <article class="card" data-sku="sku-1">
        <h2 class="title">Alpha Router</h2>
        <span class="price">$19.99</span>
        <span class="badge">New</span>
      </article>
      <article class="card" data-sku="sku-2">
        <h2 class="title">Beta Switch</h2>
        <span class="price">$29.50</span>
      </article>
      <article class="card" data-sku="sku-3">
        <h2 class="title">Gamma Hub</h2>
        <span class="price">$42.00</span>
        <span class="badge">Sale</span>
      </article>
    </section>
    <table id="malformed">
      <thead><tr><th colspan="2">Spec</th><th>Value</th></tr></thead>
      <tbody>
        <tr><td>A</td><td rowspan="2">B</td><td>C</td></tr>
        <tr><td colspan="2">D</td></tr>
        <tr><td>E</td></tr>
      </tbody>
    </table>
  </main>
  <footer id="site-footer">
    <span class="price">$0.00 promo</span>
  </footer>
</body>
</html>"#;

    let hits = Arc::new(crate::sync::Mutex::new(Vec::new()));
    let transport: Arc<dyn crate::driver::Transport> = Arc::new(RouteTransport {
        routes: scripted_fetch_routes(),
        hits,
    });
    let tiers = super::FetchTiers::serving(transport);
    let mut live = start_live_with_pages(tiers.clone()).await;

    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let http = tiers
        .built(&live.browser, &live.context, &resolved, None)
        .await
        .expect("build HttpTier");
    let (of_run, second_copies) = test_run_hand_over(&live);
    let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
        released: crate::sync::Mutex::new(false),
    });
    let base = test_hand_over(&of_run, &second_copies, "req-matrix", 1, lease);
    let work = of_run.run.identity.metrics().counted_work().clone();
    let ho = hand_over_with(&base, |inputs| {
        inputs.untouched = Arc::new(UntouchedReaders::of(
            UntouchedDemand {
                signs: true,
                keeps: true,
                ..UntouchedDemand::default()
            },
            &work,
        ));
        inputs.content_types = ContentTypes::default();
    });
    let guard = tiers.attempt_pages(Arc::clone(&ho));

    let choice_auto = TierChoice {
        tier: FetchTier::Http,
        forced: None,
    };
    let page = tiers
        .serve_saved(
            &http,
            &live.browser,
            &choice_auto,
            &ho,
            Url::parse("http://shop.test/hardware/matrix").unwrap(),
            200,
            vec![(
                "Content-Type".to_owned(),
                "text/html; charset=utf-8".to_owned(),
            )],
            Bytes::from_static(MATRIX_HTML.as_bytes()),
            None,
        )
        .await
        .expect("serve_saved matrix");

    let parses_after_serve = work.read(Row::PageParses);

    // 1. 1-field `page.read`
    let one_field_reply = send_rpc_reply(
        &mut live.writer,
        &mut live.lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "page.read",
            "params": {
                "page_id": page.0,
                "fields": {
                    "title": { "locator": { "kind": "css", "selector": "h1.page-title" } }
                }
            }
        }),
    )
    .await;
    assert!(one_field_reply.get("result").is_some(), "{one_field_reply}");
    let one_read: PageRead = serde_json::from_value(one_field_reply["result"].clone()).unwrap();
    assert_eq!(one_read.values["title"], json!("European Hardware Matrix"));
    assert_eq!(one_read.unread, []);

    // 2. 20-field `page.read` matrix including repeated cards with intact partial row
    let twenty_fields = json!({
        "f01_title": { "locator": { "kind": "css", "selector": "h1.page-title" } },
        "f02_meta_desc": { "locator": { "kind": "css", "selector": "meta[name='description']" }, "attribute": "content" },
        "f03_canonical": { "locator": { "kind": "css", "selector": "link[rel='canonical']" }, "attribute": "href" },
        "f04_sku_attr": { "locator": { "kind": "css", "selector": ".sku" }, "attribute": "data-sku" },
        "f05_sku_regex": { "locator": { "kind": "css", "selector": ".sku" }, "match": { "pattern": "HW-([0-9]+)", "group": 1 } },
        "f06_brand_xpath": { "locator": { "kind": "xpath", "selector": "//span[@class='brand']" } },
        "f07_category": { "locator": { "kind": "css", "selector": ".category" } },
        "f08_price_num": { "locator": { "kind": "css", "selector": "data.unit-price" }, "transform": { "kind": "number", "locale": "en-US" } },
        "f09_currency": { "locator": { "kind": "css", "selector": ".currency" } },
        "f10_updated_date": { "locator": { "kind": "css", "selector": "time.updated" }, "transform": { "kind": "date", "locale": "en-US" } },
        "f11_stock_qty": { "locator": { "kind": "css", "selector": ".stock" }, "attribute": "data-qty", "transform": { "kind": "number", "locale": "en-US" } },
        "f12_rating": { "locator": { "kind": "css", "selector": ".rating" }, "match": { "pattern": "([0-9]+\\.[0-9]+)", "group": 1 } },
        "f13_warranty": { "locator": { "kind": "css", "selector": ".warranty" } },
        "f14_origin": { "locator": { "kind": "css", "selector": ".origin" } },
        "f15_weight": { "locator": { "kind": "css", "selector": ".weight" } },
        "f16_datasheet": { "locator": { "kind": "css", "selector": "a.spec-sheet" }, "attribute": "href" },
        "f17_hero_img": { "locator": { "kind": "css", "selector": "img.hero" }, "attribute": "src" },
        "f18_fallback": {
            "locator": { "kind": "css", "selector": ".does-not-exist" },
            "fallbacks": [{ "kind": "css", "selector": ".fallback-only" }]
        },
        "f19_tags": { "list": { "locator": { "kind": "css", "selector": "ul.tags > li" } } },
        "f20_cards": {
            "rows": { "kind": "css", "selector": "#catalog > article.card" },
            "fields": {
                "title": { "locator": { "kind": "css", "selector": ".title" } },
                "price": { "locator": { "kind": "css", "selector": ".price" } },
                "badge": { "locator": { "kind": "css", "selector": ".badge" } }
            }
        }
    });
    assert_eq!(twenty_fields.as_object().unwrap().len(), 20);

    let twenty_reply = send_rpc_reply(
        &mut live.writer,
        &mut live.lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "page.read",
            "params": {
                "page_id": page.0,
                "fields": twenty_fields
            }
        }),
    )
    .await;
    assert!(twenty_reply.get("result").is_some(), "{twenty_reply}");
    let twenty_read: PageRead = serde_json::from_value(twenty_reply["result"].clone()).unwrap();
    assert_eq!(twenty_read.values.len(), 20);
    assert_eq!(
        twenty_read.values["f01_title"],
        json!("European Hardware Matrix")
    );
    assert_eq!(
        twenty_read.values["f02_meta_desc"],
        json!("European hardware catalog")
    );
    assert_eq!(
        twenty_read.values["f03_canonical"],
        json!("http://shop.test/hardware/matrix")
    );
    assert_eq!(twenty_read.values["f04_sku_attr"], json!("HW-9000"));
    assert_eq!(twenty_read.values["f05_sku_regex"], json!("9000"));
    assert_eq!(twenty_read.values["f06_brand_xpath"], json!("NordicNet"));
    assert_eq!(twenty_read.values["f08_price_num"], json!(149.5));
    assert_eq!(twenty_read.values["f10_updated_date"], json!("2026-11-15"));
    assert_eq!(twenty_read.values["f11_stock_qty"], json!(42));
    assert_eq!(twenty_read.values["f12_rating"], json!("4.8"));
    assert_eq!(
        twenty_read.values["f16_datasheet"],
        json!("http://shop.test/docs/hw-9000.pdf")
    );
    assert_eq!(
        twenty_read.values["f17_hero_img"],
        json!("http://shop.test/img/hw-9000.png")
    );
    assert_eq!(twenty_read.values["f18_fallback"], json!("Fallback Value"));
    assert_eq!(
        twenty_read.values["f19_tags"],
        json!(["fiber", "poe", "rack"])
    );
    // Partial row (card 2 lacking `.badge`) stays intact with its other fields read.
    assert_eq!(
        twenty_read.values["f20_cards"],
        json!([
            { "title": "Alpha Router", "price": "$19.99", "badge": "New" },
            { "title": "Beta Switch", "price": "$29.50", "badge": null },
            { "title": "Gamma Hub", "price": "$42.00", "badge": "Sale" }
        ])
    );
    assert!(
        twenty_read
            .unread
            .iter()
            .any(|u| u.field.contains("badge") && u.reason == UnreadReason::NoElement),
        "partial row missing badge must be recorded in unread: {:?}",
        twenty_read.unread
    );

    // 3. `page.formats` with `tables.expand_grid` on malformed table (0 escalation).
    let formats_reply = send_rpc_reply(
        &mut live.writer,
        &mut live.lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "page.formats",
            "params": {
                "page_id": page.0,
                "formats": { "tables": { "expand_grid": true } }
            }
        }),
    )
    .await;
    assert!(formats_reply.get("result").is_some(), "{formats_reply}");
    let formats: PageFormats = serde_json::from_value(formats_reply["result"].clone()).unwrap();
    let tables = formats.tables.expect("tables present");
    assert_eq!(tables.len(), 1);
    let Some(TableGridOutcome::Expanded { grid }) = &tables[0].grid else {
        panic!("expected expanded malformed table grid");
    };
    assert!(
        grid.anomalies
            .iter()
            .any(|a| matches!(a, TableAnomaly::Overlap { .. })),
        "malformed table must surface overlap anomaly: {:?}",
        grid.anomalies
    );
    assert!(
        grid.rows.iter().flatten().any(|slot| matches!(
            slot,
            TableGridSlot::Occupied { overlapping_cells, .. } if !overlapping_cells.is_empty()
        )),
        "malformed table grid slot must record overlapping_cells: {:?}",
        grid.rows
    );
    assert!(
        grid.anomalies
            .iter()
            .any(|a| matches!(a, TableAnomaly::Hole { .. })),
        "malformed table must surface hole anomaly: {:?}",
        grid.anomalies
    );

    // 4. `page.locate_text` + `page.suggest_related` on HTTP tier (0 escalation, 0 extra parses).
    let locate_reply = send_rpc_reply(
        &mut live.writer,
        &mut live.lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 23,
            "method": "page.locate_text",
            "params": {
                "page_id": page.0,
                "query": { "kind": "literal", "needle": "$19.99" },
                "scope": "#catalog"
            }
        }),
    )
    .await;
    assert!(locate_reply.get("result").is_some(), "{locate_reply}");
    let located: LocateTextResult = serde_json::from_value(locate_reply["result"].clone()).unwrap();
    let MatchSelector::Unique { selector } = &located.matches[0].selector else {
        panic!("expected unique selector");
    };

    let suggest_reply = send_rpc_reply(
        &mut live.writer,
        &mut live.lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 24,
            "method": "page.suggest_related",
            "params": {
                "page_id": page.0,
                "example": {
                    "revision": located.revision,
                    "locator": { "kind": "selector", "selector": selector }
                },
                "subtree_scope": "#catalog"
            }
        }),
    )
    .await;
    assert!(suggest_reply.get("result").is_some(), "{suggest_reply}");
    let suggested: SuggestRelatedResult =
        serde_json::from_value(suggest_reply["result"].clone()).unwrap();
    assert_ne!(suggested.suggestions.len(), 0);
    let member_texts: Vec<&str> = suggested.suggestions[0]
        .members
        .iter()
        .map(|m| m.text.as_str())
        .collect();
    assert_eq!(member_texts, vec!["$19.99", "$29.50", "$42.00"]);

    // Verify zero escalation and zero extra HTML parses across all 5 HTTP-tier reads!
    assert_eq!(
        tiers
            .served
            .served_page(&page)
            .expect("served page")
            .escalated(),
        None,
        "HTTP-tier page.read + expanded grid + locate_text + suggest_related must cause 0 escalation"
    );
    assert_eq!(
        work.read(Row::PageParses),
        parses_after_serve,
        "KeptTree must serve all 5 reads with 0 extra HTML parses"
    );

    drop(guard);
    live.finish().await;
}

struct ScriptedLightPages {
    html: String,
    next_id: crate::sync::AtomicU64,
    plain_opens: crate::sync::AtomicU64,
    before_nav_opens: crate::sync::AtomicU64,
    click_calls: crate::sync::AtomicU64,
    closed: crate::sync::Mutex<Vec<goodfetch_protocol::page::PageId>>,
}

impl ScriptedLightPages {
    fn new(html: impl Into<String>) -> Self {
        Self {
            html: html.into(),
            next_id: crate::sync::AtomicU64::new(1),
            plain_opens: crate::sync::AtomicU64::new(0),
            before_nav_opens: crate::sync::AtomicU64::new(0),
            click_calls: crate::sync::AtomicU64::new(0),
            closed: crate::sync::Mutex::new(Vec::new()),
        }
    }

    fn navigated(url: &str) -> goodfetch_protocol::page::Navigated {
        let mut headers = std::collections::BTreeMap::new();
        headers.insert(
            "content-type".to_owned(),
            "text/html; charset=utf-8".to_owned(),
        );
        goodfetch_protocol::page::Navigated {
            response: Some(goodfetch_protocol::page::PageResponse {
                url: url.to_owned(),
                status: 200,
                status_text: "OK".to_owned(),
                headers,
                encoding: Some("UTF-8".to_owned()),
                request_id: "light-doc-1".to_owned(),
                from_service_worker: false,
                redirect_chain: Vec::new(),
            }),
        }
    }

    fn next_page_id(&self) -> goodfetch_protocol::page::PageId {
        let n = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        goodfetch_protocol::page::PageId(format!("scripted-light-{n}"))
    }
}

impl goodfetch_page::page_value::BrowserPages for ScriptedLightPages {
    fn open<'a>(
        &'a self,
        _run_id: &'a goodfetch_protocol::run::RunId,
        _pooled: &'a goodfetch_page::page_value::PooledSession,
        own: goodfetch_page::page_value::OwnFetch<'a>,
        _context: &'a goodfetch_engine::CallContext,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<
            (
                goodfetch_protocol::page::PageId,
                goodfetch_protocol::page::Navigated,
            ),
            goodfetch_engine::CallError,
        >,
    > {
        self.plain_opens
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let page_id = self.next_page_id();
        let navigated = Self::navigated(own.url);
        Box::pin(std::future::ready(Ok((page_id, navigated))))
    }

    fn open_with_before_navigation<'a, 'b: 'a>(
        &'a self,
        _run_id: &'a goodfetch_protocol::run::RunId,
        _pooled: &'a goodfetch_page::page_value::PooledSession,
        own: goodfetch_page::page_value::OwnFetch<'a>,
        before_navigate: Option<goodfetch_page::page_value::BeforeNavigate<'b>>,
        _context: &'a goodfetch_engine::CallContext,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<
            (
                goodfetch_protocol::page::PageId,
                goodfetch_protocol::page::Navigated,
            ),
            goodfetch_engine::CallError,
        >,
    > {
        self.before_nav_opens
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let page_id = self.next_page_id();
        let navigated = Self::navigated(own.url);
        Box::pin(async move {
            if let Some(before_navigate) = before_navigate {
                before_navigate(page_id.clone()).await?;
            }
            Ok((page_id, navigated))
        })
    }

    fn close<'a>(
        &'a self,
        page_id: &'a goodfetch_protocol::page::PageId,
    ) -> goodfetch_page::page_value::Opening<'a, ()> {
        self.closed.lock().push(page_id.clone());
        Box::pin(std::future::ready(()))
    }

    fn retire<'a>(
        &'a self,
        _run_id: &'a goodfetch_protocol::run::RunId,
        _pooled: &'a goodfetch_protocol::page::SessionId,
        _context: &'a goodfetch_engine::CallContext,
    ) -> goodfetch_page::page_value::Opening<'a, Result<(), goodfetch_engine::CallError>> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn fetch<'a>(
        &'a self,
        _run_id: &'a goodfetch_protocol::run::RunId,
        _pooled: &'a goodfetch_page::page_value::PooledSession,
        _value: goodfetch_page::page_value::PageValue,
        request: &'a goodfetch_page::page_value::EngineFetch,
        _context: &'a goodfetch_engine::CallContext,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<goodfetch_page::page_value::EngineFetched, goodfetch_engine::CallError>,
    > {
        let url = request.url.clone();
        Box::pin(std::future::ready(Ok(
            goodfetch_page::page_value::EngineFetched {
                url,
                status: 200,
                headers: Vec::new(),
                body: goodfetch_page::page_value::FetchedBody::Whole(Vec::new()),
                forwarded: false,
                observation: goodfetch_page::page_value::FetchObservation::Live,
            },
        )))
    }

    fn document_request<'a>(
        &'a self,
        _run: &'a goodfetch_engine::run_identity::RunIdentity,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<
            Option<goodfetch_page::document_request::DocumentRequest>,
            goodfetch_page::document_request::Unread,
        >,
    > {
        Box::pin(std::future::ready(Ok(None)))
    }

    fn certificate_exception<'a>(
        &'a self,
        _page_id: &'a goodfetch_protocol::page::PageId,
        _host: &'a str,
    ) -> goodfetch_page::page_value::Opening<'a, Option<goodfetch_engine::tls::ExceptionUsed>> {
        Box::pin(std::future::ready(None))
    }

    fn read<'a>(
        &'a self,
        _page_id: &'a goodfetch_protocol::page::PageId,
        _function: &'static str,
        _argument: serde_json::Value,
        _cosmetic: goodfetch_page::page_value::CosmeticSelectors,
        operation: &'static str,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<Option<serde_json::Value>, goodfetch_engine::CallError>,
    > {
        let answer = if operation == "revisit.signature" {
            Some(serde_json::json!({
                "html": self.html,
                "base": "https://shop.test/light",
            }))
        } else {
            None
        };
        Box::pin(std::future::ready(Ok(answer)))
    }

    fn formats<'a>(
        &'a self,
        _page_id: &'a goodfetch_protocol::page::PageId,
        _request: goodfetch_protocol::page::FormatsRequest,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<goodfetch_protocol::page::PageFormats, goodfetch_engine::CallError>,
    > {
        unreachable!("not called by open_light test")
    }

    fn served_formats<'a>(
        &'a self,
        _run: &'a goodfetch_page::BrowserRun,
        _request: goodfetch_protocol::page::FormatsRequest,
        _label: Option<crate::BuiltIn>,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Option<Arc<dyn goodfetch_page::page_value::ServedFormatsAhead>>,
    > {
        Box::pin(std::future::ready(None))
    }

    fn prepare_served_formats(&self, _run: &goodfetch_page::BrowserRun) {}

    fn classify(
        &self,
        _response: &goodfetch_protocol::page::PageResponse,
        _markup: &str,
    ) -> Option<goodfetch_page::blocks::Block> {
        None
    }

    fn discover_links_by_clicking<'a>(
        &'a self,
        _locator: &'a goodfetch_protocol::page::Locator,
        _context: &'a goodfetch_engine::CallContext,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<goodfetch_page::page_value::DiscoveredByClicking, goodfetch_engine::CallError>,
    > {
        self.click_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(std::future::ready(Ok(
            goodfetch_page::page_value::DiscoveredByClicking {
                base_url: "https://shop.test/light".to_owned(),
                urls: Vec::new(),
                aborted: Vec::new(),
                refused: Vec::new(),
            },
        )))
    }
}

struct UnusedTransport;

impl crate::driver::Transport for UnusedTransport {
    fn send<'a>(
        &'a self,
        _hop: &'a crate::driver::Hop,
        _reuse: crate::driver::Reuse,
    ) -> crate::driver::Sending<'a, crate::driver::Sent> {
        unreachable!("scripted BrowserPages open_light must not use HTTP transport")
    }
}

/// Proof for #5167: when `FetchTiers::serves_in_memory` and a scripted
/// `BrowserPages` adapter is registered via `FetchTiers::open_scripted_browser`,
/// `FetchTiers::open_light` opens directly on that `BrowserPages` without
/// launching `lightpanda serve`, forwards `BeforeNavigate` with the opened
/// `PageId`, registers `LightPage` for `browser_signature` / `light_escalated`
/// / `light_exception`, and cleans up on `close_light`, `release_light`, and
/// `AttemptPages` drop.
#[test]
fn open_light_over_scripted_browser_pages_forwards_before_navigate_serves_signature_and_cleans_up()
{
    use std::sync::atomic::Ordering;

    use goodfetch_page::page_value::PooledSession;
    use goodfetch_protocol::browser_cache::PinnedBy;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::foxhound::frontier::{CrawlRequest, HttpMethod};
    use goodfetch_protocol::page::{Locator, PageId};

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let resolved = live
            .browser
            .identity
            .settings()
            .expect("live run has settings")
            .resolved();
        let (http, _) = loopback_browser_run_tier(resolved);
        let transport: Arc<dyn crate::driver::Transport> = Arc::new(UnusedTransport);
        let tiers = super::FetchTiers::serving(transport);
        assert!(tiers.serves_in_memory());
        assert!(!tiers.light_uses_browser());

        let html = "<!doctype html><html><body><main><h1>Light</h1></main></body></html>";
        let scripted = Arc::new(ScriptedLightPages::new(html));
        tiers.open_scripted_browser(
            Arc::clone(&scripted) as Arc<dyn goodfetch_page::page_value::BrowserPages>
        );
        assert!(tiers.light_uses_browser());

        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let pooled = PooledSession {
            id: session("pool-1"),
            source: None,
            source_origin: None,
            address_ordinal: None,
            proxy_kind: None,
            place: goodfetch_page::page_value::HeldPlace::default(),
            local_cdp: None,
        };
        let pinned_by = PinnedBy {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
        };
        let home = live.context.engine().home();
        let auto_choice = crate::choice::TierChoice {
            tier: FetchTier::LightBrowser,
            forced: None,
        };
        let request = CrawlRequest {
            id: "req-1".to_owned(),
            url: "https://shop.test/light".to_owned(),
            label: "page".to_owned(),
            payload: None,
            depth: 0,
            method: HttpMethod::get(),
            headers: std::collections::BTreeMap::new(),
            body: None,
        };

        // 1. BeforeNavigate receives the opened PageId; browser_signature hashes
        // rendered HTML; light_exception is None; light_escalated records an
        // unserved call; close_light clears light_pages.
        let hand_over = test_hand_over(&of_run, &second_copies, "req-1", 1, Arc::clone(&lease));
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));
        let seen_before_nav = crate::sync::Mutex::new(Vec::<PageId>::new());
        let before_nav_cb = |page_id: PageId| {
            let slot = &seen_before_nav;
            Box::pin(async move {
                slot.lock().push(page_id);
                Ok(())
            })
                as goodfetch_page::page_value::Opening<'_, Result<(), goodfetch_engine::CallError>>
        };
        let (page_id, navigated) = tiers
            .open_light(
                &http,
                &live.browser,
                &pooled,
                &request,
                &auto_choice,
                &hand_over,
                (home, &pinned_by),
                Some(&before_nav_cb),
                &live.context,
            )
            .await
            .expect("scripted open_light with BeforeNavigate succeeds");
        assert_eq!(
            navigated.response.as_ref().map(|r| r.url.as_str()),
            Some("https://shop.test/light")
        );
        assert_eq!(
            seen_before_nav.lock().as_slice(),
            std::slice::from_ref(&page_id)
        );
        assert_eq!(scripted.before_nav_opens.load(Ordering::SeqCst), 1);
        assert_eq!(scripted.plain_opens.load(Ordering::SeqCst), 0);
        assert_eq!(tiers.table_counts().light_pages, 1);
        assert!(
            tiers
                .light_exception(&page_id, "https://shop.test/light")
                .is_none()
        );
        assert!(tiers.light_escalated(&page_id).is_none());

        let sig = tiers
            .browser_signature(
                &live.browser.identity,
                &page_id,
                "https://shop.test/light",
                None,
            )
            .await
            .expect("browser_signature succeeds")
            .expect("scripted read returns signature");
        let expected_sig = goodfetch_extractor::page_signature(
            &goodfetch_extractor::Document {
                html,
                url: "https://shop.test/light",
                base_url: "https://shop.test/light",
                serialization: goodfetch_extractor::Serialization::Served,
            },
            super::provenance::chosen_extractor(&live.browser.identity, None).extractor(),
            live.browser.identity.metrics().counted_work(),
        );
        assert_eq!(sig, expected_sig);

        let locator = Locator::new(page_id.clone(), "a.more");
        let _ = tiers
            .discover_links_by_clicking(&locator, &live.context)
            .await
            .expect_err("clicking links on light_browser under auto escalates");
        assert!(tiers.light_escalated(&page_id).is_some());

        tiers.close_light(&page_id).await;
        assert_eq!(tiers.table_counts().light_pages, 0);
        assert_eq!(tiers.table_counts().own_browser_owners, 0);
        assert!(scripted.closed.lock().contains(&page_id));
        drop(attempt_pages);
        assert!(tiers.table_counts().is_empty());

        // 2. Without BeforeNavigate, open() is called (zero hook overhead), and
        // release_light clears light_pages.
        let hand_over_2 = test_hand_over(&of_run, &second_copies, "req-2", 1, Arc::clone(&lease));
        let attempt_pages_2 = tiers.attempt_pages(Arc::clone(&hand_over_2));
        let (page_id_2, _) = tiers
            .open_light(
                &http,
                &live.browser,
                &pooled,
                &request,
                &auto_choice,
                &hand_over_2,
                (home, &pinned_by),
                None,
                &live.context,
            )
            .await
            .expect("scripted open_light without BeforeNavigate succeeds");
        assert_eq!(scripted.plain_opens.load(Ordering::SeqCst), 1);
        assert_eq!(tiers.table_counts().light_pages, 1);
        tiers.release_light(&page_id_2);
        assert_eq!(tiers.table_counts().light_pages, 0);
        drop(attempt_pages_2);
        assert!(tiers.table_counts().is_empty());

        // 3. Dropping AttemptPages without close_light/release_light leaves zero
        // table entries.
        let hand_over_3 = test_hand_over(&of_run, &second_copies, "req-3", 1, Arc::clone(&lease));
        let attempt_pages_3 = tiers.attempt_pages(Arc::clone(&hand_over_3));
        let (_page_id_3, _) = tiers
            .open_light(
                &http,
                &live.browser,
                &pooled,
                &request,
                &auto_choice,
                &hand_over_3,
                (home, &pinned_by),
                None,
                &live.context,
            )
            .await
            .expect("scripted open_light for drop test succeeds");
        assert_eq!(tiers.table_counts().light_pages, 1);
        drop(attempt_pages_3);
        assert!(tiers.table_counts().is_empty());

        live.finish().await;
    });
}

#[derive(Clone, Copy)]
enum UnsendableLightRequest {
    PostMethod,
    RequestBody,
    CustomHeader,
    SecretHeader,
}

/// Proof for #5167 (`std B-1`): unsendable `light_browser` requests (non-GET
/// method, request body, custom header, or secret header) fail with
/// `browser_required` before opening a page.
#[rstest::rstest]
#[case::post_method(UnsendableLightRequest::PostMethod)]
#[case::request_body(UnsendableLightRequest::RequestBody)]
#[case::custom_header(UnsendableLightRequest::CustomHeader)]
#[case::secret_header(UnsendableLightRequest::SecretHeader)]
fn open_light_over_scripted_browser_pages_rejects_unsendable_request_before_opening(
    #[case] kind: UnsendableLightRequest,
) {
    use std::sync::atomic::Ordering;

    use goodfetch_page::page_value::PooledSession;
    use goodfetch_protocol::browser_cache::PinnedBy;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::foxhound::frontier::{CrawlRequest, HttpBody, HttpMethod};
    use goodfetch_protocol::page::request::SecretHeader;

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let resolved = live
            .browser
            .identity
            .settings()
            .expect("live run has settings")
            .resolved();
        let (http, _) = loopback_browser_run_tier(resolved);
        let tiers = super::FetchTiers::serving(Arc::new(UnusedTransport));
        let scripted = Arc::new(ScriptedLightPages::new("<html></html>"));
        tiers.open_scripted_browser(
            Arc::clone(&scripted) as Arc<dyn goodfetch_page::page_value::BrowserPages>
        );
        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let mut hand_over = (*test_hand_over(&of_run, &second_copies, "req-bad", 1, lease)).clone();
        let pooled = PooledSession {
            id: session("pool-unsendable"),
            source: None,
            source_origin: None,
            address_ordinal: None,
            proxy_kind: None,
            place: goodfetch_page::page_value::HeldPlace::default(),
            local_cdp: None,
        };
        let pinned_by = PinnedBy {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
        };
        let home = live.context.engine().home();
        let forced_choice = crate::choice::TierChoice {
            tier: FetchTier::LightBrowser,
            forced: Some(crate::choice::Forced {
                label: None,
                strict_http: false,
            }),
        };
        let mut request = CrawlRequest {
            id: "req-bad".to_owned(),
            url: "https://shop.test/light".to_owned(),
            label: "page".to_owned(),
            payload: None,
            depth: 0,
            method: HttpMethod::get(),
            headers: std::collections::BTreeMap::new(),
            body: None,
        };
        match kind {
            UnsendableLightRequest::PostMethod => {
                request.method = HttpMethod::parse("POST").unwrap();
            }
            UnsendableLightRequest::RequestBody => {
                request.body = Some(HttpBody::new(b"payload".to_vec()));
            }
            UnsendableLightRequest::CustomHeader => {
                request
                    .headers
                    .insert("x-custom".to_owned(), "1".to_owned());
            }
            UnsendableLightRequest::SecretHeader => {
                let mut secrets = std::collections::BTreeMap::new();
                secrets.insert(
                    "authorization".to_owned(),
                    SecretHeader::Value {
                        placeholder: "token".to_owned(),
                        prefix: Some("Bearer ".to_owned()),
                    },
                );
                hand_over = hand_over.with_secret_headers(secrets);
            }
        }
        let hand_over = Arc::new(hand_over);

        let err = tiers
            .open_light(
                &http,
                &live.browser,
                &pooled,
                &request,
                &forced_choice,
                &hand_over,
                (home, &pinned_by),
                None,
                &live.context,
            )
            .await
            .expect_err("unsendable light_browser request must fail before opening");
        assert_eq!(
            err.code(),
            goodfetch_protocol::foxhound::fetch::BROWSER_REQUIRED.name,
            "{err}"
        );
        assert_eq!(
            scripted.plain_opens.load(Ordering::SeqCst)
                + scripted.before_nav_opens.load(Ordering::SeqCst),
            0,
            "unsendable requests must not open a page"
        );
        assert!(tiers.table_counts().is_empty());

        live.finish().await;
    });
}

#[derive(Clone, Copy)]
enum NonPdfPreParseRefusal {
    Passages,
    Resolve,
    Selection,
}

/// Non-PDF built-in documents on `SelectedBuiltinDoc` refuse `passages`,
/// `resolve`, and `selection` before parsing (zero `PageDocumentParses` and
/// zero `PageAnalysisHandoffs`) (`#5152`, `#5160`).
#[rstest::rstest]
#[case::passages(NonPdfPreParseRefusal::Passages)]
#[case::resolve(NonPdfPreParseRefusal::Resolve)]
#[case::selection(NonPdfPreParseRefusal::Selection)]
fn selected_non_pdf_builtin_doc_refuses_passages_resolve_and_selection_pre_parse(
    #[case] refusal: NonPdfPreParseRefusal,
) {
    use goodfetch_counted_work::Row;
    use goodfetch_protocol::page::passages::{PassageRef, PassageSelection, RangeUnit};
    use goodfetch_protocol::page::{Asked, FormatsRequest};

    let (req, resolve, selection) = match refusal {
        NonPdfPreParseRefusal::Passages => (
            FormatsRequest {
                passages: Some(Asked),
                ..FormatsRequest::default()
            },
            None,
            None,
        ),
        NonPdfPreParseRefusal::Resolve => (
            FormatsRequest::default(),
            Some(PassageRef {
                source_sha256: "0".repeat(64),
                extraction: "pdf_reader@1|full|full|rules:1|clean:none".to_owned(),
                start: 0,
                end: 5,
                unit: RangeUnit::Utf8Bytes,
                page: None,
                excerpt: None,
            }),
            None,
        ),
        NonPdfPreParseRefusal::Selection => (
            FormatsRequest::default(),
            None,
            Some(PassageSelection {
                query: Some("guide".to_owned()),
                rank: None,
                max_tokens: Some(32),
                token_count: None,
                numbered_links: false,
            }),
        ),
    };

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let md_bytes = bytes::Bytes::from_static(
            b"# Notes\n\nRead [Guide](https://example.test/guide) and [API](https://example.test/api).\n",
        );
        let selected = super::selected_doc::SelectedBuiltinDoc::new(
            "text/markdown".to_owned(),
            "https://docs.test/notes.md".to_owned(),
            Some("utf-8".to_owned()),
            None,
            md_bytes,
            Arc::clone(&live.browser),
        );
        let work = live.browser.identity.metrics().counted_work().clone();

        let err = selected
            .formats_with_options(req, resolve, selection)
            .await
            .expect_err("passages/resolve/selection must be refused on non-PDF");
        assert_eq!(err.code(), "convert_format_unsupported");
        assert_eq!(
            err.details()
                .and_then(|d| d.get("reason"))
                .and_then(|v| v.as_str()),
            Some("incompatible_formats")
        );
        assert_eq!(work.read(Row::PageDocumentParses), 0);
        assert_eq!(work.read(Row::PageAnalysisHandoffs), 0);
        assert_eq!(work.read(Row::HandlerAnalysisHandoffs), 0);

        live.finish().await;
    });
}

/// Regression proof for #5170 (`disp B-4`): `HandOver::with_navigation_cancelled`
/// allocates isolated `BrowserStop` and `BrowserChain` cells so a detached losing
/// tier-race navigation cannot pollute an escalating parent attempt's stop reason
/// or redirect chain, while retaining its own isolated chain if it wins.
#[test]
fn hand_over_with_navigation_cancelled_isolates_browser_stop_and_browser_chain() {
    use bytes::Bytes;
    use goodfetch_protocol::foxhound::frontier::HttpMethod;
    use goodfetch_protocol::page::ResponseRedirect;

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let parent = test_hand_over(&of_run, &second_copies, "req-race", 1, lease);
        parent.start_browser_chain(
            "https://shop.test/parent",
            &HttpMethod::get(),
            Some(Bytes::from_static(b"parent-body")),
        );

        let (nav_ho, cancel) = parent.with_navigation_cancelled();

        nav_ho.record_browser_stop(crate::chain::Stop::RobotsTxtUnreachable {
            message: "loser navigation stop".to_owned(),
            on_own_domain: true,
        });
        nav_ho.start_browser_chain(
            "https://shop.test/loser-start",
            &HttpMethod::parse("POST").unwrap(),
            Some(Bytes::from_static(b"loser-body")),
        );
        nav_ho.record_observed_browser_chain(
            &[ResponseRedirect {
                url: "https://shop.test/loser-start".to_owned(),
                status: 307,
                refresh: false,
            }],
            "https://shop.test/loser-end",
        );

        assert!(
            parent.take_browser_stop().is_none(),
            "parent browser_stop must not be mutated by nav_hand_over"
        );
        assert!(
            parent.browser_redirects().is_empty(),
            "parent browser_chain redirects must not be mutated by nav_hand_over"
        );
        let parent_final = parent
            .browser_final_hop("https://shop.test/parent")
            .expect("parent final_hop parses");
        assert_eq!(parent_final.method, HttpMethod::get());
        assert_eq!(
            parent_final.body.as_deref(),
            Some(b"parent-body".as_slice()),
            "parent browser_chain body must not be clobbered by nav_hand_over"
        );

        assert!(
            nav_ho.take_browser_stop().is_some(),
            "nav_hand_over must keep its own browser_stop"
        );
        assert_eq!(
            nav_ho.browser_redirects().len(),
            1,
            "nav_hand_over must keep its own redirect chain for winning races"
        );
        let nav_final = nav_ho
            .browser_final_hop("https://shop.test/loser-end")
            .expect("nav final_hop parses");
        assert_eq!(nav_final.method, HttpMethod::parse("POST").unwrap());
        assert_eq!(nav_final.body.as_deref(), Some(b"loser-body".as_slice()));

        cancel.cancel();
        assert!(nav_ho.is_navigation_cancelled());
        assert!(!parent.is_navigation_cancelled());

        live.finish().await;
    });
}

/// Regression proof for #5167 (`disp B-3`): `FetchTiers::open_light` registers
/// `LightPage` before invoking `BeforeNavigate`, so `discover_links_by_clicking`,
/// `Layout`/`Gesture` RPC guards (`page.aria_snapshot`), and `page.request` HTTP
/// routing all hit `light_pages` inside the hook, and bodies recorded during the
/// hook stay readable via `response.body` after `open_light` returns.
#[test]
fn open_light_registers_light_page_before_before_navigate_so_guards_and_page_request_apply() {
    use std::sync::atomic::Ordering;

    use goodfetch_page::page_value::PooledSession;
    use goodfetch_protocol::browser_cache::PinnedBy;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::foxhound::fetch::{BROWSER_REQUIRED, FetchTier};
    use goodfetch_protocol::foxhound::frontier::{CrawlRequest, HttpMethod};
    use goodfetch_protocol::page::{Locator, PageId};
    use serde_json::json;

    goodfetch_test_support::runtime().block_on(async {
        let hits = Arc::new(crate::sync::Mutex::new(Vec::new()));
        let transport: Arc<dyn crate::driver::Transport> = Arc::new(RouteTransport {
            routes: scripted_fetch_routes(),
            hits: Arc::clone(&hits),
        });
        let tiers = super::FetchTiers::serving(transport);
        let scripted = Arc::new(ScriptedLightPages::new(
            "<!doctype html><html><body><h1>Light</h1></body></html>",
        ));
        tiers.open_scripted_browser(
            Arc::clone(&scripted) as Arc<dyn goodfetch_page::page_value::BrowserPages>
        );
        let mut live = LiveRun::start_with_tiers(tiers.clone()).await;
        let run_map = json!({
            "site_preferences.respect_robots_txt": false,
        });
        let run_layer = goodfetch_engine::settings::Values::read(
            goodfetch_protocol::settings::SettingsLayer::Run,
            run_map.as_object().unwrap(),
            Product::Foxhound,
        )
        .unwrap();
        let layers = goodfetch_engine::settings::Layers {
            run: run_layer,
            ..goodfetch_engine::settings::Layers::default()
        };
        let resolved =
            goodfetch_engine::settings::resolve(&layers, Product::Foxhound, Product::Foxhound)
                .unwrap();
        let http = tiers
            .built(&live.browser, &live.context, &resolved, None)
            .await
            .expect("build HttpTier over RouteTransport");
        let (of_run, second_copies) = test_run_hand_over_with(&live, &layers);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = test_hand_over(&of_run, &second_copies, "req-b3-guard", 1, lease);
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));
        let pooled = PooledSession {
            id: session("pool-b3-1"),
            source: None,
            source_origin: None,
            address_ordinal: None,
            proxy_kind: None,
            place: goodfetch_page::page_value::HeldPlace::default(),
            local_cdp: None,
        };
        let pinned_by = PinnedBy {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
        };
        let home = live.context.engine().home();
        let forced_choice = crate::choice::TierChoice {
            tier: FetchTier::LightBrowser,
            forced: Some(crate::choice::Forced {
                label: None,
                strict_http: false,
            }),
        };
        let request = CrawlRequest {
            id: "req-b3-guard".to_owned(),
            url: "https://shop.test/light".to_owned(),
            label: "page".to_owned(),
            payload: None,
            depth: 0,
            method: HttpMethod::get(),
            headers: std::collections::BTreeMap::new(),
            body: None,
        };

        let rpc = crate::sync::AsyncMutex::new((&mut live.writer, &mut live.lines));
        let hook_request_id = crate::sync::Mutex::new(Option::<String>::None);
        let before_nav_cb = |page_id: PageId| {
            let tiers = &tiers;
            let scripted = &scripted;
            let hits = &hits;
            let context = &live.context;
            let rpc = &rpc;
            let hook_request_id = &hook_request_id;
            Box::pin(async move {
                assert_eq!(
                    tiers.table_counts().light_pages,
                    1,
                    "LightPage must already be registered when BeforeNavigate runs"
                );
                let locator = Locator::new(page_id.clone(), "a.more");
                let click_err = tiers
                    .discover_links_by_clicking(&locator, context)
                    .await
                    .expect_err("discover_links_by_clicking must be guarded inside BeforeNavigate");
                assert_eq!(click_err.code(), BROWSER_REQUIRED.name, "{click_err}");
                assert_eq!(
                    scripted.click_calls.load(Ordering::SeqCst),
                    0,
                    "guarded click must never forward to BrowserPages"
                );

                let mut guard = rpc.lock().await;
                let (writer, lines) = &mut *guard;
                let aria_reply = send_rpc_raw(
                    writer,
                    lines,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": 10,
                        "method": "page.aria_snapshot",
                        "params": { "page_id": page_id },
                    }),
                )
                .await;
                assert_eq!(
                    aria_reply["error"]["data"]["code"],
                    json!(BROWSER_REQUIRED.name),
                    "Layout op page.aria_snapshot must return browser_required inside BeforeNavigate: {aria_reply}"
                );

                let req_reply = send_rpc_raw(
                    writer,
                    lines,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": 11,
                        "method": "page.request",
                        "params": {
                            "page_id": page_id,
                            "url": "http://shop.test/ok",
                        },
                    }),
                )
                .await;
                assert!(
                    req_reply.get("result").is_some(),
                    "page.request inside BeforeNavigate must route over HTTP transport: {req_reply}"
                );
                assert_eq!(
                    hits.lock().len(),
                    1,
                    "page.request inside BeforeNavigate must hit the Session HTTP Transport"
                );
                let req_id = req_reply["result"]["request_id"]
                    .as_str()
                    .expect("page.request returns request_id")
                    .to_owned();
                *hook_request_id.lock() = Some(req_id);
                Ok(())
            })
                as goodfetch_page::page_value::Opening<'_, Result<(), goodfetch_engine::CallError>>
        };

        let (page_id, _) = tiers
            .open_light(
                &http,
                &live.browser,
                &pooled,
                &request,
                &forced_choice,
                &hand_over,
                (home, &pinned_by),
                Some(&before_nav_cb),
                &live.context,
            )
            .await
            .expect("open_light with guarded BeforeNavigate succeeds");
        drop(rpc);

        let recorded_req_id = hook_request_id
            .lock()
            .clone()
            .expect("BeforeNavigate recorded page.request ID");
        let body_reply = send_rpc_raw(
            &mut live.writer,
            &mut live.lines,
            &json!({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "response.body",
                "params": {
                    "page_id": page_id,
                    "request_id": recorded_req_id,
                },
            }),
        )
        .await;
        assert!(
            body_reply.get("result").is_some(),
            "response.body after open_light must still find body stored during BeforeNavigate: {body_reply}"
        );

        tiers.close_light(&page_id).await;
        drop(attempt_pages);
        assert!(tiers.table_counts().is_empty());
        live.finish().await;
    });
}

/// Regression proof for #5167 (`disp B-3`): when a `BeforeNavigate` hook on
/// `light_browser` under `auto` triggers an unserved operation and returns
/// `Ok(())`, `open_light` preserves the `escalated` mark on `LightPage`.
#[test]
fn open_light_preserves_before_navigate_escalation_under_auto() {
    use std::sync::atomic::Ordering;

    use goodfetch_page::page_value::PooledSession;
    use goodfetch_protocol::browser_cache::PinnedBy;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::foxhound::frontier::{CrawlRequest, HttpMethod};
    use goodfetch_protocol::page::{Locator, PageId};

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let resolved = live
            .browser
            .identity
            .settings()
            .expect("live run has settings")
            .resolved();
        let (http, _) = loopback_browser_run_tier(resolved);
        let tiers = super::FetchTiers::serving(Arc::new(UnusedTransport));
        let scripted = Arc::new(ScriptedLightPages::new(
            "<!doctype html><html><body><h1>Auto</h1></body></html>",
        ));
        tiers.open_scripted_browser(
            Arc::clone(&scripted) as Arc<dyn goodfetch_page::page_value::BrowserPages>
        );
        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = test_hand_over(&of_run, &second_copies, "req-b3-auto", 1, lease);
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));
        let pooled = PooledSession {
            id: session("pool-b3-auto"),
            source: None,
            source_origin: None,
            address_ordinal: None,
            proxy_kind: None,
            place: goodfetch_page::page_value::HeldPlace::default(),
            local_cdp: None,
        };
        let pinned_by = PinnedBy {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
        };
        let home = live.context.engine().home();
        let auto_choice = crate::choice::TierChoice {
            tier: FetchTier::LightBrowser,
            forced: None,
        };
        let request = CrawlRequest {
            id: "req-b3-auto".to_owned(),
            url: "https://shop.test/light".to_owned(),
            label: "page".to_owned(),
            payload: None,
            depth: 0,
            method: HttpMethod::get(),
            headers: std::collections::BTreeMap::new(),
            body: None,
        };

        let before_nav_cb = |page_id: PageId| {
            let tiers = &tiers;
            let scripted = &scripted;
            let context = &live.context;
            Box::pin(async move {
                let locator = Locator::new(page_id, "a.more");
                let err = tiers
                    .discover_links_by_clicking(&locator, context)
                    .await
                    .expect_err(
                        "unserved Gesture call under auto must escalate inside BeforeNavigate",
                    );
                assert_eq!(
                    err.code(),
                    goodfetch_protocol::foxhound::crawl::ATTEMPT_ENDED.name,
                    "{err}"
                );
                assert_eq!(scripted.click_calls.load(Ordering::SeqCst), 0);
                Ok(())
            })
                as goodfetch_page::page_value::Opening<'_, Result<(), goodfetch_engine::CallError>>
        };

        let (page_id, _) = tiers
            .open_light(
                &http,
                &live.browser,
                &pooled,
                &request,
                &auto_choice,
                &hand_over,
                (home, &pinned_by),
                Some(&before_nav_cb),
                &live.context,
            )
            .await
            .expect("open_light succeeds when hook absorbs escalation error");
        assert!(
            tiers.light_escalated(&page_id).is_some(),
            "finish_light_page must preserve escalated mark recorded during BeforeNavigate"
        );

        tiers.close_light(&page_id).await;
        drop(attempt_pages);
        assert!(tiers.table_counts().is_empty());
        live.finish().await;
    });
}

/// Regression proof for #5167 (`disp B-3`): when `BeforeNavigate` returns an
/// error, `open_light` cleans up the early-registered `LightPage` entry
/// immediately rather than leaking it in `light_pages`.
#[test]
fn open_light_cleans_up_early_light_page_when_before_navigate_fails() {
    use goodfetch_page::page_value::PooledSession;
    use goodfetch_protocol::browser_cache::PinnedBy;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::foxhound::frontier::{CrawlRequest, HttpMethod};
    use goodfetch_protocol::jsonrpc::ProtocolFailure;
    use goodfetch_protocol::page::PageId;

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let resolved = live
            .browser
            .identity
            .settings()
            .expect("live run has settings")
            .resolved();
        let (http, _) = loopback_browser_run_tier(resolved);
        let tiers = super::FetchTiers::serving(Arc::new(UnusedTransport));
        let scripted = Arc::new(ScriptedLightPages::new("<html></html>"));
        tiers.open_scripted_browser(
            Arc::clone(&scripted) as Arc<dyn goodfetch_page::page_value::BrowserPages>
        );
        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = test_hand_over(&of_run, &second_copies, "req-b3-fail", 1, lease);
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));
        let pooled = PooledSession {
            id: session("pool-b3-fail"),
            source: None,
            source_origin: None,
            address_ordinal: None,
            proxy_kind: None,
            place: goodfetch_page::page_value::HeldPlace::default(),
            local_cdp: None,
        };
        let pinned_by = PinnedBy {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
        };
        let home = live.context.engine().home();
        let auto_choice = crate::choice::TierChoice {
            tier: FetchTier::LightBrowser,
            forced: None,
        };
        let request = CrawlRequest {
            id: "req-b3-fail".to_owned(),
            url: "https://shop.test/light".to_owned(),
            label: "page".to_owned(),
            payload: None,
            depth: 0,
            method: HttpMethod::get(),
            headers: std::collections::BTreeMap::new(),
            body: None,
        };

        let before_nav_cb = |_page_id: PageId| {
            let tiers = &tiers;
            Box::pin(async move {
                assert_eq!(tiers.table_counts().light_pages, 1);
                Err(goodfetch_engine::CallError::protocol(
                    ProtocolFailure::InternalError,
                    "hook aborted navigation",
                ))
            })
                as goodfetch_page::page_value::Opening<'_, Result<(), goodfetch_engine::CallError>>
        };

        let _ = tiers
            .open_light(
                &http,
                &live.browser,
                &pooled,
                &request,
                &auto_choice,
                &hand_over,
                (home, &pinned_by),
                Some(&before_nav_cb),
                &live.context,
            )
            .await
            .expect_err("failed BeforeNavigate must fail open_light");
        assert_eq!(
            tiers.table_counts().light_pages,
            0,
            "failed BeforeNavigate must clean up early LightPage immediately"
        );
        drop(attempt_pages);
        assert!(tiers.table_counts().is_empty());
        live.finish().await;
    });
}

/// Regression proof for #5167 (`disp B-3`): dropping an `open_light` future
/// while suspended inside `BeforeNavigate` cleans up the early-registered
/// `LightPage` via drop guard without leaking `light_pages`.
#[test]
fn open_light_cleans_up_early_light_page_when_cancelled_during_before_navigate() {
    use goodfetch_page::page_value::PooledSession;
    use goodfetch_protocol::browser_cache::PinnedBy;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::foxhound::frontier::{CrawlRequest, HttpMethod};
    use goodfetch_protocol::page::PageId;

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let resolved = live
            .browser
            .identity
            .settings()
            .expect("live run has settings")
            .resolved();
        let (http, _) = loopback_browser_run_tier(resolved);
        let tiers = super::FetchTiers::serving(Arc::new(UnusedTransport));
        let scripted = Arc::new(ScriptedLightPages::new("<html></html>"));
        tiers.open_scripted_browser(
            Arc::clone(&scripted) as Arc<dyn goodfetch_page::page_value::BrowserPages>
        );
        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = test_hand_over(&of_run, &second_copies, "req-b3-cancel", 1, lease);
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));
        let pooled = PooledSession {
            id: session("pool-b3-cancel"),
            source: None,
            source_origin: None,
            address_ordinal: None,
            proxy_kind: None,
            place: goodfetch_page::page_value::HeldPlace::default(),
            local_cdp: None,
        };
        let pinned_by = PinnedBy {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
        };
        let home = live.context.engine().home();
        let auto_choice = crate::choice::TierChoice {
            tier: FetchTier::LightBrowser,
            forced: None,
        };
        let request = CrawlRequest {
            id: "req-b3-cancel".to_owned(),
            url: "https://shop.test/light".to_owned(),
            label: "page".to_owned(),
            payload: None,
            depth: 0,
            method: HttpMethod::get(),
            headers: std::collections::BTreeMap::new(),
            body: None,
        };

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let entered_slot = crate::sync::Mutex::new(Some(entered_tx));
        let before_nav_cb = |_page_id: PageId| {
            let tiers = &tiers;
            let entered_slot = &entered_slot;
            Box::pin(async move {
                assert_eq!(tiers.table_counts().light_pages, 1);
                if let Some(tx) = entered_slot.lock().take() {
                    let _ = tx.send(());
                }
                std::future::pending::<()>().await;
                Ok(())
            })
                as goodfetch_page::page_value::Opening<'_, Result<(), goodfetch_engine::CallError>>
        };

        {
            let opening = tiers.open_light(
                &http,
                &live.browser,
                &pooled,
                &request,
                &auto_choice,
                &hand_over,
                (home, &pinned_by),
                Some(&before_nav_cb),
                &live.context,
            );
            tokio::select! {
                _ = opening => panic!("open_light unexpectedly completed while hook pended"),
                _ = entered_rx => {}
            }
        }

        assert_eq!(
            tiers.table_counts().light_pages,
            0,
            "dropping open_light mid-BeforeNavigate must clean up early LightPage"
        );
        drop(attempt_pages);
        assert!(tiers.table_counts().is_empty());
        live.finish().await;
    });
}

/// Non-PDF built-in documents on `SelectedBuiltinDoc` offload cold parse +
/// projection in one `owner().analysis` handoff, serve warm plain reads
/// synchronously with zero extra handoff, and offload warm
/// `numbered_links: true` reads onto `owner().handler_analysis` (`#5152`,
/// `#5160`).
#[test]
fn selected_non_pdf_builtin_doc_offloads_analysis_and_numbered_links() {
    use goodfetch_counted_work::Row;
    use goodfetch_protocol::page::{
        Asked, FormatsRequest, MarkdownContent, MarkdownFormat, MarkdownOptions,
    };

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let md_bytes = bytes::Bytes::from_static(
            b"# Notes\n\nRead [Guide](https://example.test/guide) and [API](https://example.test/api).\n",
        );
        let selected = super::selected_doc::SelectedBuiltinDoc::new(
            "text/markdown".to_owned(),
            "https://docs.test/notes.md".to_owned(),
            Some("utf-8".to_owned()),
            None,
            md_bytes,
            Arc::clone(&live.browser),
        );
        let work = live.browser.identity.metrics().counted_work().clone();

        // 1. Cold-cache plain read: single `analysis` handoff parses AND projects unnumbered Markdown.
        let cold = selected
            .clone()
            .formats_with_options(
                FormatsRequest {
                    markdown: Some(MarkdownFormat::Asked(Asked)),
                    ..FormatsRequest::default()
                },
                None,
                None,
            )
            .await
            .expect("cold plain read succeeds");
        let cold_md = cold.markdown.as_deref().unwrap_or_default();
        assert!(cold_md.contains("[Guide](https://example.test/guide)"), "{cold_md}");
        assert!(!cold_md.contains("[1]: https://example.test/guide"), "{cold_md}");
        assert_eq!(work.read(Row::PageDocumentParses), 1);
        assert_eq!(work.read(Row::PageAnalysisHandoffs), 1);
        assert_eq!(work.read(Row::HandlerAnalysisHandoffs), 0);

        // 2. Warm-cache plain read stays synchronous with zero extra handoff.
        let warm_plain = selected
            .clone()
            .formats_with_options(
                FormatsRequest {
                    text: Some(Asked),
                    markdown: Some(MarkdownFormat::Asked(Asked)),
                    ..FormatsRequest::default()
                },
                None,
                None,
            )
            .await
            .expect("warm plain read succeeds");
        assert!(warm_plain.text.as_deref().unwrap_or_default().contains("Guide"));
        assert_eq!(work.read(Row::PageDocumentParses), 1);
        assert_eq!(work.read(Row::PageAnalysisHandoffs), 1);
        assert_eq!(work.read(Row::HandlerAnalysisHandoffs), 0);

        // 3. Warm-cache `numbered_links: true` offloads onto `handler_analysis` without re-parsing.
        let numbered = selected
            .clone()
            .formats_with_options(
                FormatsRequest {
                    markdown: Some(MarkdownFormat::Options(MarkdownOptions {
                        content: MarkdownContent::Full,
                        numbered_links: true,
                    })),
                    ..FormatsRequest::default()
                },
                None,
                None,
            )
            .await
            .expect("warm numbered_links succeeds");
        let numbered_md = numbered.markdown.as_deref().unwrap_or_default();
        assert!(
            numbered_md.contains("[1]: https://example.test/guide"),
            "{numbered_md}"
        );
        assert!(
            numbered_md.contains("[2]: https://example.test/api"),
            "{numbered_md}"
        );
        assert_eq!(work.read(Row::PageDocumentParses), 1);
        assert_eq!(work.read(Row::PageAnalysisHandoffs), 1);
        assert_eq!(work.read(Row::HandlerAnalysisHandoffs), 1);

        live.finish().await;
    });
}

/// `SelectedPluginDoc` preserves zero `PageDocumentParses` and zero
/// `PageFileOpens` on the crawl Plugin path: built-in content types with no
/// configured Plugins skip Plugin resolution completely, and an unmatched
/// custom content type resolves without parsing or counting page file opens
/// (`#4860`, `#5160`).
#[test]
fn selected_plugin_doc_counts_zero_document_parses_and_zero_file_opens() {
    use goodfetch_counted_work::Row;
    use goodfetch_protocol::page::{Asked, FormatsRequest, MarkdownFormat};

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let work = live.browser.identity.metrics().counted_work().clone();
        let body = bytes::Bytes::from_static(b"CUSTOM-BYTES-5160");

        // Built-in document type with no configured Plugins skips SelectedPluginDoc completely.
        let pdf_types = crate::content_types::ContentTypes::of(&serde_json::json!([
            "application/pdf",
            "application/x-custom"
        ]))
        .unwrap();
        assert!(
            super::plugin_doc::SelectedPluginDoc::maybe_new(
                "application/pdf",
                &pdf_types,
                "https://docs.test/report.pdf",
                &body,
                &live.browser,
            )
            .is_none(),
            "built-in content type with no configured Plugins must skip SelectedPluginDoc"
        );

        // Selected custom type exercises SelectedPluginDoc::try_formats with zero parses & zero F1 file opens.
        let plugin_doc = super::plugin_doc::SelectedPluginDoc::maybe_new(
            "application/x-custom",
            &pdf_types,
            "https://docs.test/item.custom",
            &body,
            &live.browser,
        )
        .expect("explicitly selected custom MIME type constructs SelectedPluginDoc");
        let result = plugin_doc
            .try_formats(
                &FormatsRequest {
                    markdown: Some(MarkdownFormat::Asked(Asked)),
                    ..FormatsRequest::default()
                },
                None,
                None,
            )
            .await
            .expect("unmatched custom type returns Ok(None)");
        assert!(result.is_none());
        assert_eq!(work.read(Row::PageDocumentParses), 0);
        assert_eq!(work.read(Row::PageParses), 0);
        assert_eq!(work.read(Row::PageFileOpens), 0);

        live.finish().await;
    });
}

/// Every Foxhound Fetch tier `BodyHandle` path (`ServedPage` own body,
/// `BrowserReader` `NotDocument`, and `KeptResponses`) resolves canonical
/// WHATWG `BodyHandle.encoding` (ADR 0119).
/// Covers: `story:11-85`
#[test]
fn fetch_tier_body_handle_encoding_parity() {
    use goodfetch_page::page_value::{
        DocumentReader as _, ObservedResponse, ReadDocument, ResponseObserver as _,
    };
    use goodfetch_protocol::foxhound::crawl::CrawlRequest;
    use goodfetch_protocol::foxhound::fetch::KeptResponseUrl;
    use goodfetch_protocol::foxhound::frontier::HttpMethod;
    use goodfetch_protocol::page::events::RESPONSE_BODY;
    use goodfetch_protocol::page::{BodyHandle, PageId, SessionId};

    const SHIFT_JIS: [u8; 6] = [0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA];

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let tiers = super::FetchTiers::new();
        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = hand_over_with(
            &test_hand_over(&of_run, &second_copies, "req-enc", 1, lease),
            |inputs| {
                inputs.content_types =
                    crate::content_types::ContentTypes::of(&serde_json::json!([
                        "text/html",
                        "text/plain"
                    ]))
                    .unwrap();
            },
        );
        let _attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));

        // 1. BrowserReader::record_not_document preserves raw Content-Type header.
        let reader =
            super::reading::BrowserReader::new(Arc::clone(&tiers.served), Arc::clone(&hand_over));
        let not_doc_page = PageId("not-doc-enc-page".to_owned());
        let not_doc_headers = vec![(
            "Content-Type".to_owned(),
            "text/plain; charset=windows-1252".to_owned(),
        )];
        let not_doc_read = ReadDocument {
            page_id: &not_doc_page,
            request_id: "net-not-doc-1",
            own: true,
            url: "https://shop.test/note.txt",
            status: 200,
            headers: &not_doc_headers,
        };
        let _ = reader.read(&not_doc_read, Some(b"hello \xe9"));
        let Some(super::served::PageCall::Browser(not_doc_state)) =
            tiers.served.page_call(&not_doc_page, None)
        else {
            panic!("not_document browser state recorded");
        };
        let not_doc = (*not_doc_state)
            .into_call_parts()
            .not_document
            .expect("not_document recorded");
        assert_eq!(not_doc.content_type(), "text/plain");
        let not_doc_store = not_doc.into_store_parts();
        assert_eq!(
            not_doc_store.content_type_header.as_deref(),
            Some("text/plain; charset=windows-1252")
        );
        let not_doc_handle = not_doc_store
            .run
            .files
            .store_body(
                not_doc_store.body,
                goodfetch_engine::run_files::BodyEncodingHint::content_type(
                    not_doc_store.content_type_header.as_deref(),
                ),
            )
            .await
            .expect("store NotDocument body");
        assert_eq!(not_doc_handle.encoding, "windows-1252");

        // 2. KeptResponses preserves Content-Type header (case-insensitively) and resolves lazily.
        let kept_cfg = crate::kept_responses::KeptResponsesConfig::compile(
            &[KeptResponseUrl::Glob("**/api/*".to_owned())],
            1024,
        )
        .unwrap();
        let kept = crate::kept_responses::KeptResponses::new("req-enc".to_owned(), kept_cfg, None);
        let kept_page = PageId("kept-enc-page".to_owned());
        kept.bind_page(&kept_page);
        let kept_headers = [(
            "Content-Type".to_owned(),
            "text/plain; charset=sjis".to_owned(),
        )];
        kept.on_response(
            &ObservedResponse {
                page_id: &kept_page,
                request_id: "r-kept-sjis",
                url: "https://shop.test/api/label",
                method: "GET",
                request_headers: &[],
                request_body: None,
                resource_type: "fetch",
                is_main_frame_document: false,
                from_the_network: true,
                body_length: SHIFT_JIS.len(),
                status: 200,
                status_text: "OK",
                headers: &kept_headers,
                from_service_worker: false,
            },
            Some(&SHIFT_JIS),
        );
        let kept_handle = kept
            .body("r-kept-sjis", &live.browser)
            .expect("kept body future")
            .await
            .expect("store kept body");
        assert_eq!(kept_handle.encoding, "Shift_JIS");

        // 3. ServedPage own body (`calls::body`) resolves from response.encoding / Content-Type.
        let transport: Arc<dyn crate::driver::Transport> =
            Arc::new(struct_shift_jis_transport(&SHIFT_JIS));
        let resolved = goodfetch_engine::settings::resolve(
            &goodfetch_engine::settings::Layers::default(),
            goodfetch_protocol::catalog::Product::Foxhound,
            goodfetch_protocol::catalog::Product::Foxhound,
        )
        .unwrap();
        let (mut http, _) = loopback_browser_run_tier(&resolved);
        http.with_test_transport(transport);
        let choice = crate::choice::TierChoice {
            tier: goodfetch_protocol::foxhound::fetch::FetchTier::Http,
            forced: Some(crate::choice::Forced {
                label: Some("default".to_owned()),
                strict_http: false,
            }),
        };
        let crawl_req = CrawlRequest {
            id: "req-enc".to_owned(),
            url: "http://127.0.0.1/sjis".to_owned(),
            label: "default".to_owned(),
            method: HttpMethod::parse("GET").unwrap(),
            headers: std::collections::BTreeMap::new(),
            body: None,
            payload: None,
            depth: 0,
        };
        let session = SessionId("session-enc".to_owned());
        let requester = crate::redundant::Requester {
            request_id: "req-enc",
            session: &session,
            label: "default",
            domain_key: "127.0.0.1",
            second_copies: &second_copies,
            declares_effect: false,
            paid: false,
        };
        let own_page_id = tiers
            .serve(
                &http,
                &live.browser,
                super::ServeRequest {
                    request: &crawl_req,
                    parsed_url: None,
                },
                &requester,
                &choice,
                &hand_over,
            )
            .await
            .expect("serve sjis page");
        let own_page = tiers.served.served_page(&own_page_id).expect("served page");
        let own_req_id = own_page
            .own_response()
            .expect("own response")
            .request_id
            .clone();
        let raw_handle = super::calls::body(
            &tiers.served,
            &own_page_id,
            own_page,
            RESPONSE_BODY.name,
            &own_req_id,
        )
        .await
        .expect("calls::body succeeds");
        let own_handle: BodyHandle =
            serde_json::from_str(raw_handle.get()).expect("BodyHandle JSON");
        assert_eq!(own_handle.encoding, "Shift_JIS");

        live.finish().await;
    });
}

fn struct_shift_jis_transport(bytes: &[u8]) -> impl crate::driver::Transport {
    struct ShiftJisTransport(bytes::Bytes);
    struct OneChunk(Option<bytes::Bytes>);
    impl crate::driver::Body for OneChunk {
        fn chunk(&mut self) -> crate::driver::Sending<'_, Option<bytes::Bytes>> {
            let chunk = self.0.take();
            Box::pin(async move { Ok(chunk) })
        }
    }
    impl crate::driver::Transport for ShiftJisTransport {
        fn send<'a>(
            &'a self,
            _hop: &'a crate::driver::Hop,
            _reuse: crate::driver::Reuse,
        ) -> crate::driver::Sending<'a, crate::driver::Sent> {
            let body = self.0.clone();
            Box::pin(async move {
                let mut headers = crate::headers::Headers::new();
                headers.push("content-type", "text/html; charset=sjis");
                Ok(crate::driver::Sent {
                    status: 200,
                    headers,
                    body: Box::new(OneChunk(Some(body))),
                    reused: false,
                    decoded: true,
                    certificate_exception: None,
                    custom_tls: false,
                    origin: None,
                    forwarded: false,
                })
            })
        }
    }
    ShiftJisTransport(bytes::Bytes::copy_from_slice(bytes))
}

fn scripted_transport(
    routes: impl IntoIterator<Item = (&'static str, Option<&'static str>, &'static [u8])>,
) -> Arc<dyn crate::driver::Transport> {
    Arc::new(RouteTransport {
        routes: routes
            .into_iter()
            .map(|(url, content_type, body)| {
                let headers = content_type
                    .map(|ct| vec![("content-type".to_owned(), ct.to_owned())])
                    .unwrap_or_default();
                (
                    url.to_owned(),
                    ScriptedResponse {
                        status: 200,
                        headers,
                        body: bytes::Bytes::from_static(body),
                    },
                )
            })
            .collect(),
        hits: Arc::new(crate::sync::Mutex::new(Vec::new())),
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "test reads the body file stored by RunFiles::store_body outside the engine"
)]
fn decode_stored_body(handle: &goodfetch_protocol::page::BodyHandle) -> String {
    let bytes = std::fs::read(&handle.path).expect("stored body file exists");
    let encoding = encoding_rs::Encoding::for_label(handle.encoding.as_bytes())
        .unwrap_or_else(|| panic!("non-canonical BodyHandle.encoding `{}`", handle.encoding));
    encoding.decode(&bytes).0.into_owned()
}

fn test_http_tier_with_transport(transport: Arc<dyn crate::driver::Transport>) -> super::HttpTier {
    let resolved = goodfetch_engine::settings::resolve(
        &goodfetch_engine::settings::Layers::default(),
        goodfetch_protocol::catalog::Product::Foxhound,
        goodfetch_protocol::catalog::Product::Foxhound,
    )
    .unwrap();
    let (mut http, _) = loopback_browser_run_tier(&resolved);
    http.with_test_transport(transport);
    http
}

async fn open_test_served_page(
    tiers: &super::FetchTiers,
    live: &LiveRun,
    http: &super::HttpTier,
    second_copies: &goodfetch_engine::admission::SecondCopies,
    hand_over: &Arc<crate::gate::HandOver>,
    url: &str,
) -> goodfetch_protocol::page::PageId {
    use goodfetch_protocol::foxhound::crawl::CrawlRequest;
    use goodfetch_protocol::foxhound::frontier::HttpMethod;
    use goodfetch_protocol::page::SessionId;

    let choice = crate::choice::TierChoice {
        tier: goodfetch_protocol::foxhound::fetch::FetchTier::Http,
        forced: Some(crate::choice::Forced {
            label: Some("default".to_owned()),
            strict_http: false,
        }),
    };
    let crawl_req = CrawlRequest {
        id: "req-enc".to_owned(),
        url: url.to_owned(),
        label: "default".to_owned(),
        method: HttpMethod::parse("GET").unwrap(),
        headers: std::collections::BTreeMap::new(),
        body: None,
        payload: None,
        depth: 0,
    };
    let session = SessionId("session-enc".to_owned());
    let requester = crate::redundant::Requester {
        request_id: "req-enc",
        session: &session,
        label: "default",
        domain_key: "shop.test",
        second_copies,
        declares_effect: false,
        paid: false,
    };
    tiers
        .serve(
            http,
            &live.browser,
            super::ServeRequest {
                request: &crawl_req,
                parsed_url: None,
            },
            &requester,
            &choice,
            hand_over,
        )
        .await
        .expect("serve initial page")
}

fn test_run_hand_over_no_preferences(
    live: &LiveRun,
) -> (
    Arc<crate::gate::RunHandOver>,
    goodfetch_engine::admission::SecondCopies,
) {
    let layers = goodfetch_engine::settings::Layers {
        run: goodfetch_engine::settings::Values::read(
            goodfetch_protocol::settings::SettingsLayer::Run,
            serde_json::json!({
                "site_preferences": {
                    "respect_robots_txt": false,
                    "respect_use_signals": false,
                }
            })
            .as_object()
            .unwrap(),
            goodfetch_protocol::catalog::Product::Foxhound,
        )
        .unwrap(),
        ..goodfetch_engine::settings::Layers::default()
    };
    test_run_hand_over_with(live, &layers)
}

async fn fetch_response_body_rpc(
    live: &mut LiveRun,
    page_id: &goodfetch_protocol::page::PageId,
    request_id: &str,
) -> goodfetch_protocol::page::BodyHandle {
    use goodfetch_protocol::page::events::RESPONSE_BODY;

    let body_json = live
        .call_rpc(
            RESPONSE_BODY.name,
            serde_json::json!({
                "page_id": page_id.0,
                "request_id": request_id,
            }),
        )
        .await;
    serde_json::from_value(body_json).expect("BodyHandle JSON")
}

/// Served-tier handler navigations (`page.goto`) on untyped/sniffable HTML and
/// `.xhtml` documents pass `opened.encoding_name()` when storing `BodyHandle`
/// so `response.body` caches the real WHATWG encoding instead of `"UTF-8"`
/// (ADR 0119).
/// Covers: `story:11-85`
#[rstest::rstest]
#[case::untyped_html_meta_charset(
    "http://shop.test/doc",
    None,
    b"<!doctype html><html><head><meta charset=\"Shift_JIS\"></head><body><p>\x93\xFA\x96\x7B\x8C\xEA</p></body></html>",
    "Shift_JIS",
    "日本語"
)]
#[case::sniffable_wildcard_html_meta_charset(
    "http://shop.test/sniff",
    Some("*/*"),
    b"<!doctype html><html><head><meta charset=\"Shift_JIS\"></head><body><p>\x93\xFA\x96\x7B\x8C\xEA</p></body></html>",
    "Shift_JIS",
    "日本語"
)]
#[case::untyped_xhtml_xml_declaration(
    "http://shop.test/doc.xhtml",
    None,
    b"<?xml version=\"1.0\" encoding=\"windows-1252\"?><html xmlns=\"http://www.w3.org/1999/xhtml\"><body><p>hello \xe9</p></body></html>",
    "windows-1252",
    "hello é"
)]
fn served_handler_navigation_caches_resolved_document_encoding_for_response_body(
    #[case] target_url: &'static str,
    #[case] content_type: Option<&'static str>,
    #[case] target_body: &'static [u8],
    #[case] expected_encoding: &str,
    #[case] expected_text: &str,
) {
    use goodfetch_protocol::page::{Navigated, PAGE_GOTO};

    goodfetch_test_support::runtime().block_on(async {
        let tiers = super::FetchTiers::new();
        let mut live = LiveRun::start_with_tiers(tiers.clone()).await;
        let (of_run, second_copies) = test_run_hand_over_no_preferences(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = test_hand_over(&of_run, &second_copies, "req-enc", 1, lease);
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));

        let transport = scripted_transport([
            (
                "http://shop.test/start",
                Some("text/html; charset=utf-8"),
                b"<!doctype html><html><body>start</body></html>" as &[u8],
            ),
            (target_url, content_type, target_body),
        ]);
        let http = test_http_tier_with_transport(transport);
        let page_id = open_test_served_page(
            &tiers,
            &live,
            &http,
            &second_copies,
            &hand_over,
            "http://shop.test/start",
        )
        .await;

        let nav_json = live
            .call_rpc(
                PAGE_GOTO.name,
                serde_json::json!({
                    "page_id": page_id.0,
                    "url": target_url,
                }),
            )
            .await;
        let navigated: Navigated = serde_json::from_value(nav_json).expect("Navigated JSON");
        let response = navigated.response.expect("navigation returned response");
        assert_eq!(response.encoding.as_deref(), Some(expected_encoding));

        let handle = fetch_response_body_rpc(&mut live, &page_id, &response.request_id).await;
        assert_eq!(handle.encoding, expected_encoding);

        let decoded = decode_stored_body(&handle);
        assert!(
            decoded.contains(expected_text),
            "decoded response.text() `{decoded}` must contain `{expected_text}` without mojibake"
        );
        assert!(
            !decoded.contains('\u{FFFD}'),
            "decoded response.text() `{decoded}` must contain no replacement characters"
        );

        drop(attempt_pages);
        live.finish().await;
    });
}

/// Served-page `page.request` (`calls::request::answered`) resolves and caches
/// canonical WHATWG `BodyHandle.encoding` for `response.body` (ADR 0119).
/// Covers: `story:11-85`
#[test]
fn served_page_request_caches_canonical_body_handle_encoding() {
    use goodfetch_protocol::page::PageResponse;
    use goodfetch_protocol::page::request::PAGE_REQUEST;

    const SHIFT_JIS: &[u8] = &[0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA];

    goodfetch_test_support::runtime().block_on(async {
        let tiers = super::FetchTiers::new();
        let mut live = LiveRun::start_with_tiers(tiers.clone()).await;
        let (of_run, second_copies) = test_run_hand_over_no_preferences(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = test_hand_over(&of_run, &second_copies, "req-served-pr", 1, lease);
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));

        let transport = scripted_transport([
            (
                "http://shop.test/start",
                Some("text/html; charset=utf-8"),
                b"<!doctype html><html><body>start</body></html>" as &[u8],
            ),
            (
                "http://shop.test/api/label",
                Some("text/plain; charset=sjis"),
                SHIFT_JIS,
            ),
        ]);
        let http = test_http_tier_with_transport(transport);
        let page_id = open_test_served_page(
            &tiers,
            &live,
            &http,
            &second_copies,
            &hand_over,
            "http://shop.test/start",
        )
        .await;

        let resp_json = live
            .call_rpc(
                PAGE_REQUEST.name,
                serde_json::json!({
                    "page_id": page_id.0,
                    "url": "http://shop.test/api/label",
                }),
            )
            .await;
        let response: PageResponse = serde_json::from_value(resp_json).expect("PageResponse JSON");
        let handle = fetch_response_body_rpc(&mut live, &page_id, &response.request_id).await;
        assert_eq!(handle.encoding, "Shift_JIS");
        assert_eq!(decode_stored_body(&handle), "日本語");

        drop(attempt_pages);
        live.finish().await;
    });
}

async fn register_test_light_page(
    tiers: &super::FetchTiers,
    live: &LiveRun,
    page_id: &goodfetch_protocol::page::PageId,
    http: super::HttpTier,
    hand_over: &Arc<crate::gate::HandOver>,
) {
    let choice = crate::choice::TierChoice {
        tier: goodfetch_protocol::foxhound::fetch::FetchTier::LightBrowser,
        forced: Some(crate::choice::Forced {
            label: Some("default".to_owned()),
            strict_http: false,
        }),
    };
    let session = crate::light_browser::LightSession::start_noop(
        &live.browser.identity,
        http.bridge_upstream(),
    )
    .await;
    let permit = session.acquire_page().await;
    tiers.served.register_light_page(
        page_id,
        &choice,
        http,
        hand_over,
        Some(super::served::LiveLightSession {
            session,
            _permit: permit,
        }),
    );
}

/// Live `light_browser` `page.request` (`calls::answer_light`) resolves and
/// caches canonical WHATWG `BodyHandle.encoding` for `response.body` (ADR 0119).
/// Covers: `story:11-85`
#[test]
fn light_browser_page_request_caches_canonical_body_handle_encoding() {
    use goodfetch_protocol::page::request::PAGE_REQUEST;
    use goodfetch_protocol::page::{PageId, PageResponse};

    const SHIFT_JIS: &[u8] = &[0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA];

    goodfetch_test_support::runtime().block_on(async {
        let tiers = super::FetchTiers::new();
        let mut live = LiveRun::start_with_tiers(tiers.clone()).await;
        let (of_run, second_copies) = test_run_hand_over_no_preferences(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = test_hand_over(&of_run, &second_copies, "req-light-pr", 1, lease);
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));

        let transport = scripted_transport([(
            "http://shop.test/api/label",
            Some("text/plain; charset=sjis"),
            SHIFT_JIS,
        )]);
        let http = test_http_tier_with_transport(transport);
        let page_id = PageId("light-page-pr".to_owned());
        register_test_light_page(&tiers, &live, &page_id, http, &hand_over).await;

        let resp_json = live
            .call_rpc(
                PAGE_REQUEST.name,
                serde_json::json!({
                    "page_id": page_id.0,
                    "url": "http://shop.test/api/label",
                }),
            )
            .await;
        let response: PageResponse = serde_json::from_value(resp_json).expect("PageResponse JSON");
        let handle = fetch_response_body_rpc(&mut live, &page_id, &response.request_id).await;
        assert_eq!(handle.encoding, "Shift_JIS");
        assert_eq!(decode_stored_body(&handle), "日本語");

        drop(attempt_pages);
        live.finish().await;
    });
}

/// Live `light_browser` `FetchTiers::replace_body` stores canonical WHATWG
/// `BodyHandle.encoding` from its `BodyEncodingHint` and serves it via
/// `response.body` (ADR 0119).
/// Covers: `story:11-85`
#[test]
fn light_browser_replace_body_stores_canonical_body_handle_encoding() {
    use goodfetch_page::page_value::HandlerPages as _;
    use goodfetch_protocol::page::PageId;

    goodfetch_test_support::runtime().block_on(async {
        let reads = Arc::new(crate::sync::Mutex::new(Vec::new()));
        let tiers = super::FetchTiers::new();
        tiers.opened(Arc::new(RecordingReadPages(Arc::clone(&reads))));
        let mut live = LiveRun::start_with_tiers(tiers.clone()).await;
        let (of_run, second_copies) = test_run_hand_over_no_preferences(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = test_hand_over(&of_run, &second_copies, "req-light-rb", 1, lease);
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));

        let http = test_http_tier_with_transport(scripted_transport([]));
        let page_id = PageId("light-page-rb".to_owned());
        register_test_light_page(&tiers, &live, &page_id, http, &hand_over).await;

        tiers
            .replace_body(
                &live.browser,
                &page_id,
                Some("req-light-doc"),
                b"<html><body>hello \xe9</body></html>".to_vec(),
                goodfetch_engine::run_files::BodyEncodingHint::new(
                    Some("latin1"),
                    Some("text/html; charset=utf-8"),
                ),
            )
            .await;

        assert_eq!(reads.lock().len(), 1);
        let handle = fetch_response_body_rpc(&mut live, &page_id, "req-light-doc").await;
        assert_eq!(handle.encoding, "windows-1252");
        assert_eq!(
            decode_stored_body(&handle),
            "<html><body>hello é</body></html>"
        );

        drop(attempt_pages);
        live.finish().await;
    });
}

/// `calls::on_browser` `RESPONSE_BODY` dispatch for `NotDocument` browser
/// responses resolves canonical WHATWG `BodyHandle.encoding` from the raw
/// `Content-Type` header (ADR 0119).
/// Covers: `story:11-85`
#[test]
fn browser_not_document_response_body_dispatched_through_on_browser_resolves_encoding() {
    use goodfetch_page::page_value::{DocumentReader as _, ReadDocument};
    use goodfetch_protocol::page::PageId;

    goodfetch_test_support::runtime().block_on(async {
        let tiers = super::FetchTiers::new();
        let mut live = LiveRun::start_with_tiers(tiers.clone()).await;
        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = hand_over_with(
            &test_hand_over(&of_run, &second_copies, "req-not-doc-rpc", 1, lease),
            |inputs| {
                inputs.content_types =
                    crate::content_types::ContentTypes::of(&serde_json::json!([
                        "text/html",
                        "text/plain"
                    ]))
                    .unwrap();
            },
        );
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));

        let reader =
            super::reading::BrowserReader::new(Arc::clone(&tiers.served), Arc::clone(&hand_over));
        let page_id = PageId("not-doc-on-browser-page".to_owned());
        let headers = vec![(
            "Content-Type".to_owned(),
            "text/plain; charset=windows-1252".to_owned(),
        )];
        let doc = ReadDocument {
            page_id: &page_id,
            request_id: "net-not-doc-rpc",
            own: true,
            url: "https://shop.test/note.txt",
            status: 200,
            headers: &headers,
        };
        let _ = reader.read(&doc, Some(b"hello \xe9"));

        let handle = fetch_response_body_rpc(&mut live, &page_id, "net-not-doc-rpc").await;
        assert_eq!(handle.encoding, "windows-1252");
        assert_eq!(decode_stored_body(&handle), "hello é");

        drop(attempt_pages);
        live.finish().await;
    });
}

/// `calls::on_browser` `RESPONSE_BODY` dispatch for `ReplacedBody` live
/// browser responses resolves canonical WHATWG `BodyHandle.encoding` from
/// `BodyEncodingHint` (ADR 0119).
/// Covers: `story:11-85`
#[test]
fn browser_replaced_body_dispatched_through_on_browser_resolves_encoding() {
    use goodfetch_page::page_value::HandlerPages as _;
    use goodfetch_protocol::page::PageId;

    goodfetch_test_support::runtime().block_on(async {
        let reads = Arc::new(crate::sync::Mutex::new(Vec::new()));
        let tiers = super::FetchTiers::new();
        tiers.opened(Arc::new(RecordingReadPages(Arc::clone(&reads))));
        let mut live = LiveRun::start_with_tiers(tiers.clone()).await;

        let page_id = PageId("replaced-on-browser-page".to_owned());
        tiers
            .replace_body(
                &live.browser,
                &page_id,
                Some("req-replaced-rpc"),
                b"<html><body>\x93\xFA\x96\x7B\x8C\xEA</body></html>".to_vec(),
                goodfetch_engine::run_files::BodyEncodingHint::new(
                    Some("sjis"),
                    Some("text/html; charset=utf-8"),
                ),
            )
            .await;

        assert_eq!(reads.lock().len(), 1);
        let handle = fetch_response_body_rpc(&mut live, &page_id, "req-replaced-rpc").await;
        assert_eq!(handle.encoding, "Shift_JIS");
        assert_eq!(
            decode_stored_body(&handle),
            "<html><body>日本語</body></html>"
        );

        live.finish().await;
    });
}

/// Regression proof for #5182: closing a `light_browser` page that also holds
/// `BrowserRead` state through `page.close` must not drop `page_id` from attempt
/// ownership while leaving its `LightPage` leaked in `Served` after
/// `AttemptPages` drops.
#[test]
fn light_page_with_browser_state_closed_via_page_close_reclaims_light_page_on_attempt_drop() {
    use goodfetch_page::page_value::{DocumentReader as _, PooledSession, ReadDocument};
    use goodfetch_protocol::browser_cache::PinnedBy;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::foxhound::frontier::{CrawlRequest, HttpMethod};
    use goodfetch_protocol::page::session_pages::PAGE_CLOSE;

    goodfetch_test_support::runtime().block_on(async {
        let tiers = super::FetchTiers::serving(Arc::new(UnusedTransport));
        let scripted = Arc::new(ScriptedLightPages::new(
            "<!doctype html><html><body><h1>Light</h1></body></html>",
        ));
        tiers.open_scripted_browser(
            Arc::clone(&scripted) as Arc<dyn goodfetch_page::page_value::BrowserPages>
        );
        let mut live = LiveRun::start_with_tiers(tiers.clone()).await;
        let resolved = live
            .browser
            .identity
            .settings()
            .expect("live run has settings")
            .resolved();
        let (http, _) = loopback_browser_run_tier(resolved);
        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = test_hand_over(&of_run, &second_copies, "req-light-close", 1, lease);
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));
        let pooled = PooledSession {
            id: session("pool-light-close"),
            source: None,
            source_origin: None,
            address_ordinal: None,
            proxy_kind: None,
            place: goodfetch_page::page_value::HeldPlace::default(),
            local_cdp: None,
        };
        let pinned_by = PinnedBy {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
        };
        let home = live.context.engine().home();
        let auto_choice = crate::choice::TierChoice {
            tier: FetchTier::LightBrowser,
            forced: None,
        };
        let request = CrawlRequest {
            id: "req-light-close".to_owned(),
            url: "https://shop.test/light".to_owned(),
            label: "page".to_owned(),
            payload: None,
            depth: 0,
            method: HttpMethod::get(),
            headers: std::collections::BTreeMap::new(),
            body: None,
        };

        let (page_id, _) = tiers
            .open_light(
                &http,
                &live.browser,
                &pooled,
                &request,
                &auto_choice,
                &hand_over,
                (home, &pinned_by),
                None,
                &live.context,
            )
            .await
            .expect("scripted open_light succeeds");

        // Record BrowserRead state on the same PageId, as BrowserReader does
        // during a live light_browser navigation.
        let reader =
            super::reading::BrowserReader::new(Arc::clone(&tiers.served), Arc::clone(&hand_over));
        let headers = vec![("content-type".to_owned(), "text/html".to_owned())];
        let _ = reader.read(
            &ReadDocument {
                page_id: &page_id,
                request_id: "net-light-1",
                own: true,
                url: "https://shop.test/light",
                status: 200,
                headers: &headers,
            },
            Some(b"<!doctype html><html><body><h1>Light</h1></body></html>"),
        );
        assert_eq!(tiers.table_counts().light_pages, 1);
        assert_eq!(tiers.table_counts().browser, 1);

        // Dispatch `page.close` through the RPC call guard without calling `close_light`.
        let _ = send_rpc_raw(
            &mut live.writer,
            &mut live.lines,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": 91,
                "method": PAGE_CLOSE.name,
                "params": { "page_id": page_id },
            }),
        )
        .await;

        drop(attempt_pages);
        assert!(
            tiers.table_counts().is_empty(),
            "dropping AttemptPages after page.close on a light_browser page must reclaim every table entry, got {:?}",
            tiers.table_counts()
        );
        live.finish().await;
    });
}

/// Regression proof for #5182: `FetchTiers::sweep_run` must reclaim an
/// ownerless `ReplacedBody` browser entry recorded without a live
/// `AttemptPages` guard.
#[test]
fn sweep_run_reclaims_ownerless_replaced_browser_body() {
    use goodfetch_page::page_value::HandlerPages as _;
    use goodfetch_protocol::page::PageId;

    goodfetch_test_support::runtime().block_on(async {
        let reads = Arc::new(crate::sync::Mutex::new(Vec::new()));
        let tiers = super::FetchTiers::new();
        tiers.opened(Arc::new(RecordingReadPages(Arc::clone(&reads))));
        let live = LiveRun::start().await;

        let page_id = PageId("ownerless-replaced-page".to_owned());
        tiers
            .replace_body(
                &live.browser,
                &page_id,
                Some("req-ownerless"),
                b"<html><body>replaced</body></html>".to_vec(),
                goodfetch_engine::run_files::BodyEncodingHint::default(),
            )
            .await;
        assert_eq!(tiers.table_counts().browser, 1);

        tiers.sweep_run(live.browser.identity.id());
        assert!(
            tiers.table_counts().is_empty(),
            "sweep_run must reclaim ownerless replaced_body browser entries, got {:?}",
            tiers.table_counts()
        );
        live.finish().await;
    });
}

/// Behavioral proof for #5182: a `light_browser` page holding a non-document
/// response (ADR 0119) routes document-reading calls to `response_not_document`
/// without escalating, serves its stored bytes via `response.body`, and still
/// routes `page.request` over the Session HTTP transport under unified
/// `PageCall` dispatch.
#[test]
fn light_page_with_not_document_preserves_browser_precedence_and_light_dispatch() {
    use goodfetch_page::page_value::{DocumentReader as _, PooledSession, ReadDocument};
    use goodfetch_protocol::browser_cache::PinnedBy;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::foxhound::fetch::{FetchTier, RESPONSE_NOT_DOCUMENT};
    use goodfetch_protocol::foxhound::frontier::{CrawlRequest, HttpMethod};
    use goodfetch_protocol::page::request::PAGE_REQUEST;
    use goodfetch_protocol::page::{PAGE_CONTENT, PageResponse};

    goodfetch_test_support::runtime().block_on(async {
        let transport = scripted_transport([(
            "http://shop.test/api/ping",
            Some("application/json"),
            b"{\"ok\":true}".as_slice(),
        )]);
        let tiers = super::FetchTiers::serving(Arc::clone(&transport));
        let scripted = Arc::new(ScriptedLightPages::new("<html></html>"));
        tiers.open_scripted_browser(
            Arc::clone(&scripted) as Arc<dyn goodfetch_page::page_value::BrowserPages>
        );
        let mut live = LiveRun::start_with_tiers(tiers.clone()).await;
        let http = test_http_tier_with_transport(transport);
        let (of_run, second_copies) = test_run_hand_over_no_preferences(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = hand_over_with(
            &test_hand_over(&of_run, &second_copies, "req-light-not-doc", 1, lease),
            |inputs| {
                inputs.content_types =
                    crate::content_types::ContentTypes::of(&serde_json::json!([
                        "text/html",
                        "text/plain"
                    ]))
                    .unwrap();
            },
        );
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));
        let pooled = PooledSession {
            id: session("pool-light-not-doc"),
            source: None,
            source_origin: None,
            address_ordinal: None,
            proxy_kind: None,
            place: goodfetch_page::page_value::HeldPlace::default(),
            local_cdp: None,
        };
        let pinned_by = PinnedBy {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
        };
        let home = live.context.engine().home();
        let auto_choice = crate::choice::TierChoice {
            tier: FetchTier::LightBrowser,
            forced: None,
        };
        let request = CrawlRequest {
            id: "req-light-not-doc".to_owned(),
            url: "https://shop.test/note.txt".to_owned(),
            label: "page".to_owned(),
            payload: None,
            depth: 0,
            method: HttpMethod::get(),
            headers: std::collections::BTreeMap::new(),
            body: None,
        };

        let (page_id, _) = tiers
            .open_light(
                &http,
                &live.browser,
                &pooled,
                &request,
                &auto_choice,
                &hand_over,
                (home, &pinned_by),
                None,
                &live.context,
            )
            .await
            .expect("scripted open_light succeeds");

        let reader =
            super::reading::BrowserReader::new(Arc::clone(&tiers.served), Arc::clone(&hand_over));
        let headers = vec![(
            "Content-Type".to_owned(),
            "text/plain; charset=utf-8".to_owned(),
        )];
        let _ = reader.read(
            &ReadDocument {
                page_id: &page_id,
                request_id: "net-light-not-doc",
                own: true,
                url: "https://shop.test/note.txt",
                status: 200,
                headers: &headers,
            },
            Some(b"plain text payload"),
        );

        // Document-reading call fails with `response_not_document` and does NOT escalate.
        let content_reply = send_rpc_raw(
            &mut live.writer,
            &mut live.lines,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": 92,
                "method": PAGE_CONTENT.name,
                "params": { "page_id": page_id },
            }),
        )
        .await;
        assert_eq!(
            content_reply["error"]["data"]["code"],
            serde_json::json!(RESPONSE_NOT_DOCUMENT.name),
            "not_document on light_browser must return response_not_document: {content_reply}"
        );
        assert!(
            tiers.light_escalated(&page_id).is_none(),
            "response_not_document must never escalate light_browser"
        );

        // `response.body` serves the non-document payload.
        let handle = fetch_response_body_rpc(&mut live, &page_id, "net-light-not-doc").await;
        assert_eq!(decode_stored_body(&handle), "plain text payload");

        // `page.request` still dispatches through light_browser's Session HTTP transport.
        let req_json = live
            .call_rpc(
                PAGE_REQUEST.name,
                serde_json::json!({
                    "page_id": page_id.0,
                    "url": "http://shop.test/api/ping",
                }),
            )
            .await;
        let resp: PageResponse = serde_json::from_value(req_json).expect("PageResponse JSON");
        assert_eq!(resp.status, 200);
        let req_body = fetch_response_body_rpc(&mut live, &page_id, &resp.request_id).await;
        assert_eq!(decode_stored_body(&req_body), "{\"ok\":true}");

        tiers.close_light(&page_id).await;
        drop(attempt_pages);
        assert!(tiers.table_counts().is_empty());
        live.finish().await;
    });
}

/// Behavioral proof for #5182: `HandOver::new(HandOverInputs)` initializes
/// fetch-tier-private coordination state cleanly and exposes narrow methods
/// for secret headers, browser stop/redirects, and sample capture scoping.
#[test]
fn hand_over_inputs_initialize_clean_private_state_and_narrow_methods_work() {
    use goodfetch_protocol::page::request::SecretHeader;

    goodfetch_test_support::runtime().block_on(async {
        let live = LiveRun::start().await;
        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let base = test_hand_over(&of_run, &second_copies, "req-narrow", 2, lease);

        assert!(!base.has_secret_headers());
        assert!(base.take_browser_stop().is_none());
        assert!(base.browser_redirects().is_empty());
        assert!(base.capture().is_none());
        assert!(base.kept_responses().is_none());
        assert!(!base.is_navigation_cancelled());

        let mut secrets = std::collections::BTreeMap::new();
        secrets.insert(
            "authorization".to_owned(),
            SecretHeader::Value {
                placeholder: "tok".to_owned(),
                prefix: Some("Bearer ".to_owned()),
            },
        );
        let updated = base.with_secret_headers(secrets);
        assert!(updated.has_secret_headers());
        assert!(!base.has_secret_headers());

        let final_hop = updated
            .browser_final_hop("https://shop.test/final")
            .expect("final hop parses");
        assert_eq!(final_hop.crawl_request, "req-narrow");
        assert_eq!(final_hop.url.as_str(), "https://shop.test/final");

        live.finish().await;
    });
}

/// Non-document responses (`crawl.content_types`, ADR 0119), escalated served
/// pages, and expired leases are refused consistently by both
/// `FetchTiers::links` and `FetchTiers::discover_links_by_clicking` across
/// document and browser tiers before any escalation or page dispatch.
#[test]
fn links_and_discover_links_by_clicking_honor_not_document_escalated_and_lease() {
    use goodfetch_counted_work::CountedWork;
    use goodfetch_protocol::foxhound::crawl::ATTEMPT_ENDED;
    use goodfetch_protocol::foxhound::fetch::RESPONSE_NOT_DOCUMENT;
    use goodfetch_protocol::foxhound::frontier::CRAWL_REQUEST_LINKS;
    use goodfetch_protocol::page::{Locator, PageId};
    use serde_json::json;

    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let mut fixture = ServeFixture::start(false).await;
        // Run under `auto` (`forced: None`) to prove non-document never falsely escalates.
        fixture.choice.forced = None;
        let work = CountedWork::default();

        // 1. Served non-document page (`application/json` accepted via `crawl.content_types`).
        let json_types =
            crate::ContentTypes::of(&json!(["text/html", "application/json"])).unwrap();
        let (json_page, _json_guard) = fixture
            .serve_page("req-json", "http://shop.test/data.json", false, json_types)
            .await;

        let json_loc = Locator::new(json_page.clone(), "a[href]");
        let links_err = fixture
            .tiers
            .links(&json_loc, CRAWL_REQUEST_LINKS.name, &work)
            .await
            .expect("served page open")
            .expect_err("links on non-document must fail response_not_document");
        match links_err {
            super::LinksUnread::Page(err) => assert_eq!(err.code(), RESPONSE_NOT_DOCUMENT.name),
            super::LinksUnread::Selector(other) => panic!("unexpected selector error: {other}"),
        }

        let click_err = fixture
            .tiers
            .discover_links_by_clicking(&json_loc, &fixture.live.context)
            .await
            .expect_err(
                "discover_links_by_clicking on non-document must fail response_not_document",
            );
        assert_eq!(click_err.code(), RESPONSE_NOT_DOCUMENT.name);
        assert!(
            fixture
                .tiers
                .served_page(&json_page)
                .unwrap()
                .escalated()
                .is_none(),
            "non-document refusal must never mark the served page as escalated"
        );

        // 2. Served HTML page that already escalated: `links` returns the escalation error.
        let (html_page, _html_guard) = fixture
            .serve_page(
                "req-html",
                "http://shop.test/ok",
                true,
                crate::ContentTypes::default(),
            )
            .await;
        let html_loc = Locator::new(html_page.clone(), "a[href]");
        let esc_err = fixture
            .tiers
            .discover_links_by_clicking(&html_loc, &fixture.live.context)
            .await
            .expect_err("discover_links_by_clicking on auto HTML page escalates");
        assert_eq!(esc_err.code(), ATTEMPT_ENDED.name);
        let post_esc_links = fixture
            .tiers
            .links(&html_loc, CRAWL_REQUEST_LINKS.name, &work)
            .await
            .expect("served page still open")
            .expect_err("links after escalation must fail with the escalation error");
        match post_esc_links {
            super::LinksUnread::Page(err) => assert_eq!(err.code(), ATTEMPT_ENDED.name),
            super::LinksUnread::Selector(other) => panic!("unexpected selector error: {other}"),
        }

        // 3. Served HTML page whose lease ended: both `links` and `discover_links_by_clicking`
        //    fail `attempt_ended` without escalating.
        let lease = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let base_ho = test_hand_over(
            &fixture.of_run,
            &fixture.second_copies,
            "req-leased",
            1,
            Arc::clone(&lease) as Arc<dyn goodfetch_engine::lease::LeaseCheck>,
        );
        let (leased_page, _leased_guard) = fixture
            .try_serve_page("req-leased", "http://shop.test/ok", base_ho)
            .await
            .expect("serve leased page");
        *lease.released.lock() = true;
        let leased_loc = Locator::new(leased_page.clone(), "a[href]");
        let leased_links = fixture
            .tiers
            .links(&leased_loc, CRAWL_REQUEST_LINKS.name, &work)
            .await
            .expect("page open")
            .expect_err("expired lease fails links");
        match leased_links {
            super::LinksUnread::Page(err) => assert_eq!(err.code(), ATTEMPT_ENDED.name),
            super::LinksUnread::Selector(other) => panic!("unexpected selector error: {other}"),
        }
        let leased_click = fixture
            .tiers
            .discover_links_by_clicking(&leased_loc, &fixture.live.context)
            .await
            .expect_err("expired lease fails discover_links_by_clicking");
        assert_eq!(leased_click.code(), ATTEMPT_ENDED.name);
        assert!(
            fixture
                .tiers
                .served_page(&leased_page)
                .unwrap()
                .escalated()
                .is_none(),
            "expired lease refusal must not mark the page as escalated"
        );

        // 4. Browser page holding a `not_document` response fails `response_not_document`
        //    on both `links` and `discover_links_by_clicking`.
        let browser_ho =
            fixture.hand_over("req-browser-pdf", false, crate::ContentTypes::default());
        let _browser_guard = fixture.tiers.attempt_pages(Arc::clone(&browser_ho));
        let browser_pdf_page = PageId("browser-pdf-page".to_owned());
        fixture.tiers.served.learn_browser_not_document(
            &browser_ho,
            &browser_pdf_page,
            super::served::NotDocument::new(
                "application/pdf".to_owned(),
                Some("application/pdf".to_owned()),
                "req-browser-pdf".to_owned(),
                bytes::Bytes::from_static(b"%PDF-1.7"),
                None,
                Arc::clone(&fixture.live.browser),
                None,
            ),
        );
        let pdf_loc = Locator::new(browser_pdf_page, "a[href]");
        let browser_links_err = fixture
            .tiers
            .links(&pdf_loc, CRAWL_REQUEST_LINKS.name, &work)
            .await
            .expect("browser not_document refused")
            .expect_err("browser not_document fails links");
        match browser_links_err {
            super::LinksUnread::Page(err) => assert_eq!(err.code(), RESPONSE_NOT_DOCUMENT.name),
            super::LinksUnread::Selector(other) => panic!("unexpected selector error: {other}"),
        }
        let browser_click_err = fixture
            .tiers
            .discover_links_by_clicking(&pdf_loc, &fixture.live.context)
            .await
            .expect_err("browser not_document fails discover_links_by_clicking");
        assert_eq!(browser_click_err.code(), RESPONSE_NOT_DOCUMENT.name);

        // 5. Served page with a `:scope` selector in `UntouchedDemand::links` skips the
        //    `dom_query`-backed untouched pre-read and resolves `:scope` against the tree.
        let scope_selector = ":scope > body > main".to_owned();
        let scope_ho = hand_over_with(
            &fixture.hand_over("req-scope-links", false, crate::ContentTypes::default()),
            |ho| {
                ho.untouched = Arc::new(crate::untouched::UntouchedReaders::of(
                    crate::untouched::UntouchedDemand {
                        links: vec![scope_selector.clone()],
                        ..crate::untouched::UntouchedDemand::default()
                    },
                    fixture.of_run.run.identity.metrics().counted_work(),
                ));
            },
        );
        let (scope_page, _scope_guard) = fixture
            .try_serve_page("req-scope-links", "http://shop.test/ok", scope_ho)
            .await
            .expect("serve scope links page");
        let scope_loc = Locator::new(scope_page, scope_selector);
        let scope_links = fixture
            .tiers
            .links(&scope_loc, CRAWL_REQUEST_LINKS.name, &work)
            .await
            .expect("served scope page open")
            .expect("scope links read succeeds");
        assert_eq!(
            scope_links
                .elements
                .iter()
                .map(|el| el.text.as_str())
                .collect::<Vec<_>>(),
            vec!["Hello good page"]
        );

        fixture.live.finish().await;
    });
}

/// B1 proof (ADRs 0046, 0067, 0092): HTTP-tier hops covered by
/// `session.http_credentials` must bypass Response cache reads/writes,
/// deferred cache commits, and `fetch.coalesce` in-flight coalescing on their
/// initial hop so single-use Digest nonces never pollute or read the public
/// cache and concurrent requests on the same Session receive distinct nonces,
/// while unlisted hosts continue to use the Response cache normally.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test drives in-memory HttpTier, Response cache, and coalescing"
)]
#[tokio::test]
async fn http_auth_covered_hops_bypass_public_cache_and_coalescing_with_rotating_digest() {
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::OsString;
    use std::time::Duration;

    use bytes::Bytes;
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::foxhound::crawl::CrawlRequest;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::foxhound::frontier::HttpMethod;
    use goodfetch_protocol::page::PAGE_GOTO;
    use goodfetch_protocol::page::request::PageRequestParams;
    use goodfetch_protocol::settings::SettingsLayer;
    use serde_json::json;
    use tokio::sync::Barrier;

    use crate::choice::{Forced, TierChoice};
    use crate::driver::{Body, Hop, Reuse, Sending, Sent, Transport};
    use crate::headers::Headers;
    use crate::redundant::Requester;

    struct OneChunk(Option<Bytes>);
    impl Body for OneChunk {
        fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
            let next = self.0.take();
            Box::pin(async move { Ok(next) })
        }
    }

    #[derive(Default)]
    struct DigestStubState {
        next_nonce: u64,
        active_nonces: BTreeSet<String>,
        unauth_hits: Vec<String>,
        redeemed_nonces: Vec<String>,
        unlisted_hits: u64,
        public_redir_hits: u64,
        concurrent_barrier: Option<Arc<Barrier>>,
    }

    struct RotatingDigestTransport {
        state: crate::sync::Mutex<DigestStubState>,
    }

    impl RotatingDigestTransport {
        fn new() -> Self {
            Self {
                state: crate::sync::Mutex::new(DigestStubState::default()),
            }
        }

        fn expire_all_nonces(&self) {
            self.state.lock().active_nonces.clear();
        }

        fn set_concurrent_barrier(&self, barrier: Option<Arc<Barrier>>) {
            self.state.lock().concurrent_barrier = barrier;
        }
    }

    fn extract_quoted_param(header: &str, key: &str) -> Option<String> {
        let needle = format!("{key}=\"");
        let rest = header.split_once(&needle)?.1;
        let end = rest.find('"')?;
        Some(rest[..end].to_owned())
    }

    fn html_sent(status: u16, extra_headers: &[(&str, String)], body: String) -> Sent {
        let mut headers = Headers::new();
        headers.push("content-type", "text/html; charset=utf-8");
        headers.push("cache-control", "max-age=3600");
        for (name, value) in extra_headers {
            headers.push(*name, value.clone());
        }
        Sent {
            status,
            headers,
            body: Box::new(OneChunk(Some(Bytes::from(body)))),
            reused: false,
            decoded: false,
            certificate_exception: None,
            custom_tls: false,
            origin: None,
            forwarded: false,
        }
    }

    impl Transport for RotatingDigestTransport {
        fn send<'a>(&'a self, hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
            Box::pin(async move {
                if hop.url.host_str() == Some("unlisted.test") {
                    self.state.lock().unlisted_hits += 1;
                    return Ok(html_sent(
                        200,
                        &[],
                        "<html><body>unlisted-ok</body></html>".to_owned(),
                    ));
                }
                if hop.url.host_str() == Some("public.test") {
                    self.state.lock().public_redir_hits += 1;
                    return Ok(html_sent(
                        302,
                        &[("location", "https://auth.test/redir-target".to_owned())],
                        String::new(),
                    ));
                }

                if let Some(auth) = hop.headers.get("authorization") {
                    let nonce = extract_quoted_param(auth, "nonce");
                    let redeemed = nonce.as_ref().is_some_and(|n| {
                        let mut st = self.state.lock();
                        auth.contains("username=\"alice\"")
                            && auth.contains("algorithm=SHA-256")
                            && auth.contains("qop=auth")
                            && st.active_nonces.remove(n)
                    });
                    if redeemed {
                        let nonce = nonce.unwrap();
                        self.state.lock().redeemed_nonces.push(nonce.clone());
                        return Ok(html_sent(
                            200,
                            &[],
                            format!("<html><body>ok-{nonce}</body></html>"),
                        ));
                    }
                    let fresh = {
                        let mut st = self.state.lock();
                        st.next_nonce += 1;
                        let n = format!("nonce-{}", st.next_nonce);
                        st.active_nonces.insert(n.clone());
                        n
                    };
                    return Ok(html_sent(
                        401,
                        &[(
                            "www-authenticate",
                            format!(
                                "Digest realm=\"r\", nonce=\"{fresh}\", algorithm=SHA-256, qop=\"auth\""
                            ),
                        )],
                        "<html><body>stale-nonce</body></html>".to_owned(),
                    ));
                }

                let barrier = {
                    let mut st = self.state.lock();
                    st.unauth_hits.push(hop.url.as_str().to_owned());
                    (hop.url.path() == "/concurrent")
                        .then(|| st.concurrent_barrier.clone())
                        .flatten()
                };
                if let Some(barrier) = barrier {
                    let _ = tokio::time::timeout(Duration::from_millis(80), barrier.wait()).await;
                }
                let fresh = {
                    let mut st = self.state.lock();
                    st.next_nonce += 1;
                    let n = format!("nonce-{}", st.next_nonce);
                    st.active_nonces.insert(n.clone());
                    n
                };
                Ok(html_sent(
                    401,
                    &[(
                        "www-authenticate",
                        format!(
                            "Digest realm=\"r\", nonce=\"{fresh}\", algorithm=SHA-256, qop=\"auth\""
                        ),
                    )],
                    "<html><body>auth-required</body></html>".to_owned(),
                ))
            })
        }
    }

    let transport = Arc::new(RotatingDigestTransport::new());
    let env = BTreeMap::from([(OsString::from("DIGEST_PW"), OsString::from("digest-secret"))]);
    let settings_json = json!({
        "site_preferences": { "respect_robots_txt": false, "respect_use_signals": false },
        "crawl": { "handle_statuses": [401] },
        "cache": { "mode": CacheMode::Replay },
        "fetch": { "coalesce": true },
    });
    let live = LiveRun::start_with_env_and_policy(Some(settings_json), env, None).await;

    let run_map = json!({
        "site_preferences.respect_robots_txt": false,
        "site_preferences.respect_use_signals": false,
        "crawl.handle_statuses": [401],
        "cache.mode": CacheMode::Replay,
        "fetch.coalesce": true,
    });
    let run_layer = Values::read(
        SettingsLayer::Run,
        run_map.as_object().unwrap(),
        Product::Foxhound,
    )
    .unwrap();
    let layers = Layers {
        run: run_layer,
        ..Layers::default()
    };
    let resolved = resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap();
    let tiers = super::FetchTiers::serving(Arc::clone(&transport) as Arc<dyn Transport>);
    let http = tiers
        .built(&live.browser, &live.context, &resolved, None)
        .await
        .expect("build HttpTier with Replay cache");
    let (of_run, second_copies) = test_run_hand_over_with(&live, &layers);
    let choice = TierChoice {
        tier: FetchTier::Http,
        forced: Some(Forced {
            label: None,
            strict_http: false,
        }),
    };
    let session_id = session("digest-session");

    let account_label = Values::read(
        SettingsLayer::Run,
        json!({
            "session": {
                "http_credentials": [{
                    "username": "alice",
                    "password": "env:DIGEST_PW",
                    "domains": ["auth.test"],
                }]
            }
        })
        .as_object()
        .unwrap(),
        Product::Foxhound,
    )
    .unwrap();

    let make_ho = |req_id: &str, domain_key: &str, label_settings: Values| {
        hand_over_with(
            &test_hand_over(
                &of_run,
                &second_copies,
                req_id,
                1,
                Arc::new(ToggleLease {
                    released: crate::sync::Mutex::new(false),
                }),
            ),
            |ho| {
                ho.domain_key = domain_key.to_owned();
                ho.label_settings = label_settings;
            },
        )
    };

    let serve_one = |req_id: &'static str, url: &'static str, ho: Arc<crate::HandOver>| {
        let tiers = &tiers;
        let http = &http;
        let live = &live;
        let choice = &choice;
        let session_id = &session_id;
        let second_copies = &second_copies;
        async move {
            let guard = tiers.attempt_pages(Arc::clone(&ho));
            let request = CrawlRequest {
                id: req_id.to_owned(),
                url: url.to_owned(),
                label: "account".to_owned(),
                method: HttpMethod::parse("GET").unwrap(),
                headers: BTreeMap::new(),
                body: None,
                payload: None,
                depth: 0,
            };
            let requester = Requester {
                request_id: req_id,
                session: session_id,
                label: "account",
                domain_key: &ho.domain_key,
                second_copies,
                declares_effect: false,
                paid: false,
            };
            let page_id = tiers
                .serve(
                    http,
                    &live.browser,
                    super::ServeRequest {
                        request: &request,
                        parsed_url: None,
                    },
                    &requester,
                    choice,
                    &ho,
                )
                .await
                .unwrap_or_else(|e| panic!("serve {url}: {e:?}"));
            let status = tiers.served_page(&page_id).unwrap().status();
            (page_id, status, guard)
        }
    };

    // (1) ServeHop + commit_cached never pollutes public cache & 2nd fetch gets fresh nonce -> 200.
    let (p1, s1, g1) = serve_one(
        "doc-1",
        "https://auth.test/doc",
        make_ho("doc-1", "auth.test", account_label.clone()),
    )
    .await;
    assert_eq!(s1, 200, "1st account ServeHop must succeed");
    tiers.commit_cached(&p1).await;
    drop(g1);

    let (p2, s2, g2) = serve_one(
        "doc-2",
        "https://auth.test/doc",
        make_ho("doc-2", "auth.test", account_label.clone()),
    )
    .await;
    assert_eq!(
        s2, 200,
        "2nd account ServeHop must bypass public cache and get a fresh nonce -> 200"
    );
    tiers.commit_cached(&p2).await;
    drop(g2);

    // Confirm public cache was NOT polluted: an anonymous request to /doc hits origin.
    let unauth_before_anon_probe = transport.state.lock().unauth_hits.len();
    let (_pa, sa, ga) = serve_one(
        "doc-anon-probe",
        "https://auth.test/doc",
        make_ho("doc-anon-probe", "auth.test", Values::default()),
    )
    .await;
    assert_eq!(sa, 401);
    assert_eq!(
        transport.state.lock().unauth_hits.len(),
        unauth_before_anon_probe + 1,
        "account ServeHop+commit_cached must never store a 401 in the public cache"
    );
    drop(ga);

    // (2) Anonymous cached 401 in public does not affect account on serve/page.request/page.goto,
    //     while unlisted host still caches for account.
    for (id, url, dk) in [
        ("anon-shared", "https://auth.test/shared", "auth.test"),
        ("anon-req", "https://auth.test/req", "auth.test"),
        ("anon-goto", "https://auth.test/goto", "auth.test"),
        (
            "anon-unlisted",
            "https://unlisted.test/cached",
            "unlisted.test",
        ),
        ("anon-redir", "https://public.test/redir", "public.test"),
    ] {
        let (pid, st, guard) = serve_one(id, url, make_ho(id, dk, Values::default())).await;
        tiers.commit_cached(&pid).await;
        if dk == "auth.test" || dk == "public.test" {
            assert_eq!(st, 401);
        } else {
            assert_eq!(st, 200);
        }
        drop(guard);
    }
    // Rotate/expire all nonces issued during anonymous warm-up so any stale cached 401 fails.
    transport.expire_all_nonces();
    let unlisted_after_warmup = transport.state.lock().unlisted_hits;
    let public_redir_after_warmup = transport.state.lock().public_redir_hits;

    // Sanity check: anonymous lookup of /shared IS served from public cache (0 origin hits).
    let unauth_before_cached_check = transport.state.lock().unauth_hits.len();
    let (_pc, sc, gc) = serve_one(
        "anon-shared-hit",
        "https://auth.test/shared",
        make_ho("anon-shared-hit", "auth.test", Values::default()),
    )
    .await;
    assert_eq!(sc, 401);
    assert_eq!(
        transport.state.lock().unauth_hits.len(),
        unauth_before_cached_check,
        "sanity check: public cache holds anonymous 401 for /shared"
    );
    drop(gc);

    // Account ServeHop bypasses anonymous cached 401 -> 200.
    let (acct_page, acct_status, acct_guard) = serve_one(
        "acct-shared",
        "https://auth.test/shared",
        make_ho("acct-shared", "auth.test", account_label.clone()),
    )
    .await;
    assert_eq!(
        acct_status, 200,
        "account ServeHop must ignore anonymous cached 401 and get fresh nonce -> 200"
    );

    // Account page.request bypasses anonymous cached 401 -> 200.
    let req_page = tiers.served_page(&acct_page).unwrap();
    let req_reply = super::calls::request::request(
        &tiers.served,
        &acct_page,
        req_page,
        PageRequestParams {
            page_id: acct_page.clone(),
            url: "https://auth.test/req".to_owned(),
            method: None,
            headers: None,
            post_data: None,
            max_redirects: None,
            secret_headers: None,
            json_secrets: None,
        },
    )
    .await
    .expect("account page.request must succeed");
    assert_eq!(
        req_reply.status, 200,
        "account page.request must ignore anonymous cached 401: {req_reply:?}"
    );

    // Account page.goto bypasses anonymous cached 401 -> 200.
    let goto_page = tiers.served_page(&acct_page).unwrap();
    let goto_reply = super::calls::navigation::navigate(
        &tiers.served,
        &acct_page,
        goto_page,
        super::calls::navigation::Step::To("https://auth.test/goto".to_owned()),
        PAGE_GOTO.name,
    )
    .await
    .expect("account page.goto must succeed");
    assert_eq!(
        goto_reply.response.as_ref().map(|r| r.status),
        Some(200),
        "account page.goto must ignore anonymous cached 401: {goto_reply:?}"
    );

    // Uncovered URL (cached 302 under cache.mode=replay) redirecting to covered URL
    // must bypass cache on the covered hop and authenticate across page.request, page.goto, and ServeHop.
    let redir_req_page = tiers.served_page(&acct_page).unwrap();
    let redir_req = super::calls::request::request(
        &tiers.served,
        &acct_page,
        redir_req_page,
        PageRequestParams {
            page_id: acct_page.clone(),
            url: "https://public.test/redir".to_owned(),
            method: None,
            headers: None,
            post_data: None,
            max_redirects: None,
            secret_headers: None,
            json_secrets: None,
        },
    )
    .await
    .expect("account page.request uncovered->covered redirect must succeed");
    assert_eq!(
        redir_req.status, 200,
        "account page.request redirect to covered domain must bypass cached 401: {redir_req:?}"
    );

    let redir_goto_page = tiers.served_page(&acct_page).unwrap();
    let redir_goto = super::calls::navigation::navigate(
        &tiers.served,
        &acct_page,
        redir_goto_page,
        super::calls::navigation::Step::To("https://public.test/redir".to_owned()),
        PAGE_GOTO.name,
    )
    .await
    .expect("account page.goto uncovered->covered redirect must succeed");
    assert_eq!(
        redir_goto.response.as_ref().map(|r| r.status),
        Some(200),
        "account page.goto redirect to covered domain must bypass cached 401: {redir_goto:?}"
    );

    // Unlisted host still hits public cache for account across page.request, page.goto, and serve.
    let unlisted_req_page = tiers.served_page(&acct_page).unwrap();
    let unlisted_req = super::calls::request::request(
        &tiers.served,
        &acct_page,
        unlisted_req_page,
        PageRequestParams {
            page_id: acct_page.clone(),
            url: "https://unlisted.test/cached".to_owned(),
            method: None,
            headers: None,
            post_data: None,
            max_redirects: None,
            secret_headers: None,
            json_secrets: None,
        },
    )
    .await
    .expect("unlisted page.request must succeed");
    assert_eq!(unlisted_req.status, 200);
    let unlisted_goto_page = tiers.served_page(&acct_page).unwrap();
    let unlisted_goto = super::calls::navigation::navigate(
        &tiers.served,
        &acct_page,
        unlisted_goto_page,
        super::calls::navigation::Step::To("https://unlisted.test/cached".to_owned()),
        PAGE_GOTO.name,
    )
    .await
    .expect("unlisted page.goto must succeed");
    assert_eq!(unlisted_goto.response.as_ref().map(|r| r.status), Some(200));
    drop(acct_guard);

    let (_pu, su, gu) = serve_one(
        "acct-unlisted",
        "https://unlisted.test/cached",
        make_ho("acct-unlisted", "unlisted.test", account_label.clone()),
    )
    .await;
    assert_eq!(su, 200);
    assert_eq!(
        transport.state.lock().unlisted_hits,
        unlisted_after_warmup,
        "unlisted host must still serve from Response cache for account"
    );
    drop(gu);

    let (_pr, sr, gr) = serve_one(
        "acct-redir",
        "https://public.test/redir",
        make_ho("acct-redir", "public.test", account_label.clone()),
    )
    .await;
    assert_eq!(
        sr, 200,
        "account ServeHop uncovered->covered redirect must bypass cached 401 and authenticate"
    );
    assert_eq!(
        transport.state.lock().public_redir_hits,
        public_redir_after_warmup,
        "uncovered 302 hop must serve from Response cache under cache.mode=replay while covered redirect target bypasses cache"
    );
    drop(gr);

    // (3) Concurrent ServeHop (fetch.coalesce=true) same Session get distinct nonces & both -> 200.
    let redeemed_before_concurrent = transport.state.lock().redeemed_nonces.len();
    transport.set_concurrent_barrier(Some(Arc::new(Barrier::new(2))));
    let ho_c1 = make_ho("conc-1", "auth.test", account_label.clone());
    let ho_c2 = make_ho("conc-2", "auth.test", account_label);
    let ((_pc1, sc1, gc1), (_pc2, sc2, gc2)) = tokio::join!(
        serve_one("conc-1", "https://auth.test/concurrent", ho_c1),
        serve_one("conc-2", "https://auth.test/concurrent", ho_c2),
    );
    assert_eq!(sc1, 200, "1st concurrent account ServeHop must succeed");
    assert_eq!(sc2, 200, "2nd concurrent account ServeHop must succeed");
    let concurrent_nonces: Vec<String> =
        transport.state.lock().redeemed_nonces[redeemed_before_concurrent..].to_vec();
    assert_eq!(concurrent_nonces.len(), 2, "{concurrent_nonces:?}");
    assert_ne!(
        concurrent_nonces[0], concurrent_nonces[1],
        "concurrent account ServeHops on same Session must redeem distinct nonces"
    );
    drop((gc1, gc2));

    live.finish().await;
}

/// N1 proof (ADR 0086): HTTP-tier 401 authentication retries must record the
/// retry's send timestamp in shared Politeness (`hand_over.sent(..., false)`)
/// on `serve`, `page.request`, and `page.goto` so subsequent paced requests
/// wait the full domain delay after the retry send, not the initial 401 send.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test(start_paused = true) with WallClockControl drives deterministic Politeness timing"
)]
#[tokio::test(start_paused = true)]
async fn http_auth_retry_updates_politeness_last_start_on_serve_request_and_goto() {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::time::{Duration, SystemTime};

    use bytes::Bytes;
    use goodfetch_engine::clock::WallClockControl;
    use goodfetch_engine::politeness::{Politeness, PolitenessOptions};
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_frontier::Pace;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::foxhound::crawl::CrawlRequest;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::foxhound::frontier::HttpMethod;
    use goodfetch_protocol::page::PAGE_GOTO;
    use goodfetch_protocol::page::request::PageRequestParams;
    use goodfetch_protocol::settings::SettingsLayer;
    use serde_json::json;

    use crate::choice::{Forced, TierChoice};
    use crate::driver::{Body, Hop, Reuse, Sending, Sent, Transport};
    use crate::headers::Headers;
    use crate::redundant::Requester;

    struct OneChunk(Option<Bytes>);
    impl Body for OneChunk {
        fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
            let next = self.0.take();
            Box::pin(async move { Ok(next) })
        }
    }

    struct JumpingBasicTransport {
        control: Arc<WallClockControl>,
        jump_ms: i64,
    }

    impl Transport for JumpingBasicTransport {
        fn send<'a>(&'a self, hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
            Box::pin(async move {
                if hop.headers.contains("authorization") {
                    let mut headers = Headers::new();
                    headers.push("content-type", "text/html; charset=utf-8");
                    Ok(Sent {
                        status: 200,
                        headers,
                        body: Box::new(OneChunk(Some(Bytes::from_static(
                            b"<html><body>ok</body></html>",
                        )))),
                        reused: false,
                        decoded: false,
                        certificate_exception: None,
                        custom_tls: false,
                        origin: None,
                        forwarded: false,
                    })
                } else {
                    self.control.jump_wall(self.jump_ms);
                    let mut headers = Headers::new();
                    headers.push("content-type", "text/html; charset=utf-8");
                    headers.push("www-authenticate", "Basic realm=\"r\"");
                    Ok(Sent {
                        status: 401,
                        headers,
                        body: Box::new(OneChunk(Some(Bytes::from_static(
                            b"<html><body>auth</body></html>",
                        )))),
                        reused: false,
                        decoded: false,
                        certificate_exception: None,
                        custom_tls: false,
                        origin: None,
                        forwarded: false,
                    })
                }
            })
        }
    }

    let control = Arc::new(WallClockControl::new());
    let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let clock = Clock::paused_with_jump(t0, &control);
    let env = BTreeMap::from([(OsString::from("BASIC_PW"), OsString::from("basic-secret"))]);
    let settings_json = json!({
        "site_preferences": { "respect_robots_txt": false, "respect_use_signals": false },
        "crawl": { "handle_statuses": [401] },
        "politeness": { "domain": { "delay": 10_000 } },
        "cache": { "mode": CacheMode::Off },
    });
    let live = LiveRun::start_with_clock_and_env(Some(settings_json), env, clock).await;

    let run_map = json!({
        "site_preferences.respect_robots_txt": false,
        "site_preferences.respect_use_signals": false,
        "crawl.handle_statuses": [401],
        "politeness.domain.delay": 10_000,
        "cache.mode": CacheMode::Off,
    });
    let run_layer = Values::read(
        SettingsLayer::Run,
        run_map.as_object().unwrap(),
        Product::Foxhound,
    )
    .unwrap();
    let layers = Layers {
        run: run_layer,
        ..Layers::default()
    };
    let resolved = resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap();
    let pace = Pace::of(&resolved);
    let politeness_owner = TaskOwner::root(BlockingPolicy::Inline);
    let politeness = Politeness::in_memory(&PolitenessOptions::default(), &politeness_owner)
        .expect("in-memory politeness");

    let transport: Arc<dyn Transport> = Arc::new(JumpingBasicTransport {
        control: Arc::clone(&control),
        jump_ms: 5_000,
    });
    let tiers = super::FetchTiers::serving(Arc::clone(&transport));
    let http = tiers
        .built(&live.browser, &live.context, &resolved, None)
        .await
        .expect("build HttpTier");

    let (base_of_run, second_copies) = test_run_hand_over_with(&live, &layers);
    let of_run = Arc::new(crate::gate::RunHandOver {
        run: Arc::clone(&base_of_run.run),
        keys: goodfetch_frontier::DomainKeys::of(&resolved),
        politeness: Some(politeness.clone()),
        crawl_delays: None,
        domain_delay: Duration::from_secs(10),
        adaptive_delay: false,
        domain_concurrency: None,
        pace,
        site_preferences: crate::site_preferences::SitePreferences::of(&resolved),
        robots_txt: crate::site_preferences::RobotsTxtCopies::of(
            &live.parts.identity,
            &live.parts.own_robots_txt,
        ),
        egress: Arc::clone(&base_of_run.egress),
        hops: Arc::clone(&base_of_run.hops),
        addresses: None,
        following: crate::chain::Following::of(&resolved),
        pending_bytes: crate::PendingBytes::for_run(live.parts.identity.metrics()),
    });

    let account_label = Values::read(
        SettingsLayer::Run,
        json!({
            "session": {
                "http_credentials": [{
                    "username": "alice",
                    "password": "env:BASIC_PW",
                    "domains": ["serve-auth.test", "req-auth.test", "goto-auth.test"],
                }]
            }
        })
        .as_object()
        .unwrap(),
        Product::Foxhound,
    )
    .unwrap();

    let ho = hand_over_with(
        &test_hand_over(
            &of_run,
            &second_copies,
            "pol-serve",
            1,
            Arc::new(ToggleLease {
                released: crate::sync::Mutex::new(false),
            }),
        ),
        |ho| {
            ho.domain_key = of_run.keys.key("https://serve-auth.test/doc");
            ho.label_settings = account_label;
        },
    );
    let guard = tiers.attempt_pages(Arc::clone(&ho));

    let choice = TierChoice {
        tier: FetchTier::Http,
        forced: Some(Forced {
            label: None,
            strict_http: false,
        }),
    };
    let session_id = session("pol-session");

    // 1. ServeHop retry advances Politeness last_start to T_start + 5s -> next 10s wait is T_start + 15s.
    let t_serve = clock.wall();
    let request = CrawlRequest {
        id: "pol-serve".to_owned(),
        url: "https://serve-auth.test/doc".to_owned(),
        label: "account".to_owned(),
        method: HttpMethod::parse("GET").unwrap(),
        headers: BTreeMap::new(),
        body: None,
        payload: None,
        depth: 0,
    };
    let requester = Requester {
        request_id: "pol-serve",
        session: &session_id,
        label: "account",
        domain_key: &ho.domain_key,
        second_copies: &second_copies,
        declares_effect: false,
        paid: false,
    };
    let page_id = tiers
        .serve(
            &http,
            &live.browser,
            super::ServeRequest {
                request: &request,
                parsed_url: None,
            },
            &requester,
            &choice,
            &ho,
        )
        .await
        .expect("serve succeeds after Basic retry");
    assert_eq!(tiers.served_page(&page_id).unwrap().status(), 200);
    let serve_key = of_run.keys.key("https://serve-auth.test/doc");
    let serve_wait =
        goodfetch_frontier::started_at_send(&politeness, &serve_key, clock, Some(pace))
            .await
            .unwrap();
    assert_eq!(
        serve_wait,
        Some(t_serve + Duration::from_secs(15)),
        "ServeHop 401 retry must record send at T+5s so 10s pace waits until T+15s"
    );

    // 2. page.request retry advances Politeness last_start to T_start + 5s -> next 10s wait is T_start + 15s.
    let t_req = clock.wall();
    let req_page = tiers.served_page(&page_id).unwrap();
    let req_reply = super::calls::request::request(
        &tiers.served,
        &page_id,
        req_page,
        PageRequestParams {
            page_id: page_id.clone(),
            url: "https://req-auth.test/api".to_owned(),
            method: None,
            headers: None,
            post_data: None,
            max_redirects: None,
            secret_headers: None,
            json_secrets: None,
        },
    )
    .await
    .expect("page.request succeeds");
    assert_eq!(req_reply.status, 200);
    let req_key = of_run.keys.key("https://req-auth.test/api");
    let req_wait = goodfetch_frontier::started_at_send(&politeness, &req_key, clock, Some(pace))
        .await
        .unwrap();
    assert_eq!(
        req_wait,
        Some(t_req + Duration::from_secs(15)),
        "page.request 401 retry must record send at T+5s so 10s pace waits until T+15s"
    );

    // 3. page.goto retry advances Politeness last_start to T_start + 5s -> next 10s wait is T_start + 15s.
    let t_goto = clock.wall();
    let goto_page = tiers.served_page(&page_id).unwrap();
    let goto_reply = super::calls::navigation::navigate(
        &tiers.served,
        &page_id,
        goto_page,
        super::calls::navigation::Step::To("https://goto-auth.test/next".to_owned()),
        PAGE_GOTO.name,
    )
    .await
    .expect("page.goto succeeds");
    assert_eq!(goto_reply.response.as_ref().map(|r| r.status), Some(200));
    let goto_key = of_run.keys.key("https://goto-auth.test/next");
    let goto_wait = goodfetch_frontier::started_at_send(&politeness, &goto_key, clock, Some(pace))
        .await
        .unwrap();
    assert_eq!(
        goto_wait,
        Some(t_goto + Duration::from_secs(15)),
        "page.goto 401 retry must record send at T+5s so 10s pace waits until T+15s"
    );

    drop(guard);
    drop(of_run);
    drop(politeness);
    politeness_owner.cancel();
    live.finish().await;
}
