//! Regression test for `rejudge_after_recovery`'s `allow_current_page` branch
//! (#3239): when `session.on_login` navigates the page directly to the target
//! URL and the recovered document has an in-flight consent prompt, the
//! composed detection read runs with `check_consent: true` and marks
//! `consent_walls().detected()` so `settle_navigation` waits for the consent
//! runner's verdict.
#![expect(
    clippy::disallowed_types,
    reason = "integration test observer records CDP commands across tasks (ADR 0060)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "integration test uses a short delay to prove settle_navigation waits for an in-flight consent verdict"
)]
#![expect(
    clippy::unwrap_used,
    reason = "test code, where STYLE.md allows unwrap"
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::transport::{self, ConnectionReader, ConnectionWriter};
use goodfetch_page::{Launcher, ScriptedBrowsers};
use goodfetch_test_support::runtime;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::mpsc;

use crate::session_counts::session::{Page, RUN, Wire, answered, dependencies, engine};

const TOKEN: &str = "b2-launch-token";
const TARGET_URL: &str = "https://app.test/target";
const LOGIN_URL: &str = "https://app.test/login";
const CONSENT_BINDING: &str = "__goodfetch_consent__";

#[derive(Clone, Default)]
struct Observed {
    logged_in: Arc<AtomicBool>,
    check_consent_flags: Arc<std::sync::Mutex<Vec<bool>>>,
    consent_started: Arc<AtomicBool>,
    delayed_sent: Arc<AtomicUsize>,
}

fn answer_page_check(
    command: &Value,
    observed: &Observed,
    consent_context_id: &Value,
) -> (Value, Option<(Value, Value)>) {
    let arg = command["params"]["arguments"]
        .as_array()
        .and_then(|args| args.first())
        .and_then(|first| first.get("value"))
        .cloned()
        .unwrap_or(Value::Null);
    let check_consent = arg["check_consent"].as_bool().unwrap_or(false);
    observed
        .check_consent_flags
        .lock()
        .unwrap()
        .push(check_consent);
    let recovered = observed.logged_in.load(Ordering::SeqCst);
    let mut delayed_wall = None;
    let consent = if recovered && check_consent {
        if let Some(session) = command.get("sessionId") {
            delayed_wall = Some((session.clone(), consent_context_id.clone()));
        }
        "detecting"
    } else {
        "none"
    };
    let answer = json!({
        "result": {
            "result": {
                "type": "object",
                "value": {
                    "markers": [],
                    "found": [],
                    "password": false,
                    "robots": [],
                    "consent": consent,
                    "encoding": "UTF-8",
                }
            }
        }
    });
    (answer, delayed_wall)
}

fn spawn_delayed_wall(tx: mpsc::UnboundedSender<String>, session: Value, context: Value) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        let reports = [
            json!({ "kind": "detected" }),
            json!({ "kind": "wall", "id": 1, "reason": "covers" }),
            json!({ "kind": "outcome", "url": TARGET_URL, "action": "wall", "rule": "scripted", "reason": "covers" }),
            json!({ "kind": "settled" }),
        ];
        for report in reports {
            let event = json!({
                "method": "Runtime.bindingCalled",
                "sessionId": session,
                "params": {
                    "name": CONSENT_BINDING,
                    "payload": report.to_string(),
                    "executionContextId": context,
                },
            });
            if tx.send(event.to_string()).is_err() {
                break;
            }
        }
    });
}

fn answer_command(
    method: &str,
    command: &Value,
    page: &mut Page,
    observed: &Observed,
    consent_context_id: &mut Value,
) -> (Value, Vec<Value>, Option<(Value, Value)>) {
    let mut extra_events = Vec::new();
    let mut send_delayed_wall = None;
    let mut answer = if method == "Page.getFrameTree" {
        match answered(method, &command["params"], page) {
            Ok((mut result, events)) => {
                extra_events = events;
                if observed.logged_in.load(Ordering::SeqCst) {
                    result["frameTree"]["frame"]["url"] = json!(TARGET_URL);
                }
                json!({ "result": result })
            }
            Err(error) => json!({ "error": error }),
        }
    } else if method == "Runtime.callFunctionOn" {
        let decl = command["params"]["functionDeclaration"]
            .as_str()
            .unwrap_or_default();
        if decl.starts_with("function start(")
            && let Some(ctx) = command["params"].get("executionContextId")
        {
            observed.consent_started.store(true, Ordering::SeqCst);
            *consent_context_id = ctx.clone();
        }
        if decl.contains("function pageCheck(") {
            let (ans, wall) = answer_page_check(command, observed, consent_context_id);
            send_delayed_wall = wall;
            ans
        } else {
            match answered(method, &command["params"], page) {
                Ok((result, events)) => {
                    extra_events = events;
                    json!({ "result": result })
                }
                Err(error) => json!({ "error": error }),
            }
        }
    } else {
        match answered(method, &command["params"], page) {
            Ok((result, events)) => {
                extra_events = events;
                json!({ "result": result })
            }
            Err(error) => json!({ "error": error }),
        }
    };
    answer["id"] = command["id"].clone();
    if let Some(session) = command.get("sessionId") {
        answer["sessionId"] = session.clone();
    }
    (answer, extra_events, send_delayed_wall)
}

