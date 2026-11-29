//! Daemon groups from the client (ADR 0055; issue 1358): the
//! `daemon-group-client` client conformance case played against the Scripted
//! engine in WebSocket mode.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::process::Stdio;

use goodfetch_collie_client::transport::{Endpoint, ExposedDaemon, Network};
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime, ErrorCode};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::catalog::{ErrorGroup, PROTOCOL_VERSION, Product};
use goodfetch_protocol::connection::HelloParams;
use goodfetch_test_support::{Process, TestEnv, Tool, case_logs, reported_address, tools};
use serde_json::{Value, json};

use crate::scripted_daemon::daemon_hello;

const RUN_ID: &str = "01ke6p4ym0j8x3v5wq2rtbn7hc";

fn hello_reply(instance: &str) -> Value {
    json!({
        "protocol_version": PROTOCOL_VERSION.to_string(),
        "product": "collie",
        "product_version": env!("CARGO_PKG_VERSION"),
        "engine_instance": instance,
    })
}

fn run_moved_error(owner: &str, advertise_url: &str) -> Value {
    json!({
        "code": -32006,
        "message": format!("Run `{RUN_ID}` moved to Group member `{owner}`."),
        "data": {
            "code": "run_moved",
            "group": "unavailable",
            "retryable": true,
            "run_id": RUN_ID,
            "owner": owner,
            "advertise_url": advertise_url,
        }
    })
}

fn lead_unreachable_error() -> Value {
    json!({
        "code": -32006,
        "message": "The Daemon group's Lead Daemon cannot be reached.",
        "data": {
            "code": "lead_unreachable",
            "group": "unavailable",
            "retryable": true,
        }
    })
}

fn member_b1_script(hello_json: &Value) -> Value {
    json!({
        "description": "Group member B1 serves redirected run.progress with lead_unreachable warning.",
        "steps": [
            { "expect": { "method": "hello", "params": hello_json } },
            { "reply": { "result": hello_reply("member-b1") } },
            { "expect": { "method": "run.progress", "params": { "run_id": RUN_ID } } },
            {
                "reply": {
                    "result": {
                        "run_id": RUN_ID,
                        "position": 1,
                        "at": "2026-11-29T12:00:00Z",
                        "lifecycle": "running",
                        "writer": "live",
                        "epoch": 1,
                        "pauses": [],
                        "warning": {
                            "code": "lead_unreachable",
                            "message": "The Daemon group's Lead Daemon cannot be reached."
                        },
                        "last": true
                    }
                }
            }
        ]
    })
}

fn member_b2_script(hello_json: &Value) -> Value {
    json!({
        "description": "Group member B2 answers a second run_moved redirect.",
        "steps": [
            { "expect": { "method": "hello", "params": hello_json } },
            { "reply": { "result": hello_reply("member-b2") } },
            { "expect": { "method": "run.progress", "params": { "run_id": RUN_ID } } },
            { "reply": { "error": run_moved_error("member-c", "ws://127.0.0.1:1") } }
        ]
    })
}

