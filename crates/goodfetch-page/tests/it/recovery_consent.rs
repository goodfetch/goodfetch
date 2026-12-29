//! Regression test for `rejudge_after_recovery`'s `allow_current_page` branch
//! (#3239) against pinned real Chrome for Testing and the local Proving ground:
//! when `session.on_login` navigates the page directly to the target URL and
//! the recovered document has a real consent wall (`consent.test/wall`), the
//! composed detection read runs with `check_consent: true` and marks
//! `consent_walls().detected()` so `settle_navigation` waits for the real
//! autoconsent runner's verdict.

use std::sync::Arc;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::transport::{self, ConnectionReader, ConnectionWriter, Network};
use goodfetch_engine::{Channel, Composition, Engine, Identity};
use goodfetch_page::Launcher;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{HELLO, ProductVersion, Surface};
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_client::Hello;
use goodfetch_test_support::{ProvingGround, TestEnv, browser_cache};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use crate::handler_page::{NoBlocks, dependencies, pins, proving_ground_settings};

const RUN: &str = "recovery-consent";

struct RpcClient {
    lines: tokio::io::Lines<BufReader<ConnectionReader>>,
    writer: ConnectionWriter,
    next_id: u64,
    ahead: std::collections::BTreeMap<u64, Value>,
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
            ahead: std::collections::BTreeMap::new(),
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
            if parsed.get("method").is_some() {
                continue;
            }
            let Some(got) = parsed.get("id").and_then(Value::as_u64) else {
                continue;
            };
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

#[test]
fn login_recovery_landing_on_target_checks_consent_and_waits_for_verdict() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 3239).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let gate = RecordingGate::new();
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_page::contribution_with(
            (pins(), Launcher::Executable),
            gate,
            Arc::new(NoBlocks),
        ));
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let eng = Engine::new(identity, &composition)
        .unwrap()
        .with_metrics(Metrics::none());

    let mut base_settings = Map::new();
    base_settings.insert("consent".to_owned(), json!({ "on_wall": "report" }));
    base_settings.insert(
        "session".to_owned(),
        json!({
            "page_check": {
                "login_page": { "kind": "glob", "pattern": "**/login" },
            },
            "recovery": { "human_pause": false },
        }),
    );
    let settings = proving_ground_settings(&proving_ground, base_settings);
    let target_url = proving_ground.url("consent.test", "/wall");
    let login_url = proving_ground.url("2.navigation.test", "/login");

    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");
    runtime.block_on(async {
        let (network, dialer) = transport::in_memory();
        let deps = dependencies(env.home(), &cache, Clock::system());

        let client_fut = async {
            let mut client = RpcClient::connect(&dialer).await;
            client
                .call("run.start", &json!({ "run_id": RUN, "settings": settings }))
                .await;
            let session = client
                .call("run.new_session", &json!({ "run_id": RUN }))
                .await;
            let session_id = session["session_id"].as_str().unwrap().to_owned();
            let _on_login_id = client
                .start("session.on_login", &json!({ "session_id": session_id }))
                .await;
            let opened = client
                .call("session.new_page", &json!({ "session_id": session_id }))
                .await;
            let page_id = opened["page_id"].as_str().unwrap().to_owned();

            // Intercept the first request to `consent.test/wall` and redirect to
            // `/login`; let the second request (from `session.on_login`) reach
            // the real Proving ground consent wall.
            let _route_id = client
                .start(
                    "page.route",
                    &json!({
                        "page_id": page_id,
                        "url": { "kind": "glob", "pattern": "**/wall" }
                    }),
                )
                .await;

            let goto_id = client
                .start(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": target_url }),
                )
                .await;

            let mut redirects_served = 0usize;
            let mut login_invoked = false;
            let mut login_eval_id: Option<u64> = None;
            let mut login_click_id: Option<u64> = None;
            let mut pending_login_req_id: Option<Value> = None;
            let mut pending_route_reply: Option<(u64, Value)> = None;
            let reply = loop {
                let text = client
                    .lines
                    .next_line()
                    .await
                    .unwrap()
                    .expect("engine line");
                let parsed: Value = serde_json::from_str(&text).unwrap();
                match parsed.get("method").and_then(Value::as_str) {
                    Some("route.handle") => {
                        let req_id = parsed["id"].clone();
                        let route_id = parsed["params"]["route_id"].clone();
                        let call_id = if redirects_served == 0 {
                            redirects_served += 1;
                            client
                                .start(
                                    "route.fulfill",
                                    &json!({
                                        "route_id": route_id,
                                        "status": 302,
                                        "headers": { "location": login_url },
                                    }),
                                )
                                .await
                        } else {
                            client
                                .start("route.continue", &json!({ "route_id": route_id }))
                                .await
                        };
                        pending_route_reply = Some((call_id, req_id));
                    }
                    Some(m) if m == goodfetch_protocol::page::recovery::SESSION_LOGIN_HANDLE.name => {
                        login_invoked = true;
                        pending_login_req_id = Some(parsed["id"].clone());
                        // Simulate a real form submit / link click during `session.on_login`
                        // that lands on `target_url` without invoking `page.goto` or
                        // `page.wait_for_url` (which now runs full post-navigation consent
                        // settlement), so `rejudge_after_recovery` takes its
                        // `allow_current_page` branch and must judge the real consent wall on
                        // `consent.test/wall`.
                        let id = client
                            .start(
                                "page.evaluate",
                                &json!({
                                    "page_id": page_id,
                                    "function": "(url) => { const a = document.createElement('a'); a.id = 'post-login-continue'; a.href = url; a.textContent = 'Continue'; a.style.cssText = 'display:block;width:160px;height:40px'; document.body.prepend(a); }",
                                    "arg": target_url,
                                }),
                            )
                            .await;
                        login_eval_id = Some(id);
                    }
                    Some(_) => {}
                    None => {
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
                        } else if got == login_eval_id {
                            assert!(parsed.get("result").is_some(), "login link injection failed: {parsed}");
                            login_eval_id = None;
                            let id = client
                                .start(
                                    "locator.click",
                                    &json!({
                                        "locator": {
                                            "page_id": page_id,
                                            "selector": "#post-login-continue",
                                        },
                                    }),
                                )
                                .await;
                            login_click_id = Some(id);
                        } else if got == login_click_id {
                            assert!(parsed.get("result").is_some(), "login submit click failed: {parsed}");
                            login_click_id = None;
                            if let Some(req_id) = pending_login_req_id.take() {
                                client
                                    .write(&json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "result": {},
                                    }))
                                    .await;
                            }
                        } else if got == Some(goto_id) {
                            break parsed;
                        }
                    }
                }
            };

            assert!(login_invoked, "session.on_login must have fired");
            assert_eq!(
                reply["error"]["data"]["code"],
                json!("blocked"),
                "expected consent_required block after login recovery landed on real consent wall: {reply}"
            );
            assert_eq!(
                reply["error"]["data"]["cause"],
                json!("consent_required"),
                "expected consent_required cause: {reply}"
            );

            client
                .call("session.close", &json!({ "session_id": session_id }))
                .await;
            client.call("run.finish", &json!({ "run_id": RUN })).await;
            client.close().await;
            drop(dialer);
        };

        let (engine_res, ()) = tokio::join!(
            eng.run_attached(Network::InMemory(network), deps),
            client_fut
        );
        engine_res.expect("engine stopped cleanly");
    });
}
