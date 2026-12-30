//! Module tests for an Agent's own Human pause (`Pages::pause_for_agent`,
//! ADR 0100; ticket #967): answered, declined with a note, and timed out each
//! return `Ok(AgentPauseOutcome::...)` to the model as that action's outcome
//! and fail no call, while recording person answers in the Audit log and
//! leaving "Needs you" clean afterward.
#![expect(
    clippy::disallowed_methods,
    reason = "unit tests drive an in-process Engine on the paused Clock (ADR 0059)"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::politeness::PolitenessOptions;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::secrets::Keychain;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, ConnectionReader, ConnectionWriter, Network};
use goodfetch_engine::{Channel, Composition, Dependencies, Engine, Identity};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{Form, ProductVersion};
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::pause::{PagePauseParams, PauseResolvedBy};

use crate::pages::Pages;
use goodfetch_test_support::{CertifiedFakeCdp, CertifiedFakeCdpWs};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use super::AgentPauseOutcome;
use crate::blocks::NoBlocks;
use crate::cdp::launch::Launcher;
use crate::page_value::ProgramPages;
use crate::pages::build_contribution_and_pages;

const TOKEN: &str = "agent-pause-token";
const RUN: &str = "agent-pause-run";

fn live_runtime() -> tokio::runtime::Runtime {
    goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: test runtime starts")
}

struct Client {
    lines: tokio::io::Lines<BufReader<ConnectionReader>>,
    writer: ConnectionWriter,
    next_id: u64,
    ahead: BTreeMap<u64, Value>,
}

impl Client {
    async fn connect(dialer: &transport::InMemoryDialer, surface: &str) -> Self {
        let (reader, writer) = dialer.connect().await.unwrap().split();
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
                    "surface": surface,
                    "needs": "collie",
                    "product_version": "0.0.0",
                    "token": TOKEN,
                }),
            )
            .await;
        client
    }

    async fn start(&mut self, method: &str, params: &Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        let mut line = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        })
        .to_string();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await.unwrap();
        self.writer.flush().await.unwrap();
        id
    }

    async fn wait_for(&mut self, id: u64) -> Value {
        if let Some(msg) = self.ahead.remove(&id) {
            return msg;
        }
        loop {
            let raw = self.lines.next_line().await.unwrap().unwrap();
            let msg: Value = serde_json::from_str(&raw).unwrap();
            let Some(got) = msg.get("id").and_then(Value::as_u64) else {
                continue;
            };
            if got == id {
                return msg;
            }
            self.ahead.insert(got, msg);
        }
    }

    async fn call(&mut self, method: &str, params: &Value) -> Value {
        let id = self.start(method, params).await;
        self.wait_for(id).await
    }

    async fn close(mut self) {
        let _ = self.writer.shutdown().await;
    }
}

async fn wait_for_pause_id(client: &mut Client) -> String {
    loop {
        let listed = client
            .call("needs_you.list", &json!({ "kinds": ["human_pause"] }))
            .await;
        if let Some(id) = listed["result"]["items"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|item| item["id"].as_str())
        {
            return id.to_owned();
        }
        tokio::task::yield_now().await;
    }
}

async fn run_agent_pause_scenarios(
    pages: &Pages,
    client: &mut Client,
    page_id: &PageId,
    clock: Clock,
) {
    let agent_done = tokio::join!(
        pages.pause_for_agent(
            PagePauseParams {
                page_id: page_id.clone(),
                reason: Some("solve MFA".to_owned()),
                until: None,
                timeout: None,
            },
            Form::Catalog,
        ),
        async {
            let pause_id = wait_for_pause_id(client).await;
            let ack = client
                .call(
                    "human_pause.answer",
                    &json!({ "pause": pause_id, "answer": "done" }),
                )
                .await;
            assert_eq!(ack["result"]["accepted"], json!(true), "{ack}");
        }
    )
    .0
    .expect("answered agent pause must not fail");
    assert!(matches!(
        agent_done,
        AgentPauseOutcome::Answered {
            resolved_by: PauseResolvedBy::Person,
            person: Some(_),
            ..
        }
    ));

    let agent_declined = tokio::join!(
        pages.pause_for_agent(
            PagePauseParams {
                page_id: page_id.clone(),
                reason: Some("confirm step".to_owned()),
                until: None,
                timeout: None,
            },
            Form::Catalog,
        ),
        async {
            let pause_id = wait_for_pause_id(client).await;
            let ack = client
                .call(
                    "human_pause.answer",
                    &json!({
                        "pause": pause_id,
                        "answer": "decline",
                        "note": "skip this action",
                    }),
                )
                .await;
            assert_eq!(ack["result"]["accepted"], json!(true), "{ack}");
        }
    )
    .0
    .expect("declined agent pause must return outcome, not Err");
    assert!(matches!(
        agent_declined,
        AgentPauseOutcome::Declined {
            person: Some(_),
            note: Some(ref note),
            ..
        } if note == "skip this action"
    ));

    let agent_timeout = tokio::join!(
        pages.pause_for_agent(
            PagePauseParams {
                page_id: page_id.clone(),
                reason: Some("wait briefly".to_owned()),
                until: None,
                timeout: Some(Some(50)),
            },
            Form::Catalog,
        ),
        async {
            let _ = wait_for_pause_id(client).await;
            clock.sleep(Duration::from_millis(80)).await;
        }
    )
    .0
    .expect("timed-out agent pause must return outcome, not Err");
    assert!(matches!(agent_timeout, AgentPauseOutcome::TimedOut { .. }));
}

/// An Agent's own pause answered, declined with a note, and timed out each
/// return `Ok(AgentPauseOutcome::...)` without failing the call (ADR 0100).
///
/// Covers: story:12-34
#[test]
fn agent_human_pause_answered_declined_and_timed_out_return_as_outcomes() {
    let home = tempfile::tempdir().unwrap();
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("CertifiedFakeCdp WebSocket starts");
    live_runtime().block_on(async {
        let clock = Clock::system();
        let launcher = Launcher::cdp_endpoint(fake.url(), None);
        let (page_contrib, pages) =
            build_contribution_and_pages((Vec::new(), launcher), ProgramPages, Arc::new(NoBlocks));
        let identity = Identity {
            product: Product::Collie,
            product_version: ProductVersion::parse("0.0.0").unwrap(),
            channel: Channel::CratesIo,
        };
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(page_contrib);
        let engine = Engine::new(identity, &composition)
            .unwrap()
            .with_metrics(Metrics::none());
        let (network, dialer) = transport::in_memory();

        let driver = async {
            let mut client = Client::connect(&dialer, "cli").await;
            let started = client
                .call(
                    "run.start",
                    &json!({ "run_id": RUN, "settings": { "browser": { "headless": false } } }),
                )
                .await;
            assert!(started.get("result").is_some(), "{started}");
            let opened = client.call("run.new_page", &json!({ "run_id": RUN })).await;
            assert!(
                opened.get("result").is_some(),
                "run.new_page failed: {opened}"
            );
            let page_id = PageId(opened["result"]["page_id"].as_str().unwrap().to_owned());
            Box::pin(run_agent_pause_scenarios(
                &pages,
                &mut client,
                &page_id,
                clock,
            ))
            .await;
            let _ = client.call("run.finish", &json!({ "run_id": RUN })).await;
            client.close().await;
        };

        let mut env: BTreeMap<OsString, OsString> = BTreeMap::new();
        env.insert(OsString::from("USER"), OsString::from("tester"));
        let dependencies = Dependencies {
            environment: env,
            keychain: Keychain::absent(),
            home: Home::new(home.path().to_path_buf()),
            clock,
            entropy: Entropy::seeded(42),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: PolitenessOptions::default(),
        };
        let (ended, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            driver,
        );
        ended.expect("engine ended cleanly");
    });
    fake.shutdown();
}

