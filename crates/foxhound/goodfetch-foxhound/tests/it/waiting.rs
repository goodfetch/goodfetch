//! Why a crawl's due requests wait, on Foxhound's executable over stdio
//! against the Proving ground (spec #213's Seam 1; ADR 0102): a crawl held
//! by each waiting reason the engine builds reports it in `run.progress`,
//! one group per reason, with its count, the domains it holds with when
//! each is next admitted, and the setting behind the wait with its value
//! and layer. The `governor` reason has its own case in `governor.rs`. The
//! same reasons are checked on the paused clock in process (the crawl
//! crate's `start/tests/progress.rs`, Seam 3), where a next admission's
//! time is exact; the executable runs on the OS clock, so here a time is
//! checked as given.
use goodfetch_test_support::{ProvingGround, TestEnv};
use serde_json::{Value, json};

/// The Proving ground's seed.
const SEED: u64 = 1547;

/// The `statuses` family's host: articles, and every HTTP error status.
const STATUSES: &str = "statuses.test";

/// The `sitemap-seed` family's host, a second domain of articles.
const ARTICLES: &str = "sitemap-seed.test";

/// The `scope` family's host, whose `/quiet` page answers the status its
/// query asks for.
const SCOPE: &str = "scope.test";

/// The settings of a crawl of the three hosts on `proving_ground`, with
/// `more` merged in.
fn settings(proving_ground: &ProvingGround, more: &Value) -> Value {
    let ip = proving_ground.address().ip().to_string();
    let mut settings = json!({
        "network": { "resolve": { STATUSES: [&ip], ARTICLES: [&ip], SCOPE: [&ip] } },
        "egress": { "private_ranges": [STATUSES, ARTICLES, SCOPE] },
    });
    if let (Some(settings), Some(more)) = (settings.as_object_mut(), more.as_object()) {
        for (key, value) in more {
            settings.insert(key.clone(), value.clone());
        }
    }
    settings
}

/// How the test's handler answers a crawl request.
#[derive(Clone, Copy)]
enum Handling {
    /// It holds the request, unanswered, until the case ends.
    Holds,
    /// It commits nothing and ends the attempt.
    Answers,
}

/// Starts the crawl `waits` of `seeds` under `more` settings and, once
/// `crawl.start` answered, so the Run exists, follows its
/// progress from its first value to the first that holds a wait group of
/// `reason`, each crawl request meanwhile handled as `handling` says;
/// answers that group, once every held request is answered and the
/// engine ended.
fn first_group(seeds: &[String], more: &Value, reason: &str, handling: Handling) -> Value {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = crate::site::engine_on(&env, &proving_ground);
    let seeds: Vec<Value> = seeds
        .iter()
        .map(|seed| {
            let (host, path) = seed.split_once('/').unwrap();
            json!({ "url": proving_ground.url(host, &format!("/{path}")), "label": "page" })
        })
        .collect();
    engine.send(&json!({
        "jsonrpc": "2.0", "id": "start", "method": "crawl.start",
        "params": { "run_id": "waits", "seeds": seeds, "settings": settings(&proving_ground, more), "labels": { "page": {} } },
    }));
    let mut held = Vec::new();
    let mut params = json!({ "run_id": "waits" });
    let mut started = false;
    let mut asked = false;
    let group = loop {
        if started && !asked {
            engine.send(&json!({
                "jsonrpc": "2.0", "id": "progress", "method": "run.progress", "params": params,
            }));
            asked = true;
        }
        let message = engine.next().expect("the engine closed");
        if message["method"] == "crawl_request.handle" {
            match handling {
                Handling::Holds => held.push(message),
                Handling::Answers => {
                    engine.send(&json!({ "jsonrpc": "2.0", "id": message["id"], "result": {} }));
                }
            }
            continue;
        }
        if message["id"] == "start" {
            assert_eq!(message["result"]["run_id"], "waits", "{message}");
            started = true;
        }
        if message["id"] != "progress" {
            continue;
        }
        asked = false;
        let progress = &message["result"];
        if let Some(group) = progress["waiting"]
            .as_array()
            .and_then(|groups| groups.iter().find(|group| group["reason"] == reason))
        {
            break group.clone();
        }
        assert_eq!(progress["last"], false, "the crawl ended: {message}");
        params["after"] = progress["position"].clone();
    };
    for request in held {
        engine.send(&json!({ "jsonrpc": "2.0", "id": request["id"], "result": {} }));
    }
    assert!(engine.finished());
    group
}

