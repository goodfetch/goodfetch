//! No telemetry across SDK, CLI and MCP surfaces (ADRs 0043 and 0101; P13;
//! issue 1415).
//!
//! Runs a full Rust SDK run, a CLI run and an MCP `browser`-profile session
//! against a local Proving ground and verifies every HTTP request recorded by
//! the Proving ground went exclusively to the configured target page's host.
//! In CI (Pre-merge and Release, #135), this test executes under
//! `ci/egress/egress.sh deny` with the Egress canary, so any outbound
//! connection beyond loopback fails the job immediately.
#![expect(
    clippy::disallowed_methods,
    reason = "integration test spawns the Collie MCP server over stdio"
)]

use std::collections::BTreeSet;
use std::io::Write as _;
use std::process::Stdio;
use std::time::Duration;

use goodfetch_collie::{Collie, ConnectOptions};
use goodfetch_protocol::page::{Asked, FormatsRequest};
use goodfetch_protocol::run::Lifecycle;
use goodfetch_test_support::{
    ProvingGround, ReceivedRequests, StrictStdout, TestEnv, browser_cache_in_home, cli,
    real_time_runtime,
};
use serde_json::{Value, json};

use crate::COLLIE;
use crate::daemon::StopsTheDaemon;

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

fn send_mcp(stdin: &mut std::process::ChildStdin, value: &Value) {
    let mut bytes = serde_json::to_vec(value).unwrap();
    bytes.push(b'\n');
    stdin.write_all(&bytes).unwrap();
    stdin.flush().unwrap();
}

fn call_mcp_tool(
    stdin: &mut std::process::ChildStdin,
    stdout: &mut StrictStdout,
    id: i64,
    name: &str,
    arguments: &Value,
) -> Value {
    send_mcp(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        }),
    );
    let reply = stdout.try_next().unwrap().unwrap();
    assert_eq!(reply["id"], id, "{name}: {reply}");
    assert_ne!(reply["result"]["isError"], json!(true), "{name}: {reply}");
    reply["result"]["structuredContent"].clone()
}

fn run_mcp_drive(env: &TestEnv, url: &str) {
    let mut command = std::process::Command::new(COLLIE);
    command
        .env_clear()
        .envs(env.env_os())
        .args(["mcp", "--profile", "browser", "--attached"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let process = env.spawn(&mut command).unwrap();
    let mut stdout = StrictStdout::of(&process)
        .unwrap()
        .within(Duration::from_secs(30));
    let mut stdin = process.child().stdin.take().unwrap();

    send_mcp(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "no-telemetry-mcp", "version": "1.0.0" }
            }
        }),
    );
    assert_eq!(stdout.try_next().unwrap().unwrap()["id"], 1);
    send_mcp(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );

    let run = call_mcp_tool(&mut stdin, &mut stdout, 2, "run_start", &json!({}));
    let run_id = run["run_id"].as_str().unwrap().to_owned();
    let session = call_mcp_tool(
        &mut stdin,
        &mut stdout,
        3,
        "run_new_session",
        &json!({ "run_id": run_id }),
    );
    let session_id = session["session_id"].as_str().unwrap().to_owned();
    let page = call_mcp_tool(
        &mut stdin,
        &mut stdout,
        4,
        "session_new_page",
        &json!({ "session_id": session_id }),
    );
    let page_id = page["page_id"].as_str().unwrap().to_owned();
    let _goto = call_mcp_tool(
        &mut stdin,
        &mut stdout,
        5,
        "page_goto",
        &json!({ "page_id": page_id, "url": url }),
    );
    let formats = call_mcp_tool(
        &mut stdin,
        &mut stdout,
        6,
        "page_formats",
        &json!({ "page_id": page_id, "formats": { "text": true } }),
    );
    assert!(formats["text"].as_str().is_some_and(|t| !t.is_empty()));
    let finished = call_mcp_tool(
        &mut stdin,
        &mut stdout,
        7,
        "run_finish",
        &json!({ "run_id": run_id }),
    );
    assert_eq!(finished["lifecycle"], "finished");

    drop(stdin);
    assert!(process.child().wait().unwrap().success());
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
