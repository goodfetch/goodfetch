//! Daemon groups from the client (ADR 0055; issue 1358): the
//! `daemon-group-client` client conformance case and streaming `run_moved`
//! redirect played against the Scripted engine in WebSocket mode.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use goodfetch_collie_client::transport::Network;
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime, ErrorCode};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::catalog::ErrorGroup;
use goodfetch_protocol::connection::HelloParams;
use goodfetch_test_support::{TestEnv, case_logs, engine_script};
use serde_json::{Value, json};

use crate::scripted_daemon::{daemon_hello, ws_scripted_daemon};

const RUN_ID: &str = "01ke6p4ym0j8x3v5wq2rtbn7hc";
const PLACEHOLDER_B1: &str = "ws://127.0.0.1:10001";
const PLACEHOLDER_B2: &str = "ws://127.0.0.1:10002";

/// Loads a corpus script under `test-support/fixtures/engine-scripts/`,
/// substituting this crate's `hello` params, shifting TypeScript's 0-based
/// call IDs to Rust's 1-based IDs, and replacing dynamic `advertise_url`
/// placeholders.
#[expect(
    clippy::disallowed_methods,
    reason = "the test reads the corpus's script before any async worker runs"
)]
fn load_script(script: &str, hello: &HelloParams, replacements: &[(&str, &str)]) -> Value {
    let mut text = std::fs::read_to_string(engine_script(script)).unwrap();
    for (from, to) in replacements {
        text = text.replace(from, to);
    }
    let mut played: Value = serde_json::from_str(&text).unwrap();
    for step in played["steps"].as_array_mut().unwrap() {
        if step.pointer("/expect/method") == Some(&json!("hello")) {
            step["expect"]["params"] = serde_json::to_value(hello).unwrap();
        }
        for named in ["/expect/params/id", "/send/notification/params/id"] {
            if let Some(Value::Number(id)) = step.pointer_mut(named) {
                *id = (id.as_u64().unwrap() + 1).into();
            }
        }
    }
    played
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

    let (proc_b1, _ep_b1, url_b1) = ws_scripted_daemon(
        &env,
        "member-b1.json",
        &load_script("daemon/group-member-b1.json", &hello, &[]),
    );
    let (proc_b2, _ep_b2, url_b2) = ws_scripted_daemon(
        &env,
        "member-b2.json",
        &load_script("daemon/group-member-b2.json", &hello, &[]),
    );
    let (proc_a, ep_a, _url_a) = ws_scripted_daemon(
        &env,
        "member-a.json",
        &load_script(
            "daemon/group-member-a.json",
            &hello,
            &[(PLACEHOLDER_B1, &url_b1), (PLACEHOLDER_B2, &url_b2)],
        ),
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
}

/// Streaming calls (`ClientConnection::stream` via `key_value_store().keys()`)
/// follow a `run_moved` redirect once, re-granting credits on the redirected
/// member, and raise `run_moved` on a second redirect (ADR 0055, issue 1358).
///
/// Covers: story:11-133, error:run_moved
#[test]
fn daemon_group_stream_follows_run_moved_once_and_raises_on_second() {
    let env = TestEnv::new();
    let runtime = goodfetch_test_support::real_time_runtime();
    let hello: HelloParams = daemon_hello();

    let (proc_b1, _ep_b1, url_b1) = ws_scripted_daemon(
        &env,
        "stream-b1.json",
        &load_script("daemon/group-stream-member-b1.json", &hello, &[]),
    );
    let (proc_b2, _ep_b2, url_b2) = ws_scripted_daemon(
        &env,
        "stream-b2.json",
        &load_script("daemon/group-stream-member-b2.json", &hello, &[]),
    );
    let (proc_a, ep_a, _url_a) = ws_scripted_daemon(
        &env,
        "stream-a.json",
        &load_script(
            "daemon/group-stream-member-a.json",
            &hello,
            &[(PLACEHOLDER_B1, &url_b1), (PLACEHOLDER_B2, &url_b2)],
        ),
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

        let run = connection.start().await.expect("start succeeds");

        let mut keys = run.key_value_store().keys(None);
        let mut read = Vec::new();
        while let Some(item) = keys.next().await {
            read.push(item.expect("redirected stream item succeeds"));
        }
        assert_eq!(read, vec!["alpha", "beta"]);

        let mut second = run.key_value_store().keys(None);
        let moved = second
            .next()
            .await
            .expect("second stream yields error")
            .expect_err("second stream redirect must raise run_moved");
        assert_eq!(moved.code(), ErrorCode::RUN_MOVED);
        assert_eq!(moved.group(), ErrorGroup::Unavailable);
        assert!(moved.retryable());

        connection.close().await.expect("clean close");
    });

    assert!(proc_b1.child().wait().unwrap().success());
    assert!(proc_b2.child().wait().unwrap().success());
    assert!(proc_a.child().wait().unwrap().success());
}