/// A domain at its concurrency, its one request held by the handler, holds
/// its next due request under `domain_concurrency`, naming
/// `politeness.domain.concurrency` with its value, its layer and, for the
/// run layer, its origin (ADR 0083).
///
/// Covers: `story:3-162`, `operation:run.progress`, `setting:politeness.domain.concurrency`
#[test]
fn a_domain_at_its_concurrency_holds_its_due_requests_under_domain_concurrency() {
    let group = first_group(
        &[
            format!("{STATUSES}/articles/A-0001"),
            format!("{STATUSES}/articles/A-0002"),
        ],
        &json!({ "politeness": { "domain": { "concurrency": 1 } } }),
        "domain_concurrency",
        Handling::Holds,
    );

    assert_eq!(
        group,
        json!({
            "reason": "domain_concurrency",
            "count": 1,
            "domains": [{ "domain": STATUSES }],
            "setting": {
                "key": "politeness.domain.concurrency",
                "value": 1,
                "layer": "run",
                "origin": "settings",
            },
        })
    );
}

/// A domain whose last request started less than its delay ago holds the
/// next under `domain_delay`, saying when it is next admitted.
///
/// Covers: `story:3-162`, `operation:run.progress`, `setting:politeness.domain.delay`
#[test]
fn a_domain_within_its_delay_holds_its_next_request_under_domain_delay() {
    let group = first_group(
        &[
            format!("{STATUSES}/articles/A-0001"),
            format!("{STATUSES}/articles/A-0002"),
        ],
        &json!({
            "politeness": { "domain": { "delay": 3_600_000 } },
            "site_preferences": { "respect_robots_txt": false },
        }),
        "domain_delay",
        Handling::Answers,
    );

    assert_eq!(
        (
            &group["count"],
            &group["domains"][0]["domain"],
            group["domains"][0]["next_admitted_at"].is_string(),
            &group["setting"],
        ),
        (
            &json!(1),
            &json!(STATUSES),
            true,
            &json!({
                "key": "politeness.domain.delay",
                "value": 3_600_000,
                "layer": "run",
                "origin": "settings",
            }),
        )
    );
}

/// A domain whose site answered `503` backs off: its requests wait under
/// `backoff`, saying when it is next admitted and naming
/// `politeness.backoff.max` (ADR 0118). Each page is fetched on the `http`
/// tier before its handler runs, one at a time, the `503` first, and the
/// backoff's first wait outlasts the case.
///
/// Covers: `story:3-162`, `operation:run.progress`, `setting:politeness.backoff.max`
#[test]
fn a_domain_whose_site_answered_503_holds_its_requests_under_backoff() {
    let group = first_group(
        &[
            format!("{SCOPE}/quiet?mark=backoff&status=503"),
            format!("{SCOPE}/quiet?mark=next"),
        ],
        &json!({
            "fetch": { "tier": "http" },
            "politeness": {
                "domain": { "concurrency": 1, "delay": 0 },
                "backoff": { "initial": 30_000 },
            },
        }),
        "backoff",
        Handling::Answers,
    );

    assert_eq!(
        (
            &group["domains"][0]["domain"],
            group["domains"][0]["next_admitted_at"].is_string(),
            &group["setting"],
        ),
        (
            &json!(SCOPE),
            true,
            &json!({ "key": "politeness.backoff.max", "value": 60_000, "layer": "default" }),
        )
    );
}

/// A due request no domain holds waits under `handler_concurrency` while
/// the handlers already run `crawl.handler.concurrency` requests.
///
/// Covers: `story:3-162`, `operation:run.progress`, `setting:crawl.handler.concurrency`
#[test]
fn a_due_request_waits_under_handler_concurrency_while_the_handlers_are_busy() {
    let group = first_group(
        &[
            format!("{STATUSES}/articles/A-0001"),
            format!("{ARTICLES}/books/1"),
        ],
        &json!({ "crawl": { "handler": { "concurrency": 1 } } }),
        "handler_concurrency",
        Handling::Holds,
    );

    assert_eq!(
        (&group["reason"], &group["count"], &group["setting"]),
        (
            &json!("handler_concurrency"),
            &json!(1),
            &json!({
                "key": "crawl.handler.concurrency",
                "value": 1,
                "layer": "run",
                "origin": "settings",
            }),
        )
    );
}

