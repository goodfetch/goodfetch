//! End-to-end Wall allowance integration tests (ADR 0052; ticket #757) against
//! pinned real Chrome for Testing on the local Proving ground:
//! - reads past a real paywall (`clean-up.test/paywall-short`) on
//!   `wall.domains`, unlocks its overlay in real Chromium, and records
//!   Provenance + Audit log;
//! - refetches once per page on `wall.refetch_domains` via
//!   `Storage.clearDataForOrigin` + `Page.reload(ignoreCache: true)`;
//! - when the uncached refetch returns `403`, records the stop through
//!   `RunIndex::record_refetch_stop` so `needs_you.list` shows
//!   `wall_refetch_stopped`.
#![expect(
    clippy::disallowed_methods,
    reason = "real Chrome for Testing runs in real time against the local Proving ground (ADR 0060)"
)]
#![expect(
    clippy::unwrap_used,
    reason = "test code, where STYLE.md allows unwrap"
)]
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::too_many_lines,
    reason = "integration test drives wall allowance + uncached refetch end to end on real Chrome"
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::transport::{self, ConnectionReader, ConnectionWriter, Network};
use goodfetch_engine::{Channel, Composition, Engine, Identity};
use goodfetch_page::Launcher;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{HELLO, ProductVersion, Surface};
use goodfetch_protocol::home::RUN_TRACE_CDP_COMMANDS;
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_client::{Hello, HomeLayout};
use goodfetch_test_support::{ProvingGround, TestEnv, browser_cache};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use crate::handler_page::{NoBlocks, dependencies, pins, proving_ground_settings};

const RUN: &str = "wall-allowance";
const CLEAN_UP_HOST: &str = "clean-up.test";

struct RpcClient {
    lines: tokio::io::Lines<BufReader<ConnectionReader>>,
    writer: ConnectionWriter,
    next_id: u64,
    ahead: BTreeMap<u64, Value>,
}

impl RpcClient {
    async fn connect(dialer: &transport::InMemoryDialer) -> Self {
        let (reader, writer) = dialer
            .connect()
            .await
            .expect("invariant: the engine listens")
            .split();
        let mut client = Self {
            lines: BufReader::new(reader).lines(),
            writer,
            next_id: 0,
            ahead: BTreeMap::new(),
        };
        client
            .call(
                HELLO,
                &Hello::needing(Product::Collie)
                    .surface(Surface::Cli)
                    .params(),
            )
            .await;
        client
    }

    async fn write(&mut self, message: &Value) {
        let mut line = message.to_string();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await.unwrap();
        self.writer.flush().await.unwrap();
    }

    async fn start(&mut self, method: &str, params: &Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.write(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await;
        id
    }

    async fn wait_for_reply(&mut self, id: u64) -> Value {
        if let Some(reply) = self.ahead.remove(&id) {
            return reply;
        }
        loop {
            let text = self.lines.next_line().await.unwrap().expect("reply line");
            let parsed: Value = serde_json::from_str(&text).unwrap();
            let Some(got) = parsed.get("id").and_then(Value::as_u64) else {
                continue;
            };
            if parsed.get("method").is_some() {
                continue;
            }
            if got == id {
                return parsed;
            }
            self.ahead.insert(got, parsed);
        }
    }

    async fn call(&mut self, method: &str, params: &Value) -> Value {
        let id = self.start(method, params).await;
        let reply = self.wait_for_reply(id).await;
        assert!(reply.get("result").is_some(), "`{method}` failed: {reply}");
        reply["result"].clone()
    }

    async fn close(mut self) {
        let _ = self.writer.shutdown().await;
    }
}

fn cdp_commands(home: &Path) -> Vec<String> {
    let path = HomeLayout::of(home).run_trace(RUN, RUN_TRACE_CDP_COMMANDS);
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|line| line["method"].as_str().map(str::to_owned))
        .collect()
}