fn member_a_script(hello_json: &Value, url_b1: &str, url_b2: &str) -> Value {
    json!({
        "description": "Group member A pins group_member, redirects run_moved, and raises lead_unreachable.",
        "steps": [
            { "expect": { "method": "hello", "params": hello_json } },
            { "reply": { "result": hello_reply("member-a") } },
            { "expect": { "method": "run.start", "params": { "group_member": "member-a" } } },
            {
                "reply": {
                    "result": {
                        "run_id": RUN_ID,
                        "started_as": "new",
                        "lifecycle": "running",
                        "needs": "collie"
                    }
                }
            },
            { "expect": { "method": "run.progress", "params": { "run_id": RUN_ID } } },
            { "reply": { "error": run_moved_error("member-b", url_b1) } },
            { "expect": { "method": "run.progress", "params": { "run_id": RUN_ID } } },
            { "reply": { "error": run_moved_error("member-b", url_b2) } },
            { "expect": { "method": "run.start", "params": { "group_member": "member-a" } } },
            { "reply": { "error": lead_unreachable_error() } },
            { "expect": { "method": "run.abort", "params": { "run_id": RUN_ID } } },
            {
                "reply": {
                    "result": {
                        "run_id": RUN_ID,
                        "lifecycle": "stopped",
                        "verdict": "verified",
                        "completeness": "complete",
                        "started_at": "2026-11-29T12:00:00Z",
                        "ended_at": "2026-11-29T12:00:01Z",
                        "usage": {
                            "model": {
                                "calls": 0,
                                "tokens": 0,
                                "input_tokens": 0,
                                "cache_read_tokens": 0,
                                "cache_write_tokens": 0,
                                "output_tokens": 0,
                                "reasoning_tokens": 0,
                                "price": null
                            },
                            "browser_time": 0,
                            "proxy_bytes": 0,
                            "requests": 0
                        }
                    }
                }
            }
        ]
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "the test writes its temporary script file before any async worker runs"
)]
fn start_ws_scripted(env: &TestEnv, name: &str, script: &Value) -> (Process, Endpoint, String) {
    let path = env.folder().join(name);
    std::fs::write(&path, serde_json::to_vec(script).unwrap()).unwrap();
    let scripted = tools()
        .unwrap()
        .path(Tool::ScriptedEngine)
        .unwrap()
        .to_owned();
    let mut command = env.process_command(scripted);
    command
        .arg("--script")
        .arg(&path)
        .args(["--mode", "websocket", "--subprotocol"])
        .arg(PROTOCOL_VERSION.websocket_subprotocol())
        .stderr(Stdio::null());
    let process = env.spawn(&mut command).unwrap();
    let reported = reported_address(&mut process.child()).unwrap();
    let parsed: std::net::SocketAddr = reported.address.parse().unwrap();
    let ws_url = format!("ws://{}", reported.address);
    let endpoint = Endpoint::Exposed(ExposedDaemon {
        host: parsed.ip().to_string(),
        port: parsed.port(),
        authority: reported.address,
        tls: false,
        ca_file: None,
    });
    (process, endpoint, ws_url)
}

/// The `daemon-group-client` client conformance case (ADR 0055, issue 1358):
/// `.group_member()` pins a Run on the wire, `run_moved` follows
/// `advertise_url` once (carrying `lead_unreachable` in `progress().warning`),
/// a second `run_moved` redirect raises `run_moved`, and a call needing an
/// unreachable lead raises `lead_unreachable` (retryable, `Unavailable`).
///
/// Covers: story:11-133, error:run_moved, error:lead_unreachable
#[test]
fn daemon_group_client_follows_run_moved_once_pins_member_and_surfaces_lead_unreachable() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "daemon-group-client",
        RustMode::Daemon,
    )
    .unwrap();
    let env = TestEnv::new();
    let runtime = goodfetch_test_support::real_time_runtime();
    let hello: HelloParams = daemon_hello();
    let hello_json = serde_json::to_value(&hello).unwrap();

    let (proc_b1, _ep_b1, url_b1) =
        start_ws_scripted(&env, "member-b1.json", &member_b1_script(&hello_json));
    let (proc_b2, _ep_b2, url_b2) =
        start_ws_scripted(&env, "member-b2.json", &member_b2_script(&hello_json));
    let (proc_a, ep_a, _url_a) = start_ws_scripted(
        &env,
        "member-a.json",
        &member_a_script(&hello_json, &url_b1, &url_b2),
    );

    runtime.block_on(async move {
        let (connection, _) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &Network::Os,
            &ep_a,
            hello,
        )
        .await
        .expect("connect to member A");

        let run = connection
            .start()
            .group_member("member-a")
            .await
            .expect("pinned start succeeds");
        assert_eq!(run.id().as_str(), RUN_ID);

        let mut stream = run.progress();
        let progress = stream
            .next()
            .await
            .expect("progress stream yields one item")
            .expect("redirected progress succeeds");
        let warning = progress
            .warning
            .as_ref()
            .expect("progress carries lead_unreachable warning");
        assert_eq!(warning.code, "lead_unreachable");
        assert!(warning.message.contains("Lead Daemon"));

        let mut second_stream = run.progress();
        let moved = second_stream
            .next()
            .await
            .expect("second progress stream yields error")
            .expect_err("second redirect must raise run_moved");
        assert_eq!(moved.code(), ErrorCode::RUN_MOVED);
        assert_eq!(moved.group(), ErrorGroup::Unavailable);
        assert!(moved.retryable());

        let lead_err = connection
            .start()
            .group_member("member-a")
            .await
            .expect_err("start needing unreachable lead must raise lead_unreachable");
        assert_eq!(lead_err.code(), ErrorCode::LEAD_UNREACHABLE);
        assert_eq!(lead_err.group(), ErrorGroup::Unavailable);
        assert!(lead_err.retryable());

        connection.close().await.expect("clean close");
    });

    assert!(proc_b1.child().wait().unwrap().success());
    assert!(proc_b2.child().wait().unwrap().success());
    assert!(proc_a.child().wait().unwrap().success());
    let _ = Product::Collie;
}