#[expect(
    clippy::disallowed_types,
    reason = "the gated browser pages track opened sessions in one step, never held across awaits (ADR 0060)"
)]
mod replacement_session_wait {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::{Arc, Mutex};

    use goodfetch_engine::run_identity::RunIdentity;
    use goodfetch_engine::tls::ExceptionUsed;
    use goodfetch_engine::transport::{self, InMemoryDialer};
    use goodfetch_engine::{CallContext, CallError};
    use goodfetch_fetch_tier::{BuiltIn, PooledSession};
    use goodfetch_page::BrowserRun;
    use goodfetch_page::blocks::Block;
    use goodfetch_page::document_request::{DocumentRequest, Unread};
    use goodfetch_page::page_value::{
        BrowserPages, CosmeticSelectors, EngineFetch, EngineFetched, FetchedBody, Opening,
        OwnFetch, PageValue, ServedFormatsAhead,
    };
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::{ProductVersion, Surface};
    use goodfetch_protocol::jsonrpc::ProtocolFailure;
    use goodfetch_protocol::page::{
        FormatsRequest, Navigated, PageFormats, PageId, PageResponse, SessionId,
    };
    use goodfetch_protocol::run::RunId;
    use goodfetch_test_client::Hello;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::sync::Notify;

    pub(super) struct GatedPages {
        pub(super) opened: Mutex<BTreeSet<SessionId>>,
        pub(super) pages: Mutex<u64>,
        pub(super) replacement_started: Arc<Notify>,
        pub(super) replacement_release: Arc<Notify>,
    }