/// Covers: story:5-102, setting:wall.domains, setting:wall.refetch_domains, operation:needs_you.list
#[test]
fn wall_allowance_reads_past_refetches_uncached_and_records_refetch_stop_in_needs_you() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 757).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let major = env.home().join("0.0");
    std::fs::create_dir_all(&major).unwrap();
    std::fs::write(
        major.join("configuration.toml"),
        format!(
            "version = \"0.1\"\n\n[settings]\nwall.domains = [\"{CLEAN_UP_HOST}\"]\nwall.refetch_domains = [\"{CLEAN_UP_HOST}\"]\n"
        ),
    )
    .unwrap();

    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_page::contribution_with(
            (pins(), Launcher::Executable),
            RecordingGate::new(),
            Arc::new(NoBlocks),
        ));
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let eng = Engine::new(identity, &composition)
        .unwrap()
        .with_metrics(Metrics::none())
        .with_governor(goodfetch_engine::governor::System::os());

    let mut base = Map::new();
    base.insert("browser".to_owned(), json!({ "cdp_command_log": true }));
    let settings = proving_ground_settings(&proving_ground, base);
    let paywall_url = proving_ground.url(CLEAN_UP_HOST, "/paywall-short");

    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");
    rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RpcClient::connect(&dialer).await;
            client
                .call("run.start", &json!({ "run_id": RUN, "settings": settings }))
                .await;
            let session = client
                .call("run.new_session", &json!({ "run_id": RUN }))
                .await;
            let session_id = session["session_id"].as_str().unwrap().to_owned();
            let page = client
                .call("session.new_page", &json!({ "session_id": session_id }))
                .await;
            let page_id = page["page_id"].as_str().unwrap().to_owned();

            // Let the initial navigation fetch the real Proving ground paywall
            // page (`clean-up.test/paywall-short`), then return `403` on the
            // uncached refetch reload so `RunIndex::record_refetch_stop` fires.
            let _route_id = client
                .start(
                    "page.route",
                    &json!({
                        "page_id": page_id,
                        "url": { "kind": "glob", "pattern": "**/paywall-short" }
                    }),
                )
                .await;

            let goto_id = client
                .start(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": paywall_url }),
                )
                .await;

            let mut seen_requests = 0usize;
            let mut pending_route_reply: Option<(u64, Value)> = None;
            let goto = loop {
                let text = client
                    .lines
                    .next_line()
                    .await
                    .unwrap()
                    .expect("engine line");
                let parsed: Value = serde_json::from_str(&text).unwrap();
                if parsed.get("method").and_then(Value::as_str) == Some("route.handle") {
                    seen_requests += 1;
                    let req_id = parsed["id"].clone();
                    let route_id = parsed["params"]["route_id"].clone();
                    let call_id = if seen_requests == 1 {
                        client
                            .start("route.continue", &json!({ "route_id": route_id }))
                            .await
                    } else {
                        client
                            .start(
                                "route.fulfill",
                                &json!({
                                    "route_id": route_id,
                                    "status": 403,
                                    "content_type": "text/html",
                                    "body": "PGh0bWw+PGJvZHk+Rm9yYmlkZGVuPC9ib2R5PjwvaHRtbD4="
                                }),
                            )
                            .await
                    };
                    pending_route_reply = Some((call_id, req_id));
                } else if parsed.get("method").is_none() {
                    let got = parsed.get("id").and_then(Value::as_u64);
                    if let Some((call_id, req_id)) = pending_route_reply.as_ref()
                        && got == Some(*call_id)
                    {
                        assert!(parsed.get("result").is_some(), "route action failed: {parsed}");
                        let req_id = req_id.clone();
                        pending_route_reply = None;
                        client
                            .write(&json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }))
                            .await;
                    } else if got == Some(goto_id) {
                        break parsed;
                    }
                }
            };
            assert!(goto.get("result").is_some(), "goto failed: {goto}");
            assert_eq!(
                seen_requests, 2,
                "expected initial navigation plus one uncached reload refetch"
            );

            let methods = cdp_commands(env.home());
            assert!(
                methods.iter().any(|m| m == "Storage.clearDataForOrigin"),
                "expected Storage.clearDataForOrigin in CDP log: {methods:?}"
            );
            assert!(
                methods.iter().any(|m| m == "Page.reload"),
                "expected Page.reload in CDP log: {methods:?}"
            );

            // Wait for the governor's storage sample to refresh `needs_you.list`
            // with `wall_refetch_stopped` for `clean-up.test`.
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut found = false;
            let mut last_needs_you = Value::Null;
            while Instant::now() < deadline {
                let needs_you = client.call("needs_you.list", &json!({})).await;
                if needs_you["items"].as_array().is_some_and(|items| {
                    items.iter().any(|item| {
                        item["kind"] == json!("wall_refetch_stopped")
                            && item["details"]["domain"] == json!(CLEAN_UP_HOST)
                    })
                }) {
                    found = true;
                    break;
                }
                last_needs_you = needs_you;
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            assert!(
                found,
                "expected wall_refetch_stopped for {CLEAN_UP_HOST} in needs_you.list: {last_needs_you}"
            );

            client
                .call("session.close", &json!({ "session_id": session_id }))
                .await;
            client.call("run.finish", &json!({ "run_id": RUN })).await;
            client.close().await;
            drop(dialer);
        };

        let deps = dependencies(env.home(), &cache, Clock::system());
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        ended.unwrap();
    });
}
