//! No telemetry across SDK, CLI and MCP surfaces (ADRs 0043 and 0101; P13;
//! issue 1415).
//!
//! Runs a full Rust SDK run, a CLI run and an MCP `browser`-profile session
//! against a local Proving ground and verifies every HTTP request recorded by
//! the Proving ground went exclusively to the configured target page's host.
//! In CI (Pre-merge and Release, #135), this test executes under
//! `ci/egress/egress.sh deny` with the Egress canary, so any outbound
//! connection beyond loopback fails the job immediately.

use std::collections::BTreeSet;

use goodfetch_collie::{Collie, ConnectOptions};
use goodfetch_protocol::page::{Asked, FormatsRequest};
use goodfetch_protocol::run::Lifecycle;
use goodfetch_test_support::{
    ProvingGround, ReceivedRequests, TestEnv, browser_cache_in_home, cli, real_time_runtime,
};
use serde_json::Value;

use crate::COLLIE;
use crate::daemon::StopsTheDaemon;
use crate::mcp_stdio::McpStdioSession;

const SEED: u64 = 14150;
const TASK: &str = "catalog/2";

fn host_of(url: &str) -> String {
    let authority = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = authority.split('/').next().unwrap_or(authority);
    authority.split(':').next().unwrap_or(authority).to_owned()
}

fn run_sdk_drive(env: &TestEnv, url: &str) {
    let runtime = real_time_runtime();
    runtime.block_on(async {
        let collie = Collie::connect(ConnectOptions::default().environment(env.env_os()))
            .await
            .unwrap();
        let run = collie.start().await.unwrap();
        let page = run.new_page().await.unwrap();
        let response = page.goto(url).await.unwrap().expect("navigation response");
        assert_eq!(response.status(), 200);
        let formats = page
            .formats(FormatsRequest {
                text: Some(Asked),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(formats.text.as_deref().is_some_and(|t| !t.is_empty()));
        let report = run.finish().await.unwrap();
        assert_eq!(report.lifecycle, Lifecycle::Finished);
        collie.close().await.unwrap();
    });
}

fn run_cli_drive(env: &TestEnv, url: &str) {
    let _stops = StopsTheDaemon::of(env, COLLIE);
    let started = cli(env, COLLIE)
        .args(["run", "start", "--run-id", "no-telemetry-cli", "--json"])
        .run()
        .unwrap();
    assert_eq!(started.exit, Some(0), "{started}");

    let page_out = cli(env, COLLIE)
        .args(["run", "new-page", "no-telemetry-cli", "--json"])
        .run()
        .unwrap();
    assert_eq!(page_out.exit, Some(0), "{page_out}");
    let page_json: Value = serde_json::from_str(&page_out.stdout).unwrap();
    let page_id = page_json["page_id"].as_str().unwrap();

    let goto = cli(env, COLLIE)
        .args(["page", "goto", page_id, "--url", url, "--json"])
        .run()
        .unwrap();
    assert_eq!(goto.exit, Some(0), "{goto}");

    let text = cli(env, COLLIE)
        .args([
            "page",
            "formats",
            page_id,
            "--formats",
            r#"{"text":true}"#,
            "--json",
        ])
        .run()
        .unwrap();
    assert_eq!(text.exit, Some(0), "{text}");

    let finished = cli(env, COLLIE)
        .args(["run", "finish", "no-telemetry-cli", "--json"])
        .run()
        .unwrap();
    assert_eq!(finished.exit, Some(0), "{finished}");
}

fn run_mcp_drive(env: &TestEnv, url: &str) {
    let mut session = McpStdioSession::start(env, "no-telemetry-mcp", None);
    session.drive_browser_page(url);
    session.finish();
}

/// A full SDK run, a CLI run and an MCP session send nothing beyond loopback
/// traffic to the engine and the target page itself: no telemetry, no update
/// check, no third-party endpoint. Under CI's outbound-traffic deny with a
/// canary (#135), any non-loopback connection fails the job.
///
/// Covers: story:11-14
#[test]
fn sdk_cli_and_mcp_send_nothing_but_loopback_traffic_to_engine_and_target() {
    let env = TestEnv::new();
    browser_cache_in_home(&env).unwrap();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let config = format!(
        "daemon.idle_timeout = 60000\n{}",
        proving_ground.description().reaching()
    );
    env.user_configuration(&config);
    let url = proving_ground.start_url(TASK).unwrap();
    let expected_host = host_of(&url);

    run_sdk_drive(&env, &url);
    run_cli_drive(&env, &url);
    run_mcp_drive(&env, &url);

    let observations = proving_ground.observations().unwrap();
    let seen_hosts: BTreeSet<String> = ReceivedRequests::of(&observations)
        .every()
        .map(|req| req.host.clone())
        .collect();
    assert_eq!(
        seen_hosts,
        BTreeSet::from([expected_host]),
        "SDK, CLI and MCP must send no telemetry or third-party traffic"
    );
}