    impl BrowserPages for GatedPages {
        fn is_session_open<'a>(
            &'a self,
            _run_id: &'a RunId,
            pooled: &'a PooledSession,
        ) -> Opening<'a, bool> {
            let is_open = self.opened.lock().unwrap().contains(&pooled.id);
            Box::pin(std::future::ready(is_open))
        }

        fn open_session<'a>(
            &'a self,
            _run_id: &'a RunId,
            pooled: &'a PooledSession,
            _attempt: Option<&'a goodfetch_protocol::page::PageAttempt>,
            _context: &'a CallContext,
        ) -> Opening<'a, Result<(), CallError>> {
            let id = pooled.id.clone();
            let is_replacement =
                pooled.proxy_kind == Some(goodfetch_protocol::page::proxy::ProxyKind::Isp);
            Box::pin(async move {
                if is_replacement {
                    self.replacement_started.notify_one();
                    self.replacement_release.notified().await;
                }
                self.opened.lock().unwrap().insert(id);
                Ok(())
            })
        }

        fn open<'a>(
            &'a self,
            _run_id: &'a RunId,
            _pooled: &'a PooledSession,
            own: OwnFetch<'a>,
            _context: &'a CallContext,
        ) -> Opening<'a, Result<(PageId, Navigated), CallError>> {
            let url = own.url.to_owned();
            Box::pin(async move {
                let number = {
                    let mut pages = self.pages.lock().unwrap();
                    *pages += 1;
                    *pages
                };
                Ok((
                    PageId(format!("browser-{number}")),
                    Navigated {
                        response: Some(PageResponse {
                            url,
                            status: 200,
                            status_text: "OK".to_owned(),
                            headers: BTreeMap::from([(
                                "content-type".to_owned(),
                                "text/html; charset=utf-8".to_owned(),
                            )]),
                            encoding: Some("UTF-8".to_owned()),
                            request_id: format!("req-{number}"),
                            from_service_worker: false,
                            redirect_chain: Vec::new(),
                        }),
                    },
                ))
            })
        }

        fn close<'a>(&'a self, _page_id: &'a PageId) -> Opening<'a, ()> {
            Box::pin(async {})
        }

        fn document_request<'a>(
            &'a self,
            _run: &'a RunIdentity,
        ) -> Opening<'a, Result<Option<DocumentRequest>, Unread>> {
            Box::pin(std::future::ready(Ok(None)))
        }

        fn certificate_exception<'a>(
            &'a self,
            _page_id: &'a PageId,
            _host: &'a str,
        ) -> Opening<'a, Option<ExceptionUsed>> {
            Box::pin(async { None })
        }

        fn retire<'a>(
            &'a self,
            _run_id: &'a RunId,
            pooled: &'a SessionId,
            _context: &'a CallContext,
        ) -> Opening<'a, Result<(), CallError>> {
            self.opened.lock().unwrap().remove(pooled);
            Box::pin(async { Ok(()) })
        }

        fn fetch<'a>(
            &'a self,
            _run_id: &'a RunId,
            _pooled: &'a PooledSession,
            _value: PageValue,
            request: &'a EngineFetch,
            _context: &'a CallContext,
        ) -> Opening<'a, Result<EngineFetched, CallError>> {
            let url = request.url.clone();
            Box::pin(async move {
                Ok(EngineFetched {
                    url,
                    status: 200,
                    headers: Vec::new(),
                    body: FetchedBody::Whole(Vec::new()),
                    forwarded: false,
                    observation: goodfetch_page::page_value::FetchObservation::Live,
                })
            })
        }

        fn read<'a>(
            &'a self,
            _page_id: &'a PageId,
            _function: &'static str,
            _argument: Value,
            _cosmetic: CosmeticSelectors,
            _operation: &'static str,
        ) -> Opening<'a, Result<Option<Value>, CallError>> {
            Box::pin(async { Ok(None) })
        }

        fn formats<'a>(
            &'a self,
            _page_id: &'a PageId,
            _request: FormatsRequest,
        ) -> Opening<'a, Result<PageFormats, CallError>> {
            Box::pin(async {
                Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    "no formats",
                ))
            })
        }

        fn served_formats<'a>(
            &'a self,
            _run: &'a BrowserRun,
            _request: FormatsRequest,
            _label: Option<BuiltIn>,
        ) -> Opening<'a, Option<Arc<dyn ServedFormatsAhead>>> {
            Box::pin(std::future::ready(None))
        }

        fn prepare_served_formats(&self, _run: &BrowserRun) {}

        fn classify(&self, _response: &PageResponse, _markup: &str) -> Option<Block> {
            None
        }
    }

    async fn send_line(writer: &mut transport::ConnectionWriter, msg: &str) {
        writer.write_all(msg.as_bytes()).await.unwrap();
        writer.write_all(b"\n").await.unwrap();
    }

    pub(super) async fn drive_client(
        dialer: InMemoryDialer,
        replacement_started: Arc<Notify>,
        replacement_release: Arc<Notify>,
    ) -> Value {
        let (reader, mut writer) = dialer.connect().await.unwrap().split();
        let mut lines = BufReader::new(reader).lines();
        let hello = Hello::needing(Product::Foxhound)
            .id("hello")
            .surface(Surface::Rust)
            .with(|p| p.product_version = ProductVersion::parse("1.4.0").unwrap())
            .message()
            .to_string();
        send_line(&mut writer, &hello).await;
        let _ = lines.next_line().await.unwrap().unwrap();

        let start = json!({
            "jsonrpc": "2.0",
            "id": "start",
            "method": "crawl.start",
            "params": {
                "run_id": "session-wait",
                "seeds": [{ "url": "https://shop.test/page/1", "label": "page" }],
                "labels": { "page": {} },
                "datasets": [{ "name": "pages" }],
                "settings": {
                    "fetch": { "tier": "browser" },
                    "politeness": { "domain": { "concurrency": 1, "delay": 0 } },
                    "session": { "pool": { "max_size": 1 } },
                    "crawl": { "retry": { "max": 0 } },
                    "network": { "resolve": { "shop.test": ["127.0.0.1"] } },
                    "egress": { "private_ranges": ["shop.test"] },
                    "proxy": { "provider": "list" },
                },
            },
        });
        send_line(&mut writer, &start.to_string()).await;

        loop {
            let line = lines.next_line().await.unwrap().unwrap();
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg["id"] == "start" {
                assert!(msg.get("result").is_some(), "crawl.start failed: {msg}");
            }
            if msg["method"] == "crawl_request.handle" {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "error": {
                        "code": -32003,
                        "message": "blocked",
                        "data": { "code": "blocked", "retryable": false, "cause": "ip_block" },
                    },
                });
                send_line(&mut writer, &err.to_string()).await;
                break;
            }
        }

        replacement_started.notified().await;
        let session_group = poll_session_wait(&mut writer, &mut lines).await;
        replacement_release.notify_one();
        finish_crawl(&mut writer, &mut lines).await;
        session_group
    }

    async fn poll_session_wait(
        writer: &mut transport::ConnectionWriter,
        lines: &mut tokio::io::Lines<BufReader<transport::ConnectionReader>>,
    ) -> Value {
        let mut params = json!({ "run_id": "session-wait" });
        loop {
            let req = json!({
                "jsonrpc": "2.0",
                "id": "progress",
                "method": "run.progress",
                "params": params,
            });
            send_line(writer, &req.to_string()).await;
            let line = lines.next_line().await.unwrap().unwrap();
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg["id"] != "progress" {
                continue;
            }
            let progress = &msg["result"];
            if let Some(group) = progress["waiting"]
                .as_array()
                .and_then(|groups| groups.iter().find(|g| g["reason"] == "session"))
            {
                return group.clone();
            }
            assert_eq!(
                progress["last"], false,
                "crawl ended before session wait: {msg}"
            );
            params["after"] = progress["position"].clone();
        }
    }

    async fn finish_crawl(
        writer: &mut transport::ConnectionWriter,
        lines: &mut tokio::io::Lines<BufReader<transport::ConnectionReader>>,
    ) {
        send_line(
            writer,
            &json!({
                "jsonrpc": "2.0",
                "id": "finish",
                "method": "run.finish",
                "params": { "run_id": "session-wait" },
            })
            .to_string(),
        )
        .await;
        while let Some(line) = lines.next_line().await.unwrap() {
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg["method"] == "crawl_request.handle" {
                send_line(
                    writer,
                    &json!({ "jsonrpc": "2.0", "id": msg["id"], "result": {} }).to_string(),
                )
                .await;
            } else if msg["id"] == "finish" {
                assert_eq!(msg["result"]["lifecycle"], json!("finished"), "{msg}");
                break;
            }
        }
        writer.shutdown().await.unwrap();
        while let Ok(Some(_)) = lines.next_line().await {}
    }
}

