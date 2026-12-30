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

    async fn send_call(&mut self, method: &str, params: &Value) -> u64 {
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

    async fn read_message(&mut self) -> Value {
        let raw = self.lines.next_line().await.unwrap().unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    async fn call(&mut self, method: &str, params: &Value) -> Value {
        let id = self.send_call(method, params).await;
        loop {
            let msg = self.read_message().await;
            if msg.get("id") == Some(&json!(id)) {
                return msg;
            }
        }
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

/// Browser time spent while a Human pause waits counts under `browser_time`
/// Limits; reaching the Limit stops the Run, fails `page.pause` with
/// `limit_reached`, replaces `human_pause` in "Needs you" with
/// `run_stopped_by_limit`, and raising the Limit clears it (ADRs 0031, 0041,
/// 0092; issue #1009).
///
/// Covers: `story:12-58`
#[test]
fn browser_time_during_waiting_pause_counts_and_limit_replaces_pause_with_run_stopped_by_limit() {
    let home = tempfile::tempdir().unwrap();
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("CertifiedFakeCdp WebSocket starts");
    live_runtime().block_on(async {
        let clock = Clock::system();
        let launcher = Launcher::cdp_endpoint(fake.url(), None);
        let (page_contrib, _pages) =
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

            let set_limit = client
                .call(
                    "usage.set",
                    &json!({
                        "scope": "person",
                        "usage_kind": "browser_time",
                        "amount": 1_500,
                    }),
                )
                .await;
            assert!(set_limit.get("result").is_some(), "{set_limit}");
            assert_eq!(set_limit["result"]["limit"]["must_understand"], json!(true));

            let started = client
                .call(
                    "run.start",
                    &json!({ "run_id": "pause-bt", "settings": { "browser": { "headless": false } } }),
                )
                .await;
            assert!(started.get("result").is_some(), "{started}");
            let opened = client
                .call("run.new_page", &json!({ "run_id": "pause-bt" }))
                .await;
            assert!(opened.get("result").is_some(), "{opened}");
            let page_id = opened["result"]["page_id"].as_str().unwrap().to_owned();

            // Send `page.pause` in flight on the single attached connection,
            // then poll `needs_you.list` on the same connection while it waits.
            let pause_id_req = client
                .send_call(
                    "page.pause",
                    &json!({
                        "page_id": page_id,
                        "reason": "wait until browser_time limit",
                        "timeout": 8_000,
                    }),
                )
                .await;

            let mut seen_human_pause = false;
            let mut pause_reply = None;
            for _ in 0..100 {
                let list_id = client
                    .send_call("needs_you.list", &json!({ "kinds": ["human_pause"] }))
                    .await;
                loop {
                    let msg = client.read_message().await;
                    if msg.get("id") == Some(&json!(pause_id_req)) {
                        pause_reply = Some(msg);
                    } else if msg.get("id") == Some(&json!(list_id)) {
                        if msg["result"]["items"]
                            .as_array()
                            .is_some_and(|arr| !arr.is_empty())
                        {
                            seen_human_pause = true;
                        }
                        break;
                    }
                }
                if seen_human_pause || pause_reply.is_some() {
                    break;
                }
                clock.sleep(Duration::from_millis(20)).await;
            }
            assert!(seen_human_pause, "expected active human_pause item");

            // Now wait for `page.pause` to end from the `browser_time` Limit.
            let pause_reply = match pause_reply {
                Some(reply) => reply,
                None => loop {
                    let msg = client.read_message().await;
                    if msg.get("id") == Some(&json!(pause_id_req)) {
                        break msg;
                    }
                },
            };
            assert_eq!(
                pause_reply["error"]["data"]["code"],
                json!("limit_reached"),
                "expected waiting pause to stop with limit_reached, got {pause_reply}"
            );
            assert_eq!(
                pause_reply["error"]["data"]["usage_kind"],
                json!("browser_time"),
                "{pause_reply}"
            );

            // Wait until "Needs you" replaces `human_pause` with `run_stopped_by_limit`.
            let mut stopped_item = None;
            let mut last_listed = Value::Null;
            for _ in 0..100 {
                let listed = client
                    .call(
                        "needs_you.list",
                        &json!({ "kinds": ["human_pause", "run_stopped_by_limit"] }),
                    )
                    .await;
                let items = listed["result"]["items"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let has_pause = items.iter().any(|i| i["kind"] == json!("human_pause"));
                let stopped = items
                    .iter()
                    .find(|i| {
                        i["kind"] == json!("run_stopped_by_limit") && i["run"] == json!("pause-bt")
                    })
                    .cloned();
                last_listed = listed;
                if !has_pause && let Some(item) = stopped {
                    stopped_item = Some(item);
                    break;
                }
                clock.sleep(Duration::from_millis(50)).await;
            }
            let Some(stopped_item) = stopped_item else {
                let all_needs_you = client.call("needs_you.list", &json!({})).await;
                let runs = client.call("run.list", &json!({})).await;
                let limits = client.call("usage.list", &json!({})).await;
                panic!(
                    "expected human_pause to be replaced by run_stopped_by_limit in needs_you.list; last={last_listed}; all={all_needs_you}; runs={runs}; limits={limits}"
                );
            };
            assert_eq!(
                stopped_item["details"]["limit"]["usage_kind"],
                json!("browser_time"),
                "{stopped_item}"
            );

            // Browser time spent during the waiting pause was counted on the Run.
            let usage = client
                .call("run.usage", &json!({ "run_id": "pause-bt" }))
                .await;
            let browser_time = usage["result"]["browser_time"].as_u64().unwrap_or(0);
            assert!(
                browser_time >= 1_000,
                "expected >= 1_000 ms browser_time counted during pause, got {usage}"
            );

            // Raising the Limit clears `run_stopped_by_limit` from "Needs you".
            let raised = client
                .call(
                    "usage.raise",
                    &json!({
                        "scope": "person",
                        "usage_kind": "browser_time",
                        "amount": 60_000,
                    }),
                )
                .await;
            assert!(raised.get("result").is_some(), "{raised}");

            let mut cleared = false;
            for _ in 0..100 {
                let listed = client
                    .call(
                        "needs_you.list",
                        &json!({ "kinds": ["run_stopped_by_limit"] }),
                    )
                    .await;
                let still = listed["result"]["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|i| i["run"] == json!("pause-bt"));
                if !still {
                    cleared = true;
                    break;
                }
                clock.sleep(Duration::from_millis(50)).await;
            }
            assert!(
                cleared,
                "expected run_stopped_by_limit to leave needs_you.list after usage.raise"
            );

            client.close().await;
        };

        let mut env: BTreeMap<OsString, OsString> = BTreeMap::new();
        env.insert(OsString::from("USER"), OsString::from("tester"));
        let dependencies = Dependencies {
            environment: env,
            keychain: Keychain::absent(),
            home: Home::new(home.path().to_path_buf()),
            clock,
            entropy: Entropy::seeded(1009),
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

/// Runs an attached Collie engine backed by [`CertifiedFakeCdpWs`] alongside an
/// async test `driver`.
fn run_with_fake_cdp<F, Fut>(seed: u64, driver: F)
where
    F: FnOnce(transport::InMemoryDialer, Clock) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let home = tempfile::tempdir().unwrap();
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("CertifiedFakeCdp WebSocket starts");
    live_runtime().block_on(async {
        let clock = Clock::system();
        let launcher = Launcher::cdp_endpoint(fake.url(), None);
        let (page_contrib, _pages) =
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
        let mut env: BTreeMap<OsString, OsString> = BTreeMap::new();
        env.insert(OsString::from("USER"), OsString::from("tester"));
        let dependencies = Dependencies {
            environment: env,
            keychain: Keychain::absent(),
            home: Home::new(home.path().to_path_buf()),
            clock,
            entropy: Entropy::seeded(seed),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: PolitenessOptions::default(),
        };
        let (ended, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            driver(dialer, clock),
        );
        ended.expect("engine ended cleanly");
    });
    fake.shutdown();
}

/// A `browser_time` Limit that falls between whole-second billing ticks (e.g.
/// 1,500 ms) drains its remaining room to `left == 0` when reached, records
/// the 100 % `limit_reached` "Needs you" item, and refuses a second Run until
/// a person raises the Limit (ADR 0041; issue #1009).
///
/// Covers: `story:12-58`
#[test]
fn browser_time_limit_between_ticks_drains_left_to_zero_records_needs_you_and_blocks_restart() {
    run_with_fake_cdp(1010, |dialer, clock| async move {
        let mut client = Client::connect(&dialer, "cli").await;
        let set_limit = client
            .call(
                "usage.set",
                &json!({
                    "scope": "person",
                    "usage_kind": "browser_time",
                    "amount": 1_500,
                }),
            )
            .await;
        assert!(set_limit.get("result").is_some(), "{set_limit}");

        let started = client
            .call(
                "run.start",
                &json!({ "run_id": "pause-bt-drain", "settings": { "browser": { "headless": false } } }),
            )
            .await;
        assert!(started.get("result").is_some(), "{started}");
        let opened = client
            .call("run.new_page", &json!({ "run_id": "pause-bt-drain" }))
            .await;
        assert!(opened.get("result").is_some(), "{opened}");
        let page_id = opened["result"]["page_id"].as_str().unwrap().to_owned();

        let pause_reply = client
            .call(
                "page.pause",
                &json!({
                    "page_id": page_id,
                    "reason": "wait until 1500ms browser_time limit drains",
                    "timeout": 8_000,
                }),
            )
            .await;
        assert_eq!(
            pause_reply["error"]["data"]["code"],
            json!("limit_reached"),
            "{pause_reply}"
        );

        let mut stopped = false;
        for _ in 0..100 {
            let listed = client
                .call(
                    "needs_you.list",
                    &json!({ "kinds": ["run_stopped_by_limit"] }),
                )
                .await;
            if listed["result"]["items"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|item| item["run"] == json!("pause-bt-drain"))
            {
                stopped = true;
                break;
            }
            clock.sleep(Duration::from_millis(50)).await;
        }
        assert!(stopped, "expected run_stopped_by_limit for pause-bt-drain");

        let limits = client.call("usage.list", &json!({})).await;
        let bt = limits["result"]["limits"]
            .as_array()
            .expect("limits array")
            .iter()
            .find(|entry| entry["limit"]["usage_kind"] == json!("browser_time"))
            .expect("browser_time limit entry");
        assert_eq!(
            (&bt["charged"], &bt["left"]),
            (&json!(1_500), &json!(0)),
            "expected 1,500 ms Limit fully drained to left=0: {limits}"
        );

        let reached = client
            .call("needs_you.list", &json!({ "kinds": ["limit_reached"] }))
            .await;
        assert!(
            reached["result"]["items"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|item| item["details"]["limit"]["usage_kind"] == json!("browser_time")),
            "expected 100% limit_reached NeedsYou item for browser_time: {reached}"
        );

        let run2 = client
            .call("run.start", &json!({ "run_id": "pause-bt-drain-2" }))
            .await;
        assert_eq!(
            run2["error"]["data"]["code"],
            json!("limit_reached"),
            "second Run must be refused before usage.raise: {run2}"
        );

        let raised = client
            .call(
                "usage.raise",
                &json!({
                    "scope": "person",
                    "usage_kind": "browser_time",
                    "amount": 60_000,
                }),
            )
            .await;
        assert!(raised.get("result").is_some(), "{raised}");
        let run2_after = client
            .call("run.start", &json!({ "run_id": "pause-bt-drain-2" }))
            .await;
        assert!(
            run2_after.get("result").is_some(),
            "second Run should start after usage.raise: {run2_after}"
        );
        let _ = client
            .call("run.finish", &json!({ "run_id": "pause-bt-drain-2" }))
            .await;
        client.close().await;
    });
}

/// An approval `human_pause` (such as MCP `session.save_identity`) ends with
/// `limit_reached` and leaves "Needs you" when a `browser_time` Limit stops
/// its Run, leaving only `run_stopped_by_limit` (ADRs 0031, 0041, 0056;
/// issue #1009).
///
/// Covers: `story:12-58`
#[test]
fn approval_human_pause_stops_with_limit_reached_and_leaves_needs_you_when_browser_time_limit_hits()
{
    run_with_fake_cdp(1011, |dialer, clock| async move {
        let mut client = Client::connect(&dialer, "mcp").await;
        let set_limit = client
            .call(
                "usage.set",
                &json!({
                    "scope": "person",
                    "usage_kind": "browser_time",
                    "amount": 1_500,
                }),
            )
            .await;
        assert!(set_limit.get("result").is_some(), "{set_limit}");

        let started = client
            .call(
                "run.start",
                &json!({ "run_id": "approval-bt", "settings": { "browser": { "headless": false } } }),
            )
            .await;
        assert!(started.get("result").is_some(), "{started}");
        let opened = client
            .call("run.new_page", &json!({ "run_id": "approval-bt" }))
            .await;
        assert!(opened.get("result").is_some(), "{opened}");
        let session_id = opened["result"]["session_id"].as_str().unwrap().to_owned();

        let save_req_id = client
            .send_call(
                "session.save_identity",
                &json!({ "session_id": session_id, "name": "acct" }),
            )
            .await;

        let mut seen_approval_pause = false;
        let mut save_reply = None;
        for _ in 0..100 {
            let list_id = client
                .send_call("needs_you.list", &json!({ "kinds": ["human_pause"] }))
                .await;
            loop {
                let msg = client.read_message().await;
                if msg.get("id") == Some(&json!(save_req_id)) {
                    save_reply = Some(msg);
                } else if msg.get("id") == Some(&json!(list_id)) {
                    if msg["result"]["items"]
                        .as_array()
                        .is_some_and(|arr| arr.iter().any(|i| i["run"] == json!("approval-bt")))
                    {
                        seen_approval_pause = true;
                    }
                    break;
                }
            }
            if seen_approval_pause || save_reply.is_some() {
                break;
            }
            clock.sleep(Duration::from_millis(20)).await;
        }
        assert!(seen_approval_pause, "expected active approval human_pause");

        let save_reply = match save_reply {
            Some(reply) => reply,
            None => tokio::time::timeout(Duration::from_secs(6), async {
                loop {
                    let msg = client.read_message().await;
                    if msg.get("id") == Some(&json!(save_req_id)) {
                        break msg;
                    }
                }
            })
            .await
            .expect("session.save_identity approval pause must not hang after Limit stop"),
        };
        assert_eq!(
            save_reply["error"]["data"]["code"],
            json!("limit_reached"),
            "expected approval pause to fail with limit_reached: {save_reply}"
        );
        assert_eq!(
            save_reply["error"]["data"]["usage_kind"],
            json!("browser_time"),
            "{save_reply}"
        );

        let mut replaced = false;
        let mut last_listed = Value::Null;
        for _ in 0..100 {
            let listed = client
                .call(
                    "needs_you.list",
                    &json!({ "kinds": ["human_pause", "run_stopped_by_limit"] }),
                )
                .await;
            let items = listed["result"]["items"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let has_pause = items.iter().any(|i| i["kind"] == json!("human_pause"));
            let has_stopped = items.iter().any(|i| {
                i["kind"] == json!("run_stopped_by_limit") && i["run"] == json!("approval-bt")
            });
            last_listed = listed;
            if !has_pause && has_stopped {
                replaced = true;
                break;
            }
            clock.sleep(Duration::from_millis(50)).await;
        }
        assert!(
            replaced,
            "expected approval human_pause to be replaced by run_stopped_by_limit: {last_listed}"
        );

        client.close().await;
    });
}