async fn scripted_browser(mut started: ScriptedBrowsers, observed: Observed) {
    let Some(pipe) = started.next().await else {
        return;
    };
    let mut wire = Wire::pipe(pipe);
    let (delayed_tx, mut delayed_rx) = mpsc::unbounded_channel::<String>();
    let mut page = Page::blank();
    let mut consent_context_id: Value = json!(1);
    loop {
        let text = tokio::select! {
            incoming = wire.next() => match incoming {
                Some(text) => text,
                None => return,
            },
            Some(delayed) = delayed_rx.recv() => {
                if !wire.send(delayed).await {
                    return;
                }
                observed.delayed_sent.fetch_add(1, Ordering::SeqCst);
                continue;
            }
        };
        let command: Value = serde_json::from_str(&text).expect("a command is JSON");
        let method = command["method"].as_str().expect("it names its method");
        let (answer, extra_events, send_delayed_wall) = answer_command(
            method,
            &command,
            &mut page,
            &observed,
            &mut consent_context_id,
        );
        if !wire.send(answer.to_string()).await || method == "Browser.close" {
            return;
        }
        for mut event in extra_events {
            if let Some(session) = command.get("sessionId") {
                event["sessionId"] = session.clone();
            }
            if !wire.send(event.to_string()).await {
                return;
            }
        }
        if method == "Page.navigate"
            && let Some(session) = command.get("sessionId")
        {
            let loader_id = answer["result"]["loaderId"]
                .as_str()
                .unwrap_or("recovery-loader-1");
            let frame_id = answer["result"]["frameId"]
                .as_str()
                .unwrap_or("recovery-frame-1");
            for event in navigation_events(session, frame_id, loader_id, LOGIN_URL) {
                if !wire.send(event.to_string()).await {
                    return;
                }
            }
        }
        if let Some((session, context)) = send_delayed_wall {
            spawn_delayed_wall(delayed_tx.clone(), session, context);
        }
    }
}