/// A crawl whose Session was retired on an IP block reports waiting reason
/// `session` in `run.progress()` while the replacement Session opens (ADR
/// 0102; #1145).
///
/// Covers: `story:8-225`, `operation:run.progress`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test runs on the paused Clock and Entropy in process (ADR 0059)"
)]
#[expect(
    clippy::disallowed_types,
    reason = "the gated browser pages track opened sessions in one step, never held across awaits (ADR 0060)"
)]
fn a_request_awaiting_a_replacement_session_reports_session_waiting_reason() {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::{Arc, Mutex};

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::tasks::BlockingPolicy;
    use goodfetch_engine::transport::{self, Network};
    use goodfetch_engine::{Channel, Dependencies, Engine, Identity};
    use goodfetch_fetch_tier::FetchTiers;
    use goodfetch_memory_site::{MemorySite, Page};
    use goodfetch_page::page_value::HandlerPages as _;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use tokio::sync::Notify;

    let env = TestEnv::new();
    let config_folder = env.home().join("1");
    std::fs::create_dir_all(&config_folder).unwrap();
    std::fs::write(
        config_folder.join("configuration.toml"),
        "version = \"0.1\"\n\n[settings.proxy.providers.list]\nservers = [{ server = \"http://127.0.0.1:1\", kind = \"datacenter\" }, { server = \"http://127.0.0.1:2\", kind = \"isp\" }]\n",
    )
    .unwrap();
    let replacement_started = Arc::new(Notify::new());
    let replacement_release = Arc::new(Notify::new());
    let pages = Arc::new(replacement_session_wait::GatedPages {
        opened: Mutex::new(BTreeSet::new()),
        pages: Mutex::new(0),
        replacement_started: Arc::clone(&replacement_started),
        replacement_release: Arc::clone(&replacement_release),
    });
    let tiers: FetchTiers =
        MemorySite::new(|_| Page::html("<html><body><h1>Ok</h1></body></html>")).tiers();
    tiers.opened(pages);
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("1.4.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = goodfetch_foxhound::composition_with(tiers);
    let engine = Engine::new(identity, &composition).unwrap();

    let observed_group = goodfetch_test_support::runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let deps = Dependencies {
            environment: BTreeMap::new(),
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: Home::new(env.home().to_owned()),
            clock: Clock::paused(env.start_time()),
            entropy: Entropy::seeded(env.seed()),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
        };
        let (served, group) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            replacement_session_wait::drive_client(
                dialer,
                replacement_started,
                replacement_release
            ),
        );
        served.unwrap();
        group
    });

    assert_eq!(
        observed_group,
        json!({
            "reason": "session",
            "count": 1,
            "domains": [{ "domain": "shop.test" }],
        })
    );
}
