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
}

impl Client {
    async fn connect(dialer: &transport::InMemoryDialer, surface: &str) -> Self {
        let (reader, writer) = dialer.connect().await.unwrap().split();
        let mut client = Self {
            lines: BufReader::new(reader).lines(),
            writer,
            next_id: 0,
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

    async fn send_request(&mut self, method: &str, params: &Value) -> u64 {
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

    async fn send_cancel(&mut self, id: u64) {
        let mut line = json!({
            "jsonrpc": "2.0",
            "method": "$/cancel",
            "params": { "id": id },
        })
        .to_string();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await.unwrap();
        self.writer.flush().await.unwrap();
    }

    async fn wait_reply(&mut self, id: u64) -> Value {
        loop {
            let raw = self.lines.next_line().await.unwrap().unwrap();
            let msg: Value = serde_json::from_str(&raw).unwrap();
            if msg.get("id") == Some(&json!(id)) {
                return msg;
            }
        }
    }

    async fn call(&mut self, method: &str, params: &Value) -> Value {
        let id = self.send_request(method, params).await;
        self.wait_reply(id).await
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

async fn wait_for_no_pauses(client: &mut Client) {
    loop {
        let listed = client
            .call("needs_you.list", &json!({ "kinds": ["human_pause"] }))
            .await;
        if listed["result"]["items"]
            .as_array()
            .is_some_and(Vec::is_empty)
        {
            return;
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
            None,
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
            None,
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
            None,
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
            run_agent_pause_scenarios(&pages, &mut client, &page_id, clock).await;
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

struct TestSuccession;

impl goodfetch_engine::daemon::Succession for TestSuccession {
    fn is_pick(&self) -> bool {
        true
    }

    fn begin_handover(&self) -> Box<dyn Send> {
        Box::new(())
    }
}

/// Real in-process `Engine::run_daemon` proof of all 3 Human pause cancellation
/// outcomes across both `trace/pauses.jsonl` and `read_timeline(..., HumanPause)`
/// without any synthetic `ConnectionClosing` constructors or sleeps:
/// 1. Program `$/cancel` on an open Connection -> `pause_ended: Cancelled`, `cancelled: Some(true)`.
/// 2. Client disconnect -> `pause_ended: CallCancelled`, `by: Client`, `closed: Connection`.
/// 3. Operator `daemon.stop` (`USER=tester`) -> `pause_ended: CallCancelled`, `by: Person`, `person: "tester"`.
#[test]
fn daemon_pause_cancellations_distinguish_program_cancel_client_disconnect_and_daemon_stop() {
    use std::net::SocketAddr;

    use goodfetch_engine::daemon::{DaemonEnd, DaemonOptions, Drain, Holds};
    use goodfetch_engine::ops::Ops;
    use goodfetch_engine::run_trace::{TimelineRead, read_timeline};
    use goodfetch_protocol::connection::{CancelledBy, ClosedValue};
    use goodfetch_protocol::run_trace::{TimelineKind, TimelinePauseEnded};

    let home = tempfile::tempdir().unwrap();
    let version = ProductVersion::parse("0.0.0").unwrap();
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("CertifiedFakeCdp WebSocket starts");

    live_runtime().block_on(async {
        let clock = Clock::system();
        let launcher = Launcher::cdp_endpoint(fake.url(), None);
        let (page_contrib, _pages) =
            build_contribution_and_pages((Vec::new(), launcher), ProgramPages, Arc::new(NoBlocks));
        let identity = Identity {
            product: Product::Collie,
            product_version: version.clone(),
            channel: Channel::CratesIo,
        };
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(page_contrib);
        let engine = Engine::new(identity, &composition)
            .unwrap()
            .with_metrics(Metrics::none());
        let (network, dialer) = transport::in_memory();
        let (listener, endpoint) = Network::InMemory(network)
            .listen_at(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("in-memory listener");

        let mut env: BTreeMap<OsString, OsString> = BTreeMap::new();
        env.insert(OsString::from("USER"), OsString::from("tester"));
        let dependencies = Dependencies {
            environment: env,
            keychain: Keychain::absent(),
            home: Home::new(home.path().to_path_buf()),
            clock,
            entropy: Entropy::seeded(7),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: PolitenessOptions::default(),
        };
        let daemon_options = DaemonOptions {
            token: TOKEN.to_owned(),
            endpoint,
            pid: 9001,
            idle_timeout: Duration::from_secs(600),
            keep_alive: false,
            holds: Holds::new(),
            succession: Arc::new(TestSuccession),
            drain: Drain {
                asked: None,
                grace: Duration::from_secs(30),
            },
            install: None,
            ops: Ops::default(),
            websocket: None,
            accounts: None,
            live_view: None,
            http_listener: None,
        };

        let driver = async {
            let mut operator = Client::connect(&dialer, "cli").await;
            let trace_settings = json!({
                "browser": { "headless": false },
                "trace": { "keep": "always", "frame_interval": 0 },
            });

            // Client A: (1) program `$/cancel`, then (2) client disconnect.
            let mut client_a = Client::connect(&dialer, "sdk_typescript").await;
            let start_a = client_a
                .call(
                    "run.start",
                    &json!({ "run_id": "pause-cancel-a", "settings": trace_settings }),
                )
                .await;
            assert!(start_a.get("result").is_some(), "{start_a}");
            let open_a = client_a
                .call("run.new_page", &json!({ "run_id": "pause-cancel-a" }))
                .await;
            let page_a = open_a["result"]["page_id"]
                .as_str()
                .expect("page_a")
                .to_owned();

            // 1. Program `$/cancel` on open Connection.
            let cancel_req_id = client_a
                .send_request(
                    "page.pause",
                    &json!({ "page_id": page_a, "reason": "program-cancel" }),
                )
                .await;
            let _ = wait_for_pause_id(&mut operator).await;
            client_a.send_cancel(cancel_req_id).await;
            let cancel_reply = client_a.wait_reply(cancel_req_id).await;
            assert_eq!(
                cancel_reply["error"]["data"]["code"],
                json!("call_cancelled"),
                "{cancel_reply}"
            );
            wait_for_no_pauses(&mut operator).await;

            // 2. Client disconnect while paused.
            let _ = client_a
                .send_request(
                    "page.pause",
                    &json!({ "page_id": page_a, "reason": "client-disconnect" }),
                )
                .await;
            let _ = wait_for_pause_id(&mut operator).await;
            client_a.close().await;
            wait_for_no_pauses(&mut operator).await;

            // 3. Operator `daemon.stop` (`USER=tester`) while Client B is paused.
            let mut client_b = Client::connect(&dialer, "sdk_typescript").await;
            let start_b = client_b
                .call(
                    "run.start",
                    &json!({ "run_id": "pause-cancel-b", "settings": trace_settings }),
                )
                .await;
            assert!(start_b.get("result").is_some(), "{start_b}");
            let open_b = client_b
                .call("run.new_page", &json!({ "run_id": "pause-cancel-b" }))
                .await;
            let page_b = open_b["result"]["page_id"]
                .as_str()
                .expect("page_b")
                .to_owned();
            let pause_b_id = client_b
                .send_request(
                    "page.pause",
                    &json!({ "page_id": page_b, "reason": "daemon-stop" }),
                )
                .await;
            let _ = wait_for_pause_id(&mut operator).await;

            let stopped = operator.call("daemon.stop", &json!({})).await;
            assert!(stopped.get("result").is_some(), "{stopped}");
            let stop_reply = client_b.wait_reply(pause_b_id).await;
            assert_eq!(
                stop_reply["error"]["data"]["code"],
                json!("call_cancelled"),
                "{stop_reply}"
            );
            assert_eq!(
                stop_reply["error"]["data"]["by"],
                json!("person"),
                "{stop_reply}"
            );
            operator.close().await;
            client_b.close().await;
        };

        let (ended, ()) = tokio::join!(
            engine.run_daemon(listener, dependencies, daemon_options),
            driver,
        );
        assert!(matches!(ended, DaemonEnd::Stopped), "ended={ended:?}");
    });
    fake.shutdown();

    let runs_dir = Home::new(home.path().to_path_buf()).runs(&version);
    let read_run = |run_id: &str| {
        let folder = runs_dir.join(run_id);
        let timeline = read_timeline(TimelineRead {
            run_folder: &folder,
            indexed_segments: &[],
            no_trace: None,
            run_ended: true,
            after: None,
            limit: Some(50),
            kinds: Some(&[TimelineKind::HumanPause]),
        })
        .expect("read pause timeline");
        let pauses_text =
            std::fs::read_to_string(folder.join(goodfetch_protocol::home::RUN_TRACE_PAUSES))
                .expect("pauses.jsonl");
        let pauses: Vec<Value> = pauses_text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).expect("pause jsonl line"))
            .collect();
        (timeline.steps, pauses)
    };

    let (steps_a, pauses_a) = read_run("pause-cancel-a");
    let prog_step = steps_a
        .iter()
        .find(|s| s.reason.as_deref() == Some("program-cancel"))
        .unwrap_or_else(|| panic!("missing program-cancel step: {steps_a:?}"));
    assert_eq!(prog_step.pause_ended, Some(TimelinePauseEnded::Cancelled));
    assert_eq!(prog_step.cancelled, Some(true));
    assert_eq!(prog_step.call_cancelled, None);
    let prog_log = pauses_a
        .iter()
        .find(|p| p["reason"] == json!("program-cancel"))
        .unwrap_or_else(|| panic!("missing program-cancel pauses.jsonl: {pauses_a:?}"));
    assert_eq!(prog_log["ended"], json!("cancelled"));

    let disc_step = steps_a
        .iter()
        .find(|s| s.reason.as_deref() == Some("client-disconnect"))
        .unwrap_or_else(|| panic!("missing client-disconnect step: {steps_a:?}"));
    assert_eq!(
        disc_step.pause_ended,
        Some(TimelinePauseEnded::CallCancelled)
    );
    assert_eq!(disc_step.cancelled, None);
    let disc_cc = disc_step
        .call_cancelled
        .as_ref()
        .expect("client-disconnect call_cancelled");
    assert_eq!(disc_cc.by, CancelledBy::Client);
    assert_eq!(disc_cc.closed, Some(ClosedValue::Connection));
    assert_eq!(disc_cc.person, None);
    let disc_log = pauses_a
        .iter()
        .find(|p| p["reason"] == json!("client-disconnect"))
        .unwrap_or_else(|| panic!("missing client-disconnect pauses.jsonl: {pauses_a:?}"));
    assert_eq!(disc_log["ended"], json!("stopped"));
    assert_eq!(disc_log["by"], json!("client"));
    assert_eq!(disc_log["closed"], json!("connection"));

    let (steps_b, pauses_b) = read_run("pause-cancel-b");
    let stop_step = steps_b
        .iter()
        .find(|s| s.reason.as_deref() == Some("daemon-stop"))
        .unwrap_or_else(|| panic!("missing daemon-stop step: {steps_b:?}"));
    assert_eq!(
        stop_step.pause_ended,
        Some(TimelinePauseEnded::CallCancelled)
    );
    assert_eq!(stop_step.cancelled, None);
    assert_eq!(stop_step.actor.as_deref(), Some("tester"));
    let stop_cc = stop_step
        .call_cancelled
        .as_ref()
        .expect("daemon-stop call_cancelled");
    assert_eq!(stop_cc.by, CancelledBy::Person);
    assert_eq!(stop_cc.closed, Some(ClosedValue::Connection));
    assert_eq!(stop_cc.person.as_deref(), Some("tester"));
    let stop_log = pauses_b
        .iter()
        .find(|p| p["reason"] == json!("daemon-stop"))
        .unwrap_or_else(|| panic!("missing daemon-stop pauses.jsonl: {pauses_b:?}"));
    assert_eq!(stop_log["ended"], json!("stopped"));
    assert_eq!(stop_log["by"], json!("person"));
    assert_eq!(stop_log["closed"], json!("connection"));
    assert_eq!(stop_log["person"], json!("tester"));
}