fn navigation_events(session: &Value, frame_id: &str, loader_id: &str, url: &str) -> [Value; 4] {
    [
        json!({
            "method": "Network.requestWillBeSent",
            "sessionId": session,
            "params": {
                "requestId": loader_id,
                "loaderId": loader_id,
                "documentURL": url,
                "request": {
                    "url": url,
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "VeryHigh",
                    "referrerPolicy": "strict-origin-when-cross-origin"
                },
                "timestamp": 0.9,
                "wallTime": 0.9,
                "initiator": { "type": "other" },
                "redirectHasExtraInfo": false,
                "type": "Document",
                "frameId": frame_id
            }
        }),
        json!({
            "method": "Network.responseReceived",
            "sessionId": session,
            "params": {
                "requestId": loader_id,
                "loaderId": loader_id,
                "timestamp": 1.0,
                "type": "Document",
                "hasExtraInfo": false,
                "frameId": frame_id,
                "response": {
                    "url": url,
                    "status": 200,
                    "statusText": "OK",
                    "headers": { "content-type": "text/html" },
                    "mimeType": "text/html",
                    "charset": "utf-8",
                    "connectionReused": false,
                    "connectionId": 1,
                    "encodedDataLength": 128,
                    "securityState": "secure"
                }
            }
        }),
        json!({
            "method": "Page.frameNavigated",
            "sessionId": session,
            "params": {
                "frame": {
                    "id": frame_id,
                    "loaderId": loader_id,
                    "url": url,
                    "domainAndRegistry": "app.test",
                    "securityOrigin": "https://app.test",
                    "mimeType": "text/html",
                    "secureContextType": "Secure",
                    "crossOriginIsolatedContextType": "NotIsolated",
                    "gatedAPIFeatures": []
                },
                "type": "Navigation"
            }
        }),
        json!({
            "method": "Page.lifecycleEvent",
            "sessionId": session,
            "params": {
                "frameId": frame_id,
                "loaderId": loader_id,
                "name": "load",
                "timestamp": 1.1
            }
        }),
    ]
}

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
                "hello",
                &json!({
                    "protocol_version": "0.1",
                    "surface": "cli",
                    "needs": "collie",
                    "product_version": "0.0.0",
                    "token": TOKEN,
                }),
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

    async fn wait_for_reply(&mut self, id: u64, logged_in: Option<&Arc<AtomicBool>>) -> Value {
        if let Some(reply) = self.ahead.remove(&id) {
            return reply;
        }
        loop {
            let text = self.lines.next_line().await.unwrap().expect("reply line");
            let parsed: Value = serde_json::from_str(&text).unwrap();
            if parsed.get("method").and_then(Value::as_str)
                == Some(goodfetch_protocol::page::recovery::SESSION_LOGIN_HANDLE.name)
            {
                if let Some(flag) = logged_in {
                    flag.store(true, Ordering::SeqCst);
                }
                let req_id = parsed["id"].clone();
                self.write(&json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {},
                }))
                .await;
                continue;
            }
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
        let reply = self.wait_for_reply(id, None).await;
        assert!(reply.get("result").is_some(), "`{method}` failed: {reply}");
        reply["result"].clone()
    }

    async fn close(mut self) {
        let _ = self.writer.shutdown().await;
    }
}

#[test]
fn login_recovery_landing_on_target_checks_consent_and_waits_for_verdict() {
    let home = tempfile::tempdir().unwrap();
    let observed = Observed::default();
    let (launcher, started) = Launcher::scripted(Some(std::process::id()));
    let metrics = Metrics::default();
    let eng = engine(metrics, launcher);
    let (network, dialer) = transport::in_memory();
    let deps = dependencies(home.path());

    runtime().block_on(async {
        let browser = scripted_browser(started, observed.clone());
        let client_fut = async {
            let mut client = RpcClient::connect(&dialer).await;
            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": RUN,
                        "settings": {
                            "consent": { "on_wall": "report" },
                            "session": {
                                "page_check": {
                                    "login_page": { "kind": "glob", "pattern": "**/login" },
                                },
                                "recovery": { "human_pause": false },
                            },
                        },
                    }),
                )
                .await;
            let session = client
                .call("run.new_session", &json!({ "run_id": RUN }))
                .await;
            let session_id = session["session_id"].as_str().unwrap().to_owned();
            // Register the scripted login handler (remains open until session closes).
            let _on_login_id = client
                .start("session.on_login", &json!({ "session_id": session_id }))
                .await;
            let opened = client
                .call("session.new_page", &json!({ "session_id": session_id }))
                .await;
            let page_id = opened["page_id"].as_str().unwrap().to_owned();

            let goto_id = client
                .start(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": TARGET_URL }),
                )
                .await;
            let reply = client.wait_for_reply(goto_id, Some(&observed.logged_in)).await;

            assert_eq!(
                reply["error"]["data"]["code"],
                json!("blocked"),
                "expected consent_required block after login recovery landed on target: {reply} (consent_started={}, delayed_sent={}, flags={:?})",
                observed.consent_started.load(Ordering::SeqCst),
                observed.delayed_sent.load(Ordering::SeqCst),
                observed.check_consent_flags.lock().unwrap(),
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

        let engine_fut = eng.run_attached(
            goodfetch_engine::transport::Network::InMemory(network),
            deps,
        );
        let ran = async { tokio::join!(engine_fut, client_fut) };
        tokio::pin!(ran);
        let (engine_res, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                res = &mut ran => res,
                () = browser => ran.await,
            }
        })
        .await
        .expect("recovery_consent test must complete within 10s");
        engine_res.expect("engine stopped cleanly");
    });

    let flags = observed.check_consent_flags.lock().unwrap();
    assert!(
        flags.len() >= 2,
        "expected at least 2 composed reads (initial + recovered), got {flags:?}"
    );
    assert!(
        *flags.last().unwrap(),
        "recovered document on allow_current_page branch must pass check_consent: true: {flags:?}"
    );
}