/// R4 B2a + B2b regression tests using the real in-process `Pages` + `Engine`
/// + `CertifiedFakeCdpWs`:
/// - B2a: `pause_consent_wall` (`consent_domain.is_some()`) skips pool
///   persistence in `finish_pause_state` and `judge_after_pause`;
///   `consent_verdict` persists pool state only after
///   `record_consent_pause_outcome`, so unapproved consent cookies are stripped
///   and `EndedUnknown` withholds pool persistence completely, while approved
///   consent domains persist cleanly.
/// - B2b: `judge_unjudged` persists pool Session state after `consent_verdict`
///   and `commit_cached_navigation()` in both its `Challenge` and `Recoverable`
///   arms.
mod pool_r4_b2 {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::metrics::Metrics;
    use goodfetch_engine::politeness::PolitenessOptions;
    use goodfetch_engine::run_key::Sealed;
    use goodfetch_engine::run_state::{RunStateOptions, SecretColumn};
    use goodfetch_engine::secrets::Keychain;
    use goodfetch_engine::tasks::BlockingPolicy;
    use goodfetch_engine::transport::{self, Network};
    use goodfetch_engine::{
        CallContext, CallError, Channel, Composition, Contribution, Dependencies, Engine, Handler,
        Identity,
    };
    use goodfetch_protocol::block::BlockCause;
    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
    };
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::page::{PageResponse, SessionId};
    use goodfetch_protocol::run::RunId;
    use goodfetch_protocol::settings::session_source::SessionSource;
    use goodfetch_test_support::{
        CdpPipeAction, CertifiedFakeCdp, CertifiedFakeCdpWs, RecordedCdpCommand,
    };
    use serde_json::{Value, json};

    use super::{Client, live_runtime};
    use crate::blocks::{Block, BlockClassifier, NoBlocks, Party};
    use crate::cdp::launch::Launcher;
    use crate::page_value::{HeldPlace, PageOpening, PooledSession, ProgramPages};
    use crate::pages::{ConsentDeadline, ConsentObserved, build_contribution_and_pages};
    use crate::sessions::OpenPage;
    use crate::sync::Mutex;

    const POOL_SESSION_STATE_COL: SecretColumn = SecretColumn {
        table: "pool_session_state",
        column: "state",
    };
    const SESSION_STATE_COL: SecretColumn = SecretColumn {
        table: "page_sessions",
        column: "state",
    };

    const TEST_B2_OP: Operation = Operation {
        name: "test.b2_pool_op",
        description: "In-process test driver for R4 B2a/B2b pool persistence.",
        class: OperationClass::Effect,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
    };

    #[derive(Default)]
    struct FakeB2State {
        cookies: Vec<Value>,
        fail_next_get_cookies: usize,
        session_url: BTreeMap<String, String>,
        session_loader: BTreeMap<String, String>,
        emit_consent_wall_on_start: bool,
        challenge_cleared: bool,
        next_loader_seq: u64,
    }

    impl FakeB2State {
        fn push_cookie(&mut self, name: &str, value: &str, domain: &str) {
            self.cookies
                .retain(|c| !(c["name"] == name && c["domain"] == domain));
            self.cookies.push(json!({
                "name": name,
                "value": value,
                "domain": domain,
                "path": "/",
                "expires": -1.0,
                "size": name.len() + value.len(),
                "httpOnly": false,
                "secure": true,
                "session": true,
                "priority": "Medium",
                "sourceScheme": "Secure",
                "sourcePort": 443,
            }));
        }
    }

    fn nav_messages(
        session_id: Option<&str>,
        frame_id: &str,
        loader_id: &str,
        requested_url: &str,
        final_url: &str,
        status: u16,
    ) -> Vec<Value> {
        let origin = url::Url::parse(final_url).ok().map_or_else(
            || "null".to_owned(),
            |parsed| parsed.origin().ascii_serialization(),
        );
        let host = url::Url::parse(final_url)
            .ok()
            .and_then(|parsed| parsed.host_str().map(str::to_owned))
            .unwrap_or_default();
        let mut msgs = Vec::new();
        if requested_url == final_url {
            msgs.push(json!({
                "method": "Network.requestWillBeSent",
                "sessionId": session_id,
                "params": {
                    "requestId": loader_id,
                    "loaderId": loader_id,
                    "documentURL": final_url,
                    "request": {
                        "url": final_url,
                        "method": "GET",
                        "headers": {},
                        "initialPriority": "VeryHigh",
                        "referrerPolicy": "strict-origin-when-cross-origin",
                    },
                    "timestamp": 1.0,
                    "wallTime": 1.0,
                    "initiator": { "type": "other" },
                    "redirectHasExtraInfo": false,
                    "type": "Document",
                    "frameId": frame_id,
                }
            }));
        } else {
            msgs.push(json!({
                "method": "Network.requestWillBeSent",
                "sessionId": session_id,
                "params": {
                    "requestId": loader_id,
                    "loaderId": loader_id,
                    "documentURL": requested_url,
                    "request": {
                        "url": requested_url,
                        "method": "GET",
                        "headers": {},
                        "initialPriority": "VeryHigh",
                        "referrerPolicy": "strict-origin-when-cross-origin",
                    },
                    "timestamp": 1.0,
                    "wallTime": 1.0,
                    "initiator": { "type": "other" },
                    "redirectHasExtraInfo": false,
                    "type": "Document",
                    "frameId": frame_id,
                }
            }));
            msgs.push(json!({
                "method": "Network.requestWillBeSent",
                "sessionId": session_id,
                "params": {
                    "requestId": loader_id,
                    "loaderId": loader_id,
                    "documentURL": final_url,
                    "request": {
                        "url": final_url,
                        "method": "GET",
                        "headers": {},
                        "initialPriority": "VeryHigh",
                        "referrerPolicy": "strict-origin-when-cross-origin",
                    },
                    "timestamp": 1.05,
                    "wallTime": 1.05,
                    "initiator": { "type": "other" },
                    "redirectHasExtraInfo": false,
                    "redirectResponse": {
                        "url": requested_url,
                        "status": 302,
                        "statusText": "Found",
                        "headers": { "location": final_url },
                        "mimeType": "text/html",
                        "connectionReused": false,
                        "connectionId": 1.0,
                        "encodedDataLength": 0.0,
                        "securityState": "secure",
                    },
                    "type": "Document",
                    "frameId": frame_id,
                }
            }));
        }
        msgs.push(json!({
            "method": "Network.responseReceived",
            "sessionId": session_id,
            "params": {
                "requestId": loader_id,
                "loaderId": loader_id,
                "timestamp": 1.1,
                "type": "Document",
                "response": {
                    "url": final_url,
                    "status": status,
                    "statusText": if status == 200 { "OK" } else { "Forbidden" },
                    "headers": {},
                    "mimeType": "text/html",
                    "charset": "utf-8",
                    "connectionReused": false,
                    "connectionId": 1.0,
                    "encodedDataLength": 32.0,
                    "securityState": "secure",
                },
                "hasExtraInfo": false,
                "frameId": frame_id,
            }
        }));
        msgs.push(json!({
            "method": "Network.loadingFinished",
            "sessionId": session_id,
            "params": {
                "requestId": loader_id,
                "timestamp": 1.15,
                "encodedDataLength": 32.0,
            }
        }));
        msgs.push(json!({
            "method": "Page.frameNavigated",
            "sessionId": session_id,
            "params": {
                "frame": {
                    "id": frame_id,
                    "loaderId": loader_id,
                    "url": final_url,
                    "domainAndRegistry": host,
                    "securityOrigin": origin,
                    "mimeType": "text/html",
                    "secureContextType": "Secure",
                    "crossOriginIsolatedContextType": "NotIsolated",
                    "gatedAPIFeatures": [],
                },
                "type": "Navigation",
            }
        }));
        msgs.push(json!({
            "method": "Page.domContentEventFired",
            "sessionId": session_id,
            "params": { "timestamp": 1.2 }
        }));
        msgs.push(json!({
            "method": "Page.lifecycleEvent",
            "sessionId": session_id,
            "params": {
                "frameId": frame_id,
                "loaderId": loader_id,
                "name": "DOMContentLoaded",
                "timestamp": 1.2,
            }
        }));
        msgs.push(json!({
            "method": "Page.loadEventFired",
            "sessionId": session_id,
            "params": { "timestamp": 1.25 }
        }));
        msgs.push(json!({
            "method": "Page.lifecycleEvent",
            "sessionId": session_id,
            "params": {
                "frameId": frame_id,
                "loaderId": loader_id,
                "name": "load",
                "timestamp": 1.25,
            }
        }));
        msgs
    }

    fn start_fake_b2_cdp(state: &Arc<Mutex<FakeB2State>>) -> CertifiedFakeCdpWs {
        let hook_state = Arc::clone(state);
        CertifiedFakeCdpWs::start_with_hook(
            CertifiedFakeCdp::new(),
            Box::new(
                move |cmd: &RecordedCdpCommand, fake: &mut CertifiedFakeCdp| {
                    let Some(id) = cmd.id else {
                        return CdpPipeAction::Forward;
                    };
                    let session_id = cmd.session_id.as_deref();
                    let frame_id = session_id
                        .and_then(|sid| fake.frame_id_for_session(sid))
                        .unwrap_or("frame-main")
                        .to_owned();
                    match cmd.method.as_str() {
                        "Page.navigate" => {
                            let raw_url = cmd
                                .params
                                .get("url")
                                .and_then(Value::as_str)
                                .unwrap_or("about:blank");
                            let mut st = hook_state.lock();
                            st.next_loader_seq += 1;
                            let loader = format!("loader-{}", st.next_loader_seq);
                            let (requested, final_url, status) =
                                if let Some(rest) = raw_url.strip_prefix("https://redir.local/") {
                                    (
                                        format!("https://site.test/{rest}"),
                                        "https://site.test/login".to_owned(),
                                        200,
                                    )
                                } else if raw_url.contains("/challenge") && st.challenge_cleared {
                                    st.push_cookie("cf_clearance", "cleared_ok", "site.test");
                                    (
                                        raw_url.to_owned(),
                                        "https://site.test/cleared".to_owned(),
                                        200,
                                    )
                                } else if raw_url.contains("/challenge") {
                                    (raw_url.to_owned(), raw_url.to_owned(), 403)
                                } else {
                                    (raw_url.to_owned(), raw_url.to_owned(), 200)
                                };
                            if let Some(sid) = session_id {
                                st.session_url.insert(sid.to_owned(), final_url.clone());
                                st.session_loader.insert(sid.to_owned(), loader.clone());
                            }
                            let mut messages = nav_messages(
                                session_id, &frame_id, &loader, &requested, &final_url, status,
                            );
                            messages.push(json!({
                                "id": id,
                                "sessionId": session_id,
                                "result": { "frameId": frame_id, "loaderId": loader }
                            }));
                            CdpPipeAction::Respond {
                                messages,
                                close_transport: false,
                            }
                        }
                        "Page.reload" => {
                            let mut st = hook_state.lock();
                            st.next_loader_seq += 1;
                            let loader = format!("loader-{}", st.next_loader_seq);
                            let cur = session_id
                                .and_then(|sid| st.session_url.get(sid).cloned())
                                .unwrap_or_else(|| "https://site.test/".to_owned());
                            let final_url = if cur.contains("/challenge") && st.challenge_cleared {
                                st.push_cookie("cf_clearance", "cleared_ok", "site.test");
                                "https://site.test/cleared".to_owned()
                            } else {
                                cur.clone()
                            };
                            if let Some(sid) = session_id {
                                st.session_url.insert(sid.to_owned(), final_url.clone());
                                st.session_loader.insert(sid.to_owned(), loader.clone());
                            }
                            let mut messages = nav_messages(
                                session_id, &frame_id, &loader, &cur, &final_url, 200,
                            );
                            messages.push(json!({
                                "id": id,
                                "sessionId": session_id,
                                "result": {}
                            }));
                            CdpPipeAction::Respond {
                                messages,
                                close_transport: false,
                            }
                        }
                        "Storage.setCookies" => {
                            if let Some(list) = cmd.params.get("cookies").and_then(Value::as_array)
                            {
                                let mut st = hook_state.lock();
                                for item in list {
                                    let name = item["name"].as_str().unwrap_or_default();
                                    let value = item["value"].as_str().unwrap_or_default();
                                    let domain = item["domain"].as_str().unwrap_or("site.test");
                                    st.push_cookie(name, value, domain);
                                }
                            }
                            CdpPipeAction::Respond {
                                messages: vec![json!({ "id": id, "result": {} })],
                                close_transport: false,
                            }
                        }
                        "Storage.getCookies" => {
                            let mut st = hook_state.lock();
                            if st.fail_next_get_cookies > 0 {
                                st.fail_next_get_cookies -= 1;
                                return CdpPipeAction::Respond {
                                    messages: vec![json!({
                                        "id": id,
                                        "error": { "code": -32000, "message": "simulated getCookies failure" }
                                    })],
                                    close_transport: false,
                                };
                            }
                            let cookies = st.cookies.clone();
                            CdpPipeAction::Respond {
                                messages: vec![json!({ "id": id, "result": { "cookies": cookies } })],
                                close_transport: false,
                            }
                        }
                        "Runtime.callFunctionOn" => {
                            let decl = cmd
                                .params
                                .get("functionDeclaration")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let st = hook_state.lock();
                            let url = session_id
                                .and_then(|sid| st.session_url.get(sid).cloned())
                                .unwrap_or_else(|| "https://unapproved.test/".to_owned());
                            let origin = url::Url::parse(&url).ok().map_or_else(
                                || "null".to_owned(),
                                |p| p.origin().ascii_serialization(),
                            );
                            if decl.contains("goodfetch.consent") && decl.contains(".start(") {
                                let emit_wall = st.emit_consent_wall_on_start;
                                let ctx_id = cmd
                                    .params
                                    .get("executionContextId")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(1);
                                drop(st);
                                let mut messages = vec![json!({
                                    "id": id,
                                    "sessionId": session_id,
                                    "result": { "result": { "type": "string", "value": "started" } }
                                })];
                                if emit_wall {
                                    messages.push(json!({
                                        "method": "Runtime.bindingCalled",
                                        "sessionId": session_id,
                                        "params": {
                                            "name": "__goodfetch_consent__",
                                            "payload": json!({
                                                "kind": "outcome",
                                                "url": url,
                                                "action": "wall",
                                                "rule": "heuristic",
                                                "reason": "covers",
                                            }).to_string(),
                                            "executionContextId": ctx_id,
                                        }
                                    }));
                                    messages.push(json!({
                                        "method": "Runtime.bindingCalled",
                                        "sessionId": session_id,
                                        "params": {
                                            "name": "__goodfetch_consent__",
                                            "payload": json!({ "kind": "settled" }).to_string(),
                                            "executionContextId": ctx_id,
                                        }
                                    }));
                                }
                                return CdpPipeAction::Respond {
                                    messages,
                                    close_transport: false,
                                };
                            }
                            // `recovery::detect` (`page_check.js`) returns clean page-check
                            // object (`{ markers: [], ... }`); check before `"localStorage"`
                            // because `page_check.js` also mentions `localStorage`.
                            if decl.contains("markers") || decl.contains("check_consent") {
                                let observe_pool = cmd
                                    .params
                                    .get("arguments")
                                    .and_then(Value::as_array)
                                    .and_then(|a| a.first())
                                    .and_then(|a| a.get("value"))
                                    .and_then(|v| v.get("observe_pool_state"))
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                let pool_state = if observe_pool {
                                    if origin == "null" {
                                        json!({ "status": "unreadable" })
                                    } else {
                                        json!({ "status": "observed", "origin": origin })
                                    }
                                } else {
                                    Value::Null
                                };
                                return CdpPipeAction::Respond {
                                    messages: vec![json!({
                                        "id": id,
                                        "sessionId": session_id,
                                        "result": {
                                            "result": {
                                                "type": "object",
                                                "value": {
                                                    "markers": [],
                                                    "found": [],
                                                    "password": false,
                                                    "robots": [],
                                                    "consent": "none",
                                                    "pool_state": pool_state
                                                }
                                            }
                                        }
                                    })],
                                    close_transport: false,
                                };
                            }
                            if decl.contains("localStorage") {
                                return CdpPipeAction::Respond {
                                    messages: vec![json!({
                                        "id": id,
                                        "sessionId": session_id,
                                        "result": {
                                            "result": {
                                                "type": "object",
                                                "value": { "origin": origin, "items": [] }
                                            }
                                        }
                                    })],
                                    close_transport: false,
                                };
                            }
                            if decl.contains("document.location") || decl.contains("location.href")
                            {
                                return CdpPipeAction::Respond {
                                    messages: vec![json!({
                                        "id": id,
                                        "sessionId": session_id,
                                        "result": { "result": { "type": "string", "value": url } }
                                    })],
                                    close_transport: false,
                                };
                            }
                            CdpPipeAction::Forward
                        }
                        _ => CdpPipeAction::Forward,
                    }
                },
            ),
        )
        .expect("fake B2 CDP starts")
    }

    async fn read_pool_cookies(
        page: &OpenPage,
        pool_id: &SessionId,
    ) -> Option<Vec<(String, String)>> {
        page.run.state.write(|_| Ok(())).await.unwrap();
        let key = pool_id.0.clone();
        let sealed: Option<Sealed> = page
            .run
            .state
            .read(move |connection| {
                use rusqlite::OptionalExtension as _;
                connection
                    .prepare_cached("SELECT state FROM pool_session_state WHERE pool_id = ?1")?
                    .query_row(rusqlite::params![key], |row| row.get(0))
                    .optional()
            })
            .await
            .unwrap();
        let blob = sealed?;
        let bytes = page
            .run
            .keys
            .open(&POOL_SESSION_STATE_COL, &pool_id.0, &blob)
            .await
            .unwrap();
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        let cookies = payload["cookies"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .map(|c| {
                        (
                            c["name"].as_str().unwrap_or_default().to_owned(),
                            c["value"].as_str().unwrap_or_default().to_owned(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(cookies)
    }

    fn pooled_session(id: &str, source: Option<SessionSource>) -> PooledSession {
        PooledSession {
            id: SessionId(id.to_owned()),
            source: Some(source),
            source_origin: None,
            address_ordinal: None,
            proxy_kind: None,
            place: HeldPlace::default(),
            local_cdp: None,
        }
    }

    struct ChallengeOnPathBlocks;

    impl BlockClassifier for ChallengeOnPathBlocks {
        fn classify(&self, response: &PageResponse, _party: Party, _markup: &str) -> Option<Block> {
            response.url.contains("/challenge").then_some(Block {
                cause: BlockCause::Challenge,
                rule: "test_challenge_path",
            })
        }
    }

    async fn wait_for_pause_id_while(client: &mut Client, op_id: u64) -> String {
        loop {
            if let Some(early) = client.ahead.get(&op_id) {
                panic!("operation {op_id} completed before a Human pause appeared: {early}");
            }
            let listed = client
                .call("needs_you.list", &json!({ "kinds": ["human_pause"] }))
                .await;
            if let Some(id) = listed["result"]["items"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(|item| item["id"].as_str())
            {
                return id.to_owned();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// R4 B2a: `pause_consent_wall` must skip pool persistence in
    /// `finish_pause_state` and `judge_after_pause`, and `consent_verdict`
    /// must persist pool state only after `record_consent_pause_outcome`:
    /// 1. Unapproved domain consent cookie added during pause (with a
    ///    navigation judged by `judge_after_pause`) is stripped, while
    ///    pre-existing login cookie persists.
    /// 2. Snapshot failure (`EndedUnknown` -> unconfirmed scope) writes zero
    ///    rows to `pool_session_state`.
    /// 3. Approved domain consent cookie persists after
    ///    `record_consent_pause_outcome`.
    ///
    /// Covers: `story:6-255`
    #[test]
    fn consent_verdict_pool_persistence_runs_only_after_record_consent_pause_outcome() {
        let home = tempfile::tempdir().unwrap();
        let per_major = home.path().join("0.0");
        std::fs::create_dir_all(&per_major).unwrap();
        std::fs::write(
            per_major.join(goodfetch_protocol::home::USER_CONFIGURATION_FILE),
            "version = \"0.1\"\n\n[settings]\nconsent.domains = [\"approved.test\"]\n",
        )
        .unwrap();
        let fake_state = Arc::new(Mutex::new(FakeB2State {
            emit_consent_wall_on_start: true,
            ..FakeB2State::default()
        }));
        let fake = start_fake_b2_cdp(&fake_state);
        live_runtime().block_on(async {
            let clock = Clock::system();
            let launcher = Launcher::cdp_endpoint(fake.url(), None);
            let (page_contrib, pages) = build_contribution_and_pages(
                (Vec::new(), launcher),
                ProgramPages,
                Arc::new(NoBlocks),
            );
            let pages_for_handler = pages.clone();
            let state_for_handler = Arc::clone(&fake_state);
            let active_page: Arc<Mutex<Option<goodfetch_protocol::page::PageId>>> =
                Arc::new(Mutex::new(None));
            let active_page_for_handler = Arc::clone(&active_page);
            let test_contrib = Contribution::new("test-b2a").with_handler(Handler::new(
                &TEST_B2_OP,
                move |params: Value, context: CallContext| {
                    let pages = pages_for_handler.clone();
                    let state = Arc::clone(&state_for_handler);
                    let active_page = Arc::clone(&active_page_for_handler);
                    async move {
                        if let Some(nav_url) = params.get("nav_url").and_then(Value::as_str) {
                            let page_id = active_page.lock().clone().expect("active page set");
                            let page = pages.sessions.page(&page_id).await?;
                            let _ = page
                                .driver
                                .command_for(
                                    &goodfetch_cdp::generated::page::NavigateParams {
                                        url: nav_url.to_owned(),
                                        referrer: None,
                                        transition_type: None,
                                        frame_id: None,
                                        referrer_policy: None,
                                    },
                                    &crate::errors::Call::Document,
                                )
                                .await?;
                            for _ in 0..200 {
                                if page
                                    .owner
                                    .current_document()
                                    .is_some_and(|(_, r, _)| r.url == nav_url)
                                {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                            return Ok::<Value, CallError>(json!({ "navigated": true }));
                        }
                        let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                        let kind = params["case"].as_str().unwrap();
                        let (pool_id, start_url, domain) = match kind {
                            "unapproved" => (
                                "b2a-unapproved.session-1",
                                "https://unapproved.test/start",
                                "unapproved.test",
                            ),
                            "unknown" => (
                                "b2a-unknown.session-1",
                                "https://unknown.test/start",
                                "unknown.test",
                            ),
                            "approved" => (
                                "b2a-approved.session-1",
                                "https://approved.test/start",
                                "approved.test",
                            ),
                            other => panic!("unexpected case {other}"),
                        };
                        {
                            let mut st = state.lock();
                            st.cookies.clear();
                            st.fail_next_get_cookies = 0;
                            st.emit_consent_wall_on_start = true;
                            if kind != "approved" {
                                st.push_cookie("auth", "keep", domain);
                            }
                        }
                        let opened = pages
                            .sessions
                            .new_pool_page(
                                &run_id,
                                &pooled_session(pool_id, None),
                                false,
                                PageOpening::own(None),
                                &context,
                            )
                            .await?;
                        *active_page.lock() = Some(opened.page_id.clone());
                        let page = pages.sessions.page(&opened.page_id).await?;
                        // Navigate once so `consent::listen` starts and `walls.put_ask` runs.
                        let _ = page
                            .driver
                            .command_for(
                                &goodfetch_cdp::generated::page::NavigateParams {
                                    url: start_url.to_owned(),
                                    referrer: None,
                                    transition_type: None,
                                    frame_id: None,
                                    referrer_policy: None,
                                },
                                &crate::errors::Call::Document,
                            )
                            .await?;
                        for _ in 0..200 {
                            if page.owner.current_document().is_some() {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        let loader = page.owner.current_document().map(|(l, _, _)| l);
                        pages
                            .consent_verdict(
                                &opened.page_id,
                                &page,
                                ConsentObserved::Detected { loader },
                                ConsentDeadline::start_action(&page),
                                Some(&context),
                            )
                            .await?;
                        let cookies = read_pool_cookies(&page, &SessionId(pool_id.to_owned())).await;
                        Ok::<Value, CallError>(json!({ "cookies": cookies }))
                    }
                },
            ));
            let identity = Identity {
                product: Product::Collie,
                product_version: ProductVersion::parse("0.0.0").unwrap(),
                channel: Channel::CratesIo,
            };
            let composition = Composition::default()
                .with(goodfetch_engine::contribution())
                .with(page_contrib)
                .with(test_contrib);
            let engine = Engine::new(identity, &composition)
                .unwrap()
                .with_metrics(Metrics::none());
            let (network, dialer) = transport::in_memory();

            let driver = async {
                let mut client = Client::connect(&dialer, "cli").await;
                let run_id = "r4-b2a-consent-pool";
                let started = client
                    .call(
                        "run.start",
                        &json!({
                            "run_id": run_id,
                            "settings": {
                                "browser": { "headless": false },
                                "consent": { "on_wall": "ask" },
                            },
                        }),
                    )
                    .await;
                assert!(started.get("result").is_some(), "{started}");

                // Case 1: Unapproved consent domain — consent cookie added during pause
                // (plus an unjudged navigation so `judge_after_pause` executes inside
                // `finish_pause_state`) must be stripped; pre-existing `auth=keep` persists.
                let op_id = client
                    .start(
                        "test.b2_pool_op",
                        &json!({ "run_id": run_id, "case": "unapproved" }),
                    )
                    .await;
                let pause_id = wait_for_pause_id_while(&mut client, op_id).await;
                {
                    let mut st = fake_state.lock();
                    st.emit_consent_wall_on_start = false;
                    st.push_cookie("cmp_consent", "unapproved", "unapproved.test");
                }
                let nav_ack = client
                    .call(
                        "test.b2_pool_op",
                        &json!({ "nav_url": "https://unapproved.test/after" }),
                    )
                    .await;
                assert!(nav_ack.get("error").is_none(), "{nav_ack}");
                let ack = client
                    .call(
                        "human_pause.answer",
                        &json!({ "pause": pause_id, "answer": "done" }),
                    )
                    .await;
                assert_eq!(ack["result"]["accepted"], json!(true), "{ack}");
                let res_unapproved = client.wait_for(op_id).await;
                assert!(res_unapproved.get("error").is_none(), "{res_unapproved}");
                let unapproved_cookies = res_unapproved["result"]["cookies"]
                    .as_array()
                    .expect("unapproved case must persist non-consent auth cookie");
                assert!(
                    unapproved_cookies.contains(&json!(["auth", "keep"])),
                    "B2a: pre-existing auth cookie must persist: {unapproved_cookies:?}"
                );
                assert!(
                    !unapproved_cookies
                        .iter()
                        .any(|c| c[0].as_str() == Some("cmp_consent")),
                    "B2a: unapproved consent cookie must NEVER persist to pool_session_state: {unapproved_cookies:?}"
                );

                // Case 2: Post-pause snapshot fails (`EndedUnknown` -> unconfirmed scope)
                // -> zero rows persisted to `pool_session_state`.
                let op_id = client
                    .start(
                        "test.b2_pool_op",
                        &json!({ "run_id": run_id, "case": "unknown" }),
                    )
                    .await;
                let pause_id = wait_for_pause_id_while(&mut client, op_id).await;
                {
                    let mut st = fake_state.lock();
                    st.emit_consent_wall_on_start = false;
                    st.push_cookie("cmp_unknown", "leak", "unknown.test");
                    st.fail_next_get_cookies = 1;
                }
                let ack = client
                    .call(
                        "human_pause.answer",
                        &json!({ "pause": pause_id, "answer": "done" }),
                    )
                    .await;
                assert_eq!(ack["result"]["accepted"], json!(true), "{ack}");
                let res_unknown = client.wait_for(op_id).await;
                assert!(res_unknown.get("error").is_none(), "{res_unknown}");
                assert!(
                    res_unknown["result"]["cookies"].is_null(),
                    "B2a: EndedUnknown consent pause must withhold pool persistence completely: {res_unknown}"
                );

                // Case 3: Approved consent domain (`approved.test` in `consent.domains`)
                // -> consent cookie persists after `record_consent_pause_outcome`.
                let op_id = client
                    .start(
                        "test.b2_pool_op",
                        &json!({ "run_id": run_id, "case": "approved" }),
                    )
                    .await;
                let pause_id = wait_for_pause_id_while(&mut client, op_id).await;
                {
                    let mut st = fake_state.lock();
                    st.emit_consent_wall_on_start = false;
                    st.push_cookie("cmp_approved", "yes", "approved.test");
                }
                let ack = client
                    .call(
                        "human_pause.answer",
                        &json!({ "pause": pause_id, "answer": "done" }),
                    )
                    .await;
                assert_eq!(ack["result"]["accepted"], json!(true), "{ack}");
                let res_approved = client.wait_for(op_id).await;
                assert!(res_approved.get("error").is_none(), "{res_approved}");
                let approved_cookies = res_approved["result"]["cookies"]
                    .as_array()
                    .expect("B2a: approved consent domain must persist after record_consent_pause_outcome");
                assert!(
                    approved_cookies.contains(&json!(["cmp_approved", "yes"])),
                    "B2a: approved consent cookie must persist: {approved_cookies:?}"
                );

                let _ = client.call("run.finish", &json!({ "run_id": run_id })).await;
                client.close().await;
            };

            let mut env: BTreeMap<OsString, OsString> = BTreeMap::new();
            env.insert(OsString::from("USER"), OsString::from("tester"));
            let dependencies = Dependencies {
                environment: env,
                keychain: Keychain::absent(),
                home: Home::new(home.path().to_path_buf()),
                clock,
                entropy: Entropy::seeded(43),
                blocking: BlockingPolicy::Inline,
                run_state_location: RunStateLocation::PerMajor,
                run_state: RunStateOptions::default(),
                politeness: PolitenessOptions::default(),
            };
            let (ended, ()) = tokio::join!(
                engine.run_attached(Network::InMemory(network), dependencies),
                driver,
            );
            ended.expect("engine ended cleanly");
        });
        fake.shutdown();
    }

    /// R4 B2b: `judge_unjudged` must persist pool Session state after
    /// `consent_verdict` + `commit_cached_navigation()` in both its
    /// `Challenge` and `Recoverable` arms (#1615).
    ///
    /// Covers: `story:6-255`
    #[test]
    fn judge_unjudged_persists_pool_state_in_challenge_and_recoverable_arms() {
        let home = tempfile::tempdir().unwrap();
        let state_file = home.path().join("reimport-state.json");
        std::fs::write(
            &state_file,
            serde_json::to_string(&json!({
                "cookies": [{
                    "name": "session_tok",
                    "value": "v1-initial",
                    "domain": "site.test",
                    "path": "/",
                    "expires": -1,
                    "httpOnly": false,
                    "secure": true,
                    "sameSite": "Lax",
                }],
                "origins": [],
            }))
            .unwrap(),
        )
        .unwrap();

        let fake_state = Arc::new(Mutex::new(FakeB2State::default()));
        let fake = start_fake_b2_cdp(&fake_state);
        live_runtime().block_on(async {
            let clock = Clock::system();
            let launcher = Launcher::cdp_endpoint(fake.url(), None);
            let (page_contrib, pages) = build_contribution_and_pages(
                (Vec::new(), launcher),
                ProgramPages,
                Arc::new(ChallengeOnPathBlocks),
            );
            let pages_for_handler = pages.clone();
            let state_for_handler = Arc::clone(&fake_state);
            let state_file_for_handler = state_file.clone();
            let challenge_page: Arc<Mutex<Option<goodfetch_protocol::page::PageId>>> =
                Arc::new(Mutex::new(None));
            let challenge_page_for_handler = Arc::clone(&challenge_page);
            let test_contrib = Contribution::new("test-b2b").with_handler(Handler::new(
                &TEST_B2_OP,
                move |params: Value, context: CallContext| {
                    let pages = pages_for_handler.clone();
                    let state = Arc::clone(&state_for_handler);
                    let state_file = state_file_for_handler.clone();
                    let challenge_page = Arc::clone(&challenge_page_for_handler);
                    async move {
                        if let Some(nav_url) = params.get("clear_url").and_then(Value::as_str) {
                            let page_id = loop {
                                if let Some(id) = challenge_page.lock().clone() {
                                    break id;
                                }
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            };
                            let page = pages.sessions.page(&page_id).await?;
                            // Wait briefly until `ChallengeLadder::Waiting` is listening.
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            {
                                let mut st = state.lock();
                                st.challenge_cleared = true;
                                st.push_cookie("cf_clearance", "cleared_ok", "site.test");
                            }
                            let _ = page
                                .driver
                                .command_for(
                                    &goodfetch_cdp::generated::page::NavigateParams {
                                        url: nav_url.to_owned(),
                                        referrer: None,
                                        transition_type: None,
                                        frame_id: None,
                                        referrer_policy: None,
                                    },
                                    &crate::errors::Call::Document,
                                )
                                .await?;
                            return Ok::<Value, CallError>(json!({ "cleared": true }));
                        }
                        let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                        let arm = params["arm"].as_str().unwrap();
                        match arm {
                            "challenge" => {
                                {
                                    let mut st = state.lock();
                                    st.cookies.clear();
                                    st.challenge_cleared = false;
                                }
                                let pool_id = "b2b-challenge.session-1";
                                let opened = pages
                                    .sessions
                                    .new_pool_page(
                                        &run_id,
                                        &pooled_session(pool_id, None),
                                        false,
                                        PageOpening::own(None),
                                        &context,
                                    )
                                    .await?;
                                let page = pages.sessions.page(&opened.page_id).await?;
                                let _ = page
                                    .driver
                                    .command_for(
                                        &goodfetch_cdp::generated::page::NavigateParams {
                                            url: "https://site.test/challenge".to_owned(),
                                            referrer: None,
                                            transition_type: None,
                                            frame_id: None,
                                            referrer_policy: None,
                                        },
                                        &crate::errors::Call::Document,
                                    )
                                    .await?;
                                for _ in 0..200 {
                                    if page.owner.current_document().is_some() {
                                        break;
                                    }
                                    tokio::time::sleep(Duration::from_millis(5)).await;
                                }
                                *challenge_page.lock() = Some(opened.page_id.clone());
                                pages
                                    .judge_unjudged(&page, &opened.page_id, None, Some(&context))
                                    .await?;
                                let cookies =
                                    read_pool_cookies(&page, &SessionId(pool_id.to_owned())).await;
                                Ok::<Value, CallError>(json!({ "cookies": cookies }))
                            }
                            "recoverable" => {
                                {
                                    let mut st = state.lock();
                                    st.cookies.clear();
                                }
                                let pool_id = "b2b-recoverable.session-1";
                                let source = Some(SessionSource::StateFile {
                                    path: Some(state_file.to_string_lossy().into_owned()),
                                    upload: None,
                                    format: None,
                                    key: None,
                                    domains: None,
                                });
                                let opened = pages
                                    .sessions
                                    .new_pool_page(
                                        &run_id,
                                        &pooled_session(pool_id, source),
                                        false,
                                        PageOpening::own(None),
                                        &context,
                                    )
                                    .await?;
                                let page = pages.sessions.page(&opened.page_id).await?;
                                // Update state_file on disk so `RecoveryStep::Reimport`
                                // imports a fresh cookie that was NOT persisted yet.
                                std::fs::write(
                                    &state_file,
                                    serde_json::to_string(&json!({
                                        "cookies": [{
                                            "name": "session_tok",
                                            "value": "v2-reimported",
                                            "domain": "site.test",
                                            "path": "/",
                                            "expires": -1,
                                            "httpOnly": false,
                                            "secure": true,
                                            "sameSite": "Lax",
                                        }],
                                        "origins": [],
                                    }))
                                    .unwrap(),
                                )
                                .unwrap();
                                // Trigger an unjudged navigation `dashboard -> login` so
                                // `judge_unjudged_once` returns `Recoverable` with
                                // `requested = https://site.test/dashboard`.
                                let _ = page
                                    .driver
                                    .command_for(
                                        &goodfetch_cdp::generated::page::NavigateParams {
                                            url: "https://redir.local/dashboard".to_owned(),
                                            referrer: None,
                                            transition_type: None,
                                            frame_id: None,
                                            referrer_policy: None,
                                        },
                                        &crate::errors::Call::Document,
                                    )
                                    .await?;
                                for _ in 0..200 {
                                    if page.owner.current_document().is_some() {
                                        break;
                                    }
                                    tokio::time::sleep(Duration::from_millis(5)).await;
                                }
                                pages
                                    .judge_unjudged(&page, &opened.page_id, None, Some(&context))
                                    .await?;
                                let cookies =
                                    read_pool_cookies(&page, &SessionId(pool_id.to_owned())).await;
                                Ok::<Value, CallError>(json!({ "cookies": cookies }))
                            }
                            other => panic!("unexpected arm {other}"),
                        }
                    }
                },
            ));
            let identity = Identity {
                product: Product::Collie,
                product_version: ProductVersion::parse("0.0.0").unwrap(),
                channel: Channel::CratesIo,
            };
            let composition = Composition::default()
                .with(goodfetch_engine::contribution())
                .with(page_contrib)
                .with(test_contrib);
            let engine = Engine::new(identity, &composition)
                .unwrap()
                .with_metrics(Metrics::none());
            let (network, dialer) = transport::in_memory();

            let driver = async {
                let mut client = Client::connect(&dialer, "cli").await;
                let run_id = "r4-b2b-judge-unjudged";
                let started = client
                    .call(
                        "run.start",
                        &json!({
                            "run_id": run_id,
                            "settings": {
                                "browser": { "headless": false },
                                "timeout": { "challenge_wait": 2_000 },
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
                assert!(started.get("result").is_some(), "{started}");

                // 1. Challenge arm: challenge clears during `Waiting` step with
                //    `cf_clearance=cleared_ok` and `judge_unjudged`'s Challenge arm
                //    must persist it after `consent_verdict` + `commit_cached_navigation`.
                let op_id = client
                    .start(
                        "test.b2_pool_op",
                        &json!({ "run_id": run_id, "arm": "challenge" }),
                    )
                    .await;
                let clear_ack = client
                    .call(
                        "test.b2_pool_op",
                        &json!({ "clear_url": "https://site.test/cleared" }),
                    )
                    .await;
                assert!(clear_ack.get("error").is_none(), "{clear_ack}");
                let res_ch = client.wait_for(op_id).await;
                assert!(res_ch.get("error").is_none(), "{res_ch}");
                let ch_cookies = res_ch["result"]["cookies"]
                    .as_array()
                    .expect("B2b Challenge arm must persist pool state");
                assert!(
                    ch_cookies.contains(&json!(["cf_clearance", "cleared_ok"])),
                    "B2b: Challenge arm must persist clearance cookie: {ch_cookies:?}"
                );

                // 2. Recoverable arm: `RecoveryStep::Reimport` loads fresh cookie
                //    and `judge_unjudged`'s Recoverable arm must persist it to pool state.
                let res_rec = client
                    .call(
                        "test.b2_pool_op",
                        &json!({ "run_id": run_id, "arm": "recoverable" }),
                    )
                    .await;
                assert!(res_rec.get("error").is_none(), "{res_rec}");
                let rec_cookies = res_rec["result"]["cookies"]
                    .as_array()
                    .expect("B2b Recoverable arm must persist pool state");
                assert!(
                    rec_cookies.contains(&json!(["session_tok", "v2-reimported"])),
                    "B2b: Recoverable arm must persist re-imported cookie: {rec_cookies:?}"
                );

                let _ = client
                    .call("run.finish", &json!({ "run_id": run_id }))
                    .await;
                client.close().await;
            };

            let mut env: BTreeMap<OsString, OsString> = BTreeMap::new();
            env.insert(OsString::from("USER"), OsString::from("tester"));
            let dependencies = Dependencies {
                environment: env,
                keychain: Keychain::absent(),
                home: Home::new(home.path().to_path_buf()),
                clock,
                entropy: Entropy::seeded(44),
                blocking: BlockingPolicy::Inline,
                run_state_location: RunStateLocation::PerMajor,
                run_state: RunStateOptions::default(),
                politeness: PolitenessOptions::default(),
            };
            let (ended, ()) = tokio::join!(
                engine.run_attached(Network::InMemory(network), dependencies),
                driver,
            );
            ended.expect("engine ended cleanly");
        });
        fake.shutdown();
    }

    async fn read_session_cookies(page: &OpenPage, position: u32) -> Option<Vec<(String, String)>> {
        page.run.state.write(|_| Ok(())).await.unwrap();
        let sealed: Option<Sealed> = page
            .run
            .state
            .read(move |connection| {
                use rusqlite::OptionalExtension as _;
                connection
                    .prepare_cached("SELECT state FROM page_sessions WHERE position = ?1")?
                    .query_row(rusqlite::params![position], |row| row.get(0))
                    .optional()
                    .map(|opt: Option<Option<Sealed>>| opt.flatten())
            })
            .await
            .unwrap();
        let blob = sealed?;
        let bytes = page
            .run
            .keys
            .open(&SESSION_STATE_COL, &position.to_string(), &blob)
            .await
            .unwrap();
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        let cookies = payload["cookies"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .map(|c| {
                        (
                            c["name"].as_str().unwrap_or_default().to_owned(),
                            c["value"].as_str().unwrap_or_default().to_owned(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(cookies)
    }

    /// Regression for R6 B3 (#1615): `consent.on_wall: ask` on an unapproved
    /// domain where a person accepts in Live View must record `accepted_consent`
    /// BEFORE `judge_after_pause` and on unapproved ends (decline/timeout),
    /// stripping unapproved consent cookies from both `pool_session_state` and
    /// `page_sessions.state`:
    /// (a) `judge_after_pause` fails (`logged_out`);
    /// (b) person declines (and times out) after accepting in Live View;
    /// (c) non-pool `judge_unjudged_once` persists after nav during pause.
    ///
    /// Covers: `story:6-255`
    #[test]
    fn consent_pause_ordering_records_accepted_consent_before_judge_and_on_unapproved_end() {
        let home = tempfile::tempdir().unwrap();
        let per_major = home.path().join("0.0");
        std::fs::create_dir_all(&per_major).unwrap();
        std::fs::write(
            per_major.join(goodfetch_protocol::home::USER_CONFIGURATION_FILE),
            "version = \"0.1\"\n\n[settings]\nconsent.domains = [\"approved.test\"]\n",
        )
        .unwrap();
        let fake_state = Arc::new(Mutex::new(FakeB2State {
            emit_consent_wall_on_start: true,
            ..FakeB2State::default()
        }));
        let fake = start_fake_b2_cdp(&fake_state);
        live_runtime().block_on(async {
            let clock = Clock::system();
            let launcher = Launcher::cdp_endpoint(fake.url(), None);
            let (page_contrib, pages) = build_contribution_and_pages(
                (Vec::new(), launcher),
                ProgramPages,
                Arc::new(NoBlocks),
            );
            let pages_for_handler = pages.clone();
            let state_for_handler = Arc::clone(&fake_state);
            let active_page: Arc<Mutex<Option<goodfetch_protocol::page::PageId>>> =
                Arc::new(Mutex::new(None));
            let active_page_for_handler = Arc::clone(&active_page);
            let test_contrib = Contribution::new("test-b3").with_handler(Handler::new(
                &TEST_B2_OP,
                move |params: Value, context: CallContext| {
                    let pages = pages_for_handler.clone();
                    let state = Arc::clone(&state_for_handler);
                    let active_page = Arc::clone(&active_page_for_handler);
                    async move {
                        if let Some(nav_url) = params.get("nav_url").and_then(Value::as_str) {
                            let page_id = active_page.lock().clone().expect("active page set");
                            let page = pages.sessions.page(&page_id).await?;
                            let _ = page
                                .driver
                                .command_for(
                                    &goodfetch_cdp::generated::page::NavigateParams {
                                        url: nav_url.to_owned(),
                                        referrer: None,
                                        transition_type: None,
                                        frame_id: None,
                                        referrer_policy: None,
                                    },
                                    &crate::errors::Call::Document,
                                )
                                .await?;
                            for _ in 0..200 {
                                if page
                                    .owner
                                    .current_document()
                                    .is_some_and(|(_, r, _)| r.url == nav_url)
                                {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                            return Ok::<Value, CallError>(json!({ "navigated": true }));
                        }
                        let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                        let kind = params["case"].as_str().unwrap();
                        let domain = "unapproved.test";
                        let start_url = "https://unapproved.test/start";
                        {
                            let mut st = state.lock();
                            st.cookies.clear();
                            st.fail_next_get_cookies = 0;
                            st.emit_consent_wall_on_start = true;
                            st.push_cookie("auth", "keep", domain);
                        }
                        let is_non_pool = kind.starts_with("non_pool");
                        let pool_id = format!("b3-{kind}.session-1");
                        let (page_id, session_pos) = if is_non_pool {
                            let opened_session = pages
                                .sessions
                                .new_session(
                                    goodfetch_protocol::page::session::NewSessionParams {
                                        run_id: run_id.clone(),
                                        source: None,
                                        settings: serde_json::Map::new(),
                                    },
                                    &context,
                                )
                                .await?;
                            let pos: u32 = opened_session
                                .session_id
                                .0
                                .rsplit('-')
                                .next()
                                .unwrap()
                                .parse()
                                .unwrap();
                            let opened_page = pages
                                .sessions
                                .new_page(
                                    &opened_session.session_id,
                                    &serde_json::Map::new(),
                                    &HeldPlace::default(),
                                    PageOpening::own(None),
                                    &context,
                                )
                                .await?;
                            (opened_page.page_id, Some(pos))
                        } else {
                            let opened = pages
                                .sessions
                                .new_pool_page(
                                    &run_id,
                                    &pooled_session(&pool_id, None),
                                    false,
                                    PageOpening::own(None),
                                    &context,
                                )
                                .await?;
                            (opened.page_id, None)
                        };
                        *active_page.lock() = Some(page_id.clone());
                        let page = pages.sessions.page(&page_id).await?;
                        let _ = page
                            .driver
                            .command_for(
                                &goodfetch_cdp::generated::page::NavigateParams {
                                    url: start_url.to_owned(),
                                    referrer: None,
                                    transition_type: None,
                                    frame_id: None,
                                    referrer_policy: None,
                                },
                                &crate::errors::Call::Document,
                            )
                            .await?;
                        for _ in 0..200 {
                            if page.owner.current_document().is_some() {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        let loader = page.owner.current_document().map(|(l, _, _)| l);
                        let verdict_res = pages
                            .consent_verdict(
                                &page_id,
                                &page,
                                ConsentObserved::Detected { loader },
                                ConsentDeadline::start_action(&page),
                                Some(&context),
                            )
                            .await;
                        let err_code = verdict_res.as_ref().err().map(|e| e.code().to_owned());
                        let verified = page.accepted_consent.lock().await.is_verified(domain);
                        // For cases where verdict failed (judge failure / decline / timeout),
                        // trigger subsequent persistence to verify `accepted_consent` strips
                        // the unapproved cookie on later writes too.
                        if err_code.is_some() {
                            if is_non_pool {
                                let _ = pages
                                    .sessions
                                    .persist_page_state(
                                        &page,
                                        crate::sessions::PersistContext::after_input("page.goto"),
                                    )
                                    .await;
                            } else {
                                pages.sessions.persist_pool_page_state(&page_id).await;
                            }
                        }
                        let cookies = if let Some(pos) = session_pos {
                            read_session_cookies(&page, pos).await
                        } else {
                            read_pool_cookies(&page, &SessionId(pool_id)).await
                        };
                        Ok::<Value, CallError>(json!({
                            "err_code": err_code,
                            "verified": verified,
                            "cookies": cookies,
                        }))
                    }
                },
            ));
            let identity = Identity {
                product: Product::Collie,
                product_version: ProductVersion::parse("0.0.0").unwrap(),
                channel: Channel::CratesIo,
            };
            let composition = Composition::default()
                .with(goodfetch_engine::contribution())
                .with(page_contrib)
                .with(test_contrib);
            let engine = Engine::new(identity, &composition)
                .unwrap()
                .with_metrics(Metrics::none());
            let (network, dialer) = transport::in_memory();

            let driver = async {
                let mut client = Client::connect(&dialer, "cli").await;
                let run_id = "r6-b3-consent-ordering";
                let started = client
                    .call(
                        "run.start",
                        &json!({
                            "run_id": run_id,
                            "settings": {
                                "browser": { "headless": false },
                                "consent": { "on_wall": "ask" },
                                "session": {
                                    "page_check": {
                                        "login_page": { "kind": "glob", "pattern": "**/login" },
                                    },
                                },
                            },
                        }),
                    )
                    .await;
                assert!(started.get("result").is_some(), "{started}");

                let run_b3_case = async |client: &mut Client,
                                         case_name: &str,
                                         nav_url: Option<&str>,
                                         answer: Value,
                                         expect_logged_out: bool| {
                    let op_id = client
                        .start(
                            "test.b2_pool_op",
                            &json!({ "run_id": run_id, "case": case_name }),
                        )
                        .await;
                    let pause_id = wait_for_pause_id_while(client, op_id).await;
                    {
                        let mut st = fake_state.lock();
                        st.emit_consent_wall_on_start = false;
                        st.push_cookie("cmp_unapproved", "leak", "unapproved.test");
                    }
                    if let Some(url) = nav_url {
                        let nav = client
                            .call("test.b2_pool_op", &json!({ "nav_url": url }))
                            .await;
                        assert!(nav.get("error").is_none(), "{nav}");
                    }
                    let mut answer_params = answer;
                    answer_params["pause"] = json!(pause_id);
                    let ack = client.call("human_pause.answer", &answer_params).await;
                    assert_eq!(ack["result"]["accepted"], json!(true), "{ack}");
                    let res = client.wait_for(op_id).await;
                    assert!(res.get("error").is_none(), "{res}");
                    if expect_logged_out {
                        assert_eq!(
                            res["result"]["err_code"],
                            json!("logged_out"),
                            "B3(a) {case_name}: expected judge_after_pause logged_out: {res}"
                        );
                    } else {
                        assert!(
                            res["result"]["err_code"].is_string(),
                            "B3(b) {case_name}: expected error on declined consent pause: {res}"
                        );
                    }
                    assert_eq!(
                        res["result"]["verified"],
                        json!(true),
                        "B3 {case_name}: accepted_consent must be recorded"
                    );
                    let cookies = res["result"]["cookies"]
                        .as_array()
                        .expect("B3: non-consent auth cookie persists");
                    assert!(cookies.contains(&json!(["auth", "keep"])), "{cookies:?}");
                    assert!(
                        !cookies
                            .iter()
                            .any(|c| c[0].as_str() == Some("cmp_unapproved")),
                        "B3 {case_name}: unapproved consent cookie must be stripped: {cookies:?}"
                    );
                };

                // (a) judge_after_pause fails (`logged_out`) on pooled & non-pool:
                //     accepted_consent MUST already be recorded before judge_after_pause errors,
                //     so unapproved consent cookie is stripped from both stores.
                run_b3_case(
                    &mut client,
                    "pool_judge_fail",
                    Some("https://unapproved.test/login"),
                    json!({ "answer": "done" }),
                    true,
                )
                .await;
                run_b3_case(
                    &mut client,
                    "non_pool_judge_fail",
                    Some("https://unapproved.test/login"),
                    json!({ "answer": "done" }),
                    true,
                )
                .await;

                // (b) Person accepts in Live View then DECLINES (pooled & non-pool):
                //     accepted_consent MUST be recorded on Unapproved end and strip unapproved cookie.
                run_b3_case(
                    &mut client,
                    "pool_declined",
                    None,
                    json!({ "answer": "decline", "note": "nope" }),
                    false,
                )
                .await;
                run_b3_case(
                    &mut client,
                    "non_pool_declined",
                    None,
                    json!({ "answer": "decline", "note": "nope" }),
                    false,
                )
                .await;

                // (c) Non-pool `judge_unjudged_once` persists after nav during approved pause:
                //     unapproved consent cookie must be stripped from `page_sessions.state`.
                let op_id = client
                    .start(
                        "test.b2_pool_op",
                        &json!({ "run_id": run_id, "case": "non_pool_nav_persist" }),
                    )
                    .await;
                let pause_id = wait_for_pause_id_while(&mut client, op_id).await;
                {
                    let mut st = fake_state.lock();
                    st.emit_consent_wall_on_start = false;
                    st.push_cookie("cmp_unapproved", "leak", "unapproved.test");
                }
                let nav = client
                    .call(
                        "test.b2_pool_op",
                        &json!({ "nav_url": "https://unapproved.test/after" }),
                    )
                    .await;
                assert!(nav.get("error").is_none(), "{nav}");
                let ack = client
                    .call(
                        "human_pause.answer",
                        &json!({ "pause": pause_id, "answer": "done" }),
                    )
                    .await;
                assert_eq!(ack["result"]["accepted"], json!(true), "{ack}");
                let res = client.wait_for(op_id).await;
                assert!(res.get("error").is_none(), "{res}");
                assert!(res["result"]["err_code"].is_null(), "B3(c): {res}");
                let cookies = res["result"]["cookies"]
                    .as_array()
                    .expect("B3(c): non-pool judge_unjudged_once must persist auth cookie");
                assert!(cookies.contains(&json!(["auth", "keep"])), "{cookies:?}");
                assert!(
                    !cookies
                        .iter()
                        .any(|c| c[0].as_str() == Some("cmp_unapproved")),
                    "B3(c): non-pool page_sessions.state must strip unapproved consent cookie: {cookies:?}"
                );

                // Finish `run_id` first so `CertifiedFakeCdpWs` (`serve_ws_single`)
                // releases its browser WebSocket before `timeout_run` connects.
                let _ = client
                    .call("run.finish", &json!({ "run_id": run_id }))
                    .await;

                // (b-timeout) Consent pause timeout after person accepted in Live View:
                //     also records accepted_consent and strips unapproved cookie.
                let timeout_run = "r6-b3-consent-timeout";
                let started_to = client
                    .call(
                        "run.start",
                        &json!({
                            "run_id": timeout_run,
                            "settings": {
                                "browser": { "headless": false },
                                "consent": { "on_wall": "ask" },
                                "timeout": { "human_pause": 150 },
                            },
                        }),
                    )
                    .await;
                assert!(started_to.get("result").is_some(), "{started_to}");
                let op_id = client
                    .start(
                        "test.b2_pool_op",
                        &json!({ "run_id": timeout_run, "case": "pool_timeout" }),
                    )
                    .await;
                let _pause_id = wait_for_pause_id_while(&mut client, op_id).await;
                {
                    let mut st = fake_state.lock();
                    st.emit_consent_wall_on_start = false;
                    st.push_cookie("cmp_unapproved", "leak", "unapproved.test");
                }
                let res_to = client.wait_for(op_id).await;
                assert!(res_to.get("error").is_none(), "{res_to}");
                assert!(
                    res_to["result"]["err_code"].is_string(),
                    "B3(b-timeout): expected timeout/wall error: {res_to}"
                );
                assert_eq!(
                    res_to["result"]["verified"],
                    json!(true),
                    "B3(b-timeout): accepted_consent must be recorded on timeout"
                );
                let cookies_to = res_to["result"]["cookies"]
                    .as_array()
                    .expect("B3(b-timeout): non-consent auth cookie persists");
                assert!(cookies_to.contains(&json!(["auth", "keep"])), "{cookies_to:?}");
                assert!(
                    !cookies_to
                        .iter()
                        .any(|c| c[0].as_str() == Some("cmp_unapproved")),
                    "B3(b-timeout): unapproved consent cookie must be stripped on timeout: {cookies_to:?}"
                );

                let _ = client
                    .call("run.finish", &json!({ "run_id": timeout_run }))
                    .await;
                client.close().await;
            };

            let mut env: BTreeMap<OsString, OsString> = BTreeMap::new();
            env.insert(OsString::from("USER"), OsString::from("tester"));
            let dependencies = Dependencies {
                environment: env,
                keychain: Keychain::absent(),
                home: Home::new(home.path().to_path_buf()),
                clock,
                entropy: Entropy::seeded(46),
                blocking: BlockingPolicy::Inline,
                run_state_location: RunStateLocation::PerMajor,
                run_state: RunStateOptions::default(),
                politeness: PolitenessOptions::default(),
            };
            let (ended, ()) = tokio::join!(
                engine.run_attached(Network::InMemory(network), dependencies),
                driver,
            );
            ended.expect("engine ended cleanly");
        });
        fake.shutdown();
    }
}
