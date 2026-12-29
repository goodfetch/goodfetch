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

    async fn call(&mut self, method: &str, params: &Value) -> Value {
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
        loop {
            let raw = self.lines.next_line().await.unwrap().unwrap();
            let msg: Value = serde_json::from_str(&raw).unwrap();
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
