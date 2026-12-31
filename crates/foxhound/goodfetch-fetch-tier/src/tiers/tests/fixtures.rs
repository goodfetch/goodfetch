//! Shared test harnesses and collapsed stubs for `tiers::tests`:
//! - [`LiveRun`] (unifying standard, settings, recording, tiers, and page-RPC engines),
//! - [`AlwaysLiveLease`] and [`ToggleLease`] (collapsing 7 `LeaseCheck` stubs),
//! - [`AllowHops`] (collapsing 2 `HopChecks` stubs),
//! - [`StubBrowserPages`] (collapsing 5 `BrowserPages` stubs),
//! - shared `HandOver`, transport, PDF, and body-encoding test helpers.

use std::net::Ipv4Addr;
use std::sync::Arc;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::dns::{HostMapping, ResolverConfiguration};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::tls::{CertificateExceptions, Trust};
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::response_cache::CacheMode;

use super::super::http_tier::SessionTransports;
use crate::transports::{LocalSource, TransportConfig};

/// The Run's transport configuration.
pub(super) fn config() -> TransportConfig {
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
pub(super) fn source(last: u8) -> LocalSource {
    LocalSource {
        ipv4: Some(Ipv4Addr::new(127, 0, 0, last)),
        ..LocalSource::default()
    }
}

pub(super) fn session(id: &str) -> SessionId {
    SessionId(id.to_owned())
}

pub(super) fn kept_count(sessions: &SessionTransports) -> usize {
    sessions.kept_count()
}

pub(super) fn raw_header(raw: &str, name: &str) -> Option<String> {
    raw.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name)
            .then(|| value.trim().to_owned())
    })
}

/// Builds a minimal [`super::super::HttpTier`] against loopback with a browser
/// transport identity for Session-level locale/header tests.
pub(super) fn loopback_browser_run_tier(
    resolved: &goodfetch_engine::settings::Resolved,
) -> (super::super::HttpTier, crate::driver::FetchBounds) {
    use goodfetch_engine::browser_cache::BuildPlatform;
    use goodfetch_page::document_request::DocumentRequest;

    use super::super::HttpTier;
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

/// Sends one JSON-RPC request line on `writer`, skips any notifications, and
/// returns the decoded JSON reply.
pub(super) async fn send_rpc_raw(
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
pub(super) async fn call_rpc_result(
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
pub(super) async fn send_rpc(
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
    pub(super) parts: goodfetch_engine::runs::RunParts,
    pub(in crate::tiers) browser: Arc<goodfetch_page::BrowserRun>,
    pub(super) engine: goodfetch_engine::EngineContext,
    pub(super) context: goodfetch_engine::CallContext,
    pub(super) second_copies: goodfetch_engine::admission::SecondCopies,
    pub(super) env: goodfetch_test_support::TestEnv,
    pub(super) writer: goodfetch_engine::transport::ConnectionWriter,
    pub(super) lines:
        tokio::io::Lines<tokio::io::BufReader<goodfetch_engine::transport::ConnectionReader>>,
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
    tiers: Option<super::super::FetchTiers>,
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
) -> goodfetch_engine::Dependencies {
    goodfetch_engine::Dependencies {
        environment,
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: goodfetch_engine::home::Home::new(env.home().to_path_buf()),
        clock: Clock::system(),
        entropy: goodfetch_engine::entropy::Entropy::seeded(1),
        blocking: goodfetch_engine::tasks::BlockingPolicy::Inline,
        run_state_location: goodfetch_engine::home::RunStateLocation::PerMajor,
        run_state: goodfetch_engine::run_state::RunStateOptions::default(),
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
    }
}

impl LiveRun {
    pub(super) async fn start() -> Self {
        Self::start_with_options(None, None, std::collections::BTreeMap::new(), None, None).await
    }

    pub(super) async fn start_with_pages(tiers: super::super::FetchTiers) -> Self {
        Self::start_with_options(
            Some(serde_json::json!({
                "site_preferences": { "respect_robots_txt": false },
                "fetch": { "block_classification": false },
            })),
            None,
            std::collections::BTreeMap::new(),
            None,
            Some(tiers),
        )
        .await
    }

    pub(super) async fn start_with_tiers(tiers: super::super::FetchTiers) -> Self {
        Self::start_with_options(
            None,
            None,
            std::collections::BTreeMap::new(),
            None,
            Some(tiers),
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
        )
        .await
    }

    pub(in crate::tiers) async fn start_with_env_and_policy(
        crawl_settings: Option<serde_json::Value>,
        environment: std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>,
        operator_policy: Option<&str>,
    ) -> Self {
        Self::start_with_options(crawl_settings, None, environment, operator_policy, None).await
    }

    pub(super) async fn start_with_recording(recording: serde_json::Value) -> Self {
        Self::start_with_options(
            None,
            Some(recording),
            std::collections::BTreeMap::new(),
            None,
            None,
        )
        .await
    }

    pub(super) async fn call_rpc(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> serde_json::Value {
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
        tiers: Option<super::super::FetchTiers>,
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
        let dependencies = test_live_dependencies(&env, environment);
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
            (&parts.state, Clock::system()),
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

pub(super) fn test_run_hand_over(
    live: &LiveRun,
) -> (
    Arc<crate::gate::RunHandOver>,
    goodfetch_engine::admission::SecondCopies,
) {
    test_run_hand_over_with(live, &goodfetch_engine::settings::Layers::default())
}

pub(super) fn test_run_hand_over_with(
    live: &LiveRun,
    layers: &goodfetch_engine::settings::Layers,
) -> (
    Arc<crate::gate::RunHandOver>,
    goodfetch_engine::admission::SecondCopies,
) {
    use goodfetch_engine::egress::Policy;
    use goodfetch_engine::settings::resolve;
    use goodfetch_protocol::catalog::Product;

    use crate::gate::RunHandOver;
    use crate::site_preferences::RobotsTxtCopies;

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

pub(super) fn hand_over_with(
    base: &crate::gate::HandOver,
    customize: impl FnOnce(&mut crate::gate::HandOverInputs),
) -> Arc<crate::gate::HandOver> {
    let mut inputs = crate::gate::HandOverInputs::clone(base);
    customize(&mut inputs);
    Arc::new(crate::gate::HandOver::new(inputs))
}

pub(super) fn test_hand_over(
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

#[derive(Debug)]
pub(super) struct ToggleLease {
    pub(super) released: crate::sync::Mutex<bool>,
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

#[derive(Debug)]
pub(super) struct AlwaysLiveLease;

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

/// Unified configurable [`goodfetch_page::page_value::BrowserPages`] test stub
/// replacing the five per-test `BrowserPages` stubs (`OversizedDomPages`,
/// `RecordingReadPages`, `RecordingClassifyPages`,
/// `CountingDocumentRequestPages`, and `ScriptedLightPages`).
enum StubReadMode {
    Unreachable(&'static str),
    AlwaysHtmlJson { html: String, base: &'static str },
    SignatureHtmlJson { html: String, base: &'static str },
    RecordArg(Arc<crate::sync::Mutex<Vec<serde_json::Value>>>),
}

pub(super) struct StubBrowserPages {
    read_mode: StubReadMode,
    classify_calls: Option<Arc<crate::sync::Mutex<Vec<goodfetch_protocol::page::PageResponse>>>>,
    doc_request_calls: Option<Arc<crate::sync::AtomicU64>>,
    doc_request: Option<goodfetch_page::document_request::DocumentRequest>,
    allow_open: bool,
    allow_fetch: bool,
    next_id: crate::sync::AtomicU64,
    pub(super) plain_opens: crate::sync::AtomicU64,
    pub(super) before_nav_opens: crate::sync::AtomicU64,
    pub(super) click_calls: crate::sync::AtomicU64,
    pub(super) closed: crate::sync::Mutex<Vec<goodfetch_protocol::page::PageId>>,
}

impl StubBrowserPages {
    fn base() -> Self {
        Self {
            read_mode: StubReadMode::Unreachable("unexpected BrowserPages::read in stub"),
            classify_calls: None,
            doc_request_calls: None,
            doc_request: None,
            allow_open: false,
            allow_fetch: true,
            next_id: crate::sync::AtomicU64::new(1),
            plain_opens: crate::sync::AtomicU64::new(0),
            before_nav_opens: crate::sync::AtomicU64::new(0),
            click_calls: crate::sync::AtomicU64::new(0),
            closed: crate::sync::Mutex::new(Vec::new()),
        }
    }

    pub(super) fn oversized_dom(html: String) -> Self {
        Self {
            read_mode: StubReadMode::AlwaysHtmlJson {
                html,
                base: "https://shop.test/big-dom",
            },
            ..Self::base()
        }
    }

    pub(super) fn recording_reads(reads: Arc<crate::sync::Mutex<Vec<serde_json::Value>>>) -> Self {
        Self {
            read_mode: StubReadMode::RecordArg(reads),
            ..Self::base()
        }
    }

    pub(super) fn recording_classify(
        calls: Arc<crate::sync::Mutex<Vec<goodfetch_protocol::page::PageResponse>>>,
    ) -> Self {
        Self {
            classify_calls: Some(calls),
            ..Self::base()
        }
    }

    pub(super) fn counting_document_requests(
        calls: Arc<crate::sync::AtomicU64>,
        document: Option<goodfetch_page::document_request::DocumentRequest>,
    ) -> Self {
        Self {
            doc_request_calls: Some(calls),
            doc_request: document,
            allow_fetch: false,
            ..Self::base()
        }
    }

    pub(super) fn scripted_light(html: impl Into<String>) -> Self {
        Self {
            read_mode: StubReadMode::SignatureHtmlJson {
                html: html.into(),
                base: "https://shop.test/light",
            },
            allow_open: true,
            ..Self::base()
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

impl goodfetch_page::page_value::BrowserPages for StubBrowserPages {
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
        assert!(self.allow_open, "unexpected BrowserPages::open on stub");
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
        assert!(
            self.allow_open,
            "unexpected BrowserPages::open_with_before_navigation on stub"
        );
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
        if let Some(calls) = &self.doc_request_calls {
            calls.fetch_add(1, crate::sync::Ordering::SeqCst);
        }
        Box::pin(std::future::ready(Ok(self.doc_request.clone())))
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
        assert!(self.allow_fetch, "unexpected BrowserPages::fetch on stub");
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
        operation: &'static str,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<Option<serde_json::Value>, goodfetch_engine::CallError>,
    > {
        match &self.read_mode {
            StubReadMode::Unreachable(msg) => unreachable!("{msg}"),
            StubReadMode::AlwaysHtmlJson { html, base } => {
                Box::pin(std::future::ready(Ok(Some(serde_json::json!({
                    "html": html,
                    "base": base,
                })))))
            }
            StubReadMode::SignatureHtmlJson { html, base } => {
                let answer = (operation == "revisit.signature").then(|| {
                    serde_json::json!({
                        "html": html,
                        "base": base,
                    })
                });
                Box::pin(std::future::ready(Ok(answer)))
            }
            StubReadMode::RecordArg(reads) => {
                reads.lock().push(argument);
                Box::pin(std::future::ready(Ok(Some(serde_json::Value::Bool(true)))))
            }
        }
    }

    fn formats<'a>(
        &'a self,
        _page_id: &'a goodfetch_protocol::page::PageId,
        _request: goodfetch_protocol::page::FormatsRequest,
    ) -> goodfetch_page::page_value::Opening<
        'a,
        Result<goodfetch_protocol::page::PageFormats, goodfetch_engine::CallError>,
    > {
        unreachable!("unexpected BrowserPages::formats on stub")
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
        let calls = self.classify_calls.as_ref()?;
        calls.lock().push(response.clone());
        (response.status == 403 || markup.contains("blocked-marker")).then_some(
            goodfetch_page::blocks::Block {
                cause: goodfetch_protocol::block::BlockCause::Challenge,
                rule: "test-challenge",
            },
        )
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

/// Shared [`crate::gate::HopChecks`] stub that allows every hop.
pub(super) struct AllowHops;

impl crate::gate::HopChecks for AllowHops {
    fn check(&self, _hop: crate::gate::ChainHop) -> crate::gate::HopAnswer<'_> {
        Box::pin(std::future::ready(Ok(goodfetch_frontier::Hop::Follow)))
    }

    fn rewrite(&self, _hop: crate::gate::ChainHop) -> crate::gate::HopAnswer<'_> {
        Box::pin(std::future::ready(Ok(goodfetch_frontier::Hop::Follow)))
    }

    fn reached(&self, _hop: crate::gate::ChainHop) -> crate::gate::HopAnswer<'_> {
        Box::pin(std::future::ready(Ok(goodfetch_frontier::Hop::Follow)))
    }
}

pub(super) fn resolve_foxhound_run(
    run_json: &serde_json::Value,
) -> goodfetch_engine::settings::Resolved {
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

/// Builds a minimal valid single-page PDF containing `text` for `SelectedPdf`
/// analysis-pool offloading unit tests (`#4865`).
pub(super) fn minimal_one_page_pdf(text: &str) -> bytes::Bytes {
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

pub(super) struct UnusedTransport;

impl crate::driver::Transport for UnusedTransport {
    fn send<'a>(
        &'a self,
        _hop: &'a crate::driver::Hop,
        _reuse: crate::driver::Reuse,
    ) -> crate::driver::Sending<'a, crate::driver::Sent> {
        unreachable!("scripted BrowserPages open_light must not use HTTP transport")
    }
}

pub(super) fn struct_shift_jis_transport(bytes: &[u8]) -> impl crate::driver::Transport {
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

pub(super) fn scripted_transport(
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
pub(super) fn decode_stored_body(handle: &goodfetch_protocol::page::BodyHandle) -> String {
    let bytes = std::fs::read(&handle.path).expect("stored body file exists");
    let encoding = encoding_rs::Encoding::for_label(handle.encoding.as_bytes())
        .unwrap_or_else(|| panic!("non-canonical BodyHandle.encoding `{}`", handle.encoding));
    encoding.decode(&bytes).0.into_owned()
}

pub(super) fn test_http_tier_with_transport(
    transport: Arc<dyn crate::driver::Transport>,
) -> super::super::HttpTier {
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

pub(super) async fn open_test_served_page(
    tiers: &super::super::FetchTiers,
    live: &LiveRun,
    http: &super::super::HttpTier,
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
            super::super::ServeRequest {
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

pub(super) fn test_run_hand_over_no_preferences(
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

pub(super) async fn fetch_response_body_rpc(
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

pub(super) async fn register_test_light_page(
    tiers: &super::super::FetchTiers,
    live: &LiveRun,
    page_id: &goodfetch_protocol::page::PageId,
    http: super::super::HttpTier,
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
        Some(super::super::served::LiveLightSession {
            session,
            _permit: permit,
        }),
    );
}

pub(super) struct ScriptedResponse {
    pub(super) status: u16,
    pub(super) headers: Vec<(String, String)>,
    body: bytes::Bytes,
}

pub(super) struct RouteTransport {
    pub(super) routes: std::collections::BTreeMap<String, ScriptedResponse>,
    pub(super) hits: Arc<crate::sync::Mutex<Vec<crate::driver::Hop>>>,
}

pub(super) struct TestBody(pub(super) Option<bytes::Bytes>);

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

pub(super) fn scripted_fetch_routes() -> std::collections::BTreeMap<String, ScriptedResponse> {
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

pub(super) struct ServeFixture {
    pub(super) live: LiveRun,
    pub(super) tiers: super::super::FetchTiers,
    pub(super) http: super::super::HttpTier,
    pub(super) of_run: Arc<crate::gate::RunHandOver>,
    pub(super) second_copies: goodfetch_engine::admission::SecondCopies,
    pub(super) classify_calls: Arc<crate::sync::Mutex<Vec<goodfetch_protocol::page::PageResponse>>>,
    pub(super) hits: Arc<crate::sync::Mutex<Vec<crate::driver::Hop>>>,
    pub(super) choice: crate::choice::TierChoice,
    session_id: SessionId,
}

impl ServeFixture {
    pub(super) async fn start(block_classification: bool) -> Self {
        Self::with_cache(block_classification, CacheMode::Replay).await
    }

    pub(super) async fn with_cache(block_classification: bool, mode: CacheMode) -> Self {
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
        let tiers = super::super::FetchTiers::serving(Arc::clone(&transport));
        tiers.opened(Arc::new(StubBrowserPages::recording_classify(Arc::clone(
            &classify_calls,
        ))));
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

    pub(super) async fn cache_previous_read(&self, url: &url::Url, control: &str) {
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

    pub(super) fn hand_over(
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

    pub(super) async fn read_feed(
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

    pub(super) async fn serve_page(
        &self,
        req_id: &'static str,
        url: &str,
        need_tree: bool,
        content_types: crate::content_types::ContentTypes,
    ) -> (goodfetch_protocol::page::PageId, super::super::AttemptPages) {
        let ho = self.hand_over(req_id, need_tree, content_types);
        self.try_serve_page(req_id, url, ho)
            .await
            .unwrap_or_else(|e| panic!("serve {url}: {e:?}"))
    }

    pub(super) async fn try_serve_page(
        &self,
        req_id: &'static str,
        url: &str,
        ho: Arc<crate::HandOver>,
    ) -> Result<(goodfetch_protocol::page::PageId, super::super::AttemptPages), crate::Unfollowed>
    {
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
                super::super::ServeRequest {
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
