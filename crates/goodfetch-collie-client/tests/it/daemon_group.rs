//! Daemon groups from the client (ADR 0055; issue 1358): the
//! `daemon-group-client` client conformance case, streaming `run_moved`
//! redirect played against the Scripted engine in WebSocket mode, and
//! paused-clock in-memory integration tests for first-dispatched timeout
//! preservation, Client-kept wall budgets, and Run-scoped `StreamRedirect`.
#![expect(
    clippy::disallowed_types,
    reason = "integration test harness outside the engine (ADR 0060)"
)]

use std::collections::VecDeque;
use std::future::{Future, IntoFuture as _};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use data_encoding::BASE64;
use goodfetch_collie_client::transport::{Dial, Endpoint, ExposedDaemon, Link, Network};
use goodfetch_collie_client::{
    ClientConnection, ConnectTimeout, ConnectionRuntime, ErrorCode, ListenerQueue, events,
};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::catalog::ErrorGroup;
use goodfetch_protocol::connection::HelloParams;
use goodfetch_protocol::engine::ENGINE_INFO;
use goodfetch_protocol::events::EVENTS_SUBSCRIBE;
use goodfetch_protocol::page::PAGE_GOTO;
use goodfetch_test_support::{TestEnv, case_logs, engine_script};
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
};
use tokio::sync::{Notify, oneshot};

use crate::connection::hello;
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
/// Covers: `story:11-133`, `error:run_moved`, `error:lead_unreachable`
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
/// Covers: `story:11-133`, `error:run_moved`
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

type PeerLines = Lines<BufReader<ReadHalf<DuplexStream>>>;
type PeerWriter = WriteHalf<DuplexStream>;

enum DialStep {
    Accept(oneshot::Sender<(PeerLines, PeerWriter)>),
    Hang(Arc<Notify>),
}

struct MultiDial {
    dials: Arc<AtomicUsize>,
    steps: Arc<std::sync::Mutex<VecDeque<DialStep>>>,
}

impl MultiDial {
    fn network(steps: Vec<DialStep>) -> (Network, Arc<AtomicUsize>) {
        let dials = Arc::new(AtomicUsize::new(0));
        let dial = Self {
            dials: Arc::clone(&dials),
            steps: Arc::new(std::sync::Mutex::new(VecDeque::from(steps))),
        };
        (Network::in_memory(dial), dials)
    }
}

impl Dial for MultiDial {
    fn dial(&self) -> Pin<Box<dyn Future<Output = std::io::Result<Link>> + Send + '_>> {
        self.dials.fetch_add(1, Ordering::AcqRel);
        let step = self.steps.lock().unwrap().pop_front();
        Box::pin(async move {
            match step {
                Some(DialStep::Accept(tx)) => {
                    let (client_io, peer_io) = tokio::io::duplex(64 * 1024);
                    let (client_r, client_w) = tokio::io::split(client_io);
                    let (peer_r, peer_w) = tokio::io::split(peer_io);
                    let _ = tx.send((BufReader::new(peer_r).lines(), peer_w));
                    Ok(Link::new(client_r, client_w))
                }
                Some(DialStep::Hang(started)) => {
                    started.notify_waiters();
                    std::future::pending().await
                }
                None => Err(std::io::Error::other("unexpected extra dial")),
            }
        })
    }
}

fn exposed_endpoint() -> Endpoint {
    Endpoint::Exposed(ExposedDaemon {
        host: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST).into(),
        port: 9000,
        authority: "127.0.0.1:9000".to_owned(),
        tls: false,
        ca_file: None,
    })
}

async fn send_peer(writer: &mut PeerWriter, value: &Value) {
    let mut line = serde_json::to_vec(value).unwrap();
    line.push(b'\n');
    writer.write_all(&line).await.unwrap();
    writer.flush().await.unwrap();
}

async fn read_peer(lines: &mut PeerLines) -> Option<Value> {
    lines
        .next_line()
        .await
        .unwrap()
        .map(|line| serde_json::from_str(&line).unwrap())
}

async fn read_peer_request(lines: &mut PeerLines) -> Option<Value> {
    while let Some(msg) = read_peer(lines).await {
        if msg.get("id").is_some() {
            return Some(msg);
        }
    }
    None
}

fn hello_ok(id: &Value, instance: &str, cap: Option<u64>) -> Value {
    let mut result = serde_json::Map::new();
    result.insert("protocol_version".to_owned(), json!("0.1"));
    result.insert("product".to_owned(), json!("collie"));
    result.insert("product_version".to_owned(), json!("0.0.0"));
    result.insert("engine_instance".to_owned(), json!(instance));
    if let Some(cap) = cap {
        result.insert("max_calls_in_flight".to_owned(), json!(cap));
    }
    result.insert(
        "timeouts".to_owned(),
        json!([
            { "key": "timeout.navigation", "value": 5000, "layer": "default" }
        ]),
    );
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn run_moved_reply(id: &Value, advertise_url: Option<&str>) -> Value {
    let mut data = serde_json::Map::new();
    data.insert("code".to_owned(), json!("run_moved"));
    data.insert("group".to_owned(), json!("unavailable"));
    data.insert("retryable".to_owned(), json!(true));
    data.insert("run_id".to_owned(), json!(RUN_ID));
    data.insert("owner".to_owned(), json!("member-b"));
    if let Some(url) = advertise_url {
        data.insert("advertise_url".to_owned(), json!(url));
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32006,
            "message": "Run moved to Group member `member-b`.",
            "data": data,
        }
    })
}

fn run_abort_reply(id: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "run_id": RUN_ID,
            "lifecycle": "stopped",
            "verdict": "verified",
            "completeness": "incomplete",
            "stop_reason": { "kind": "abort", "by": "client" },
            "started_at": "2026-01-01T00:00:00Z",
            "ended_at": "2026-01-01T00:00:00Z",
            "usage": {
                "model": {
                    "calls": 0, "tokens": 0, "input_tokens": 0,
                    "cache_read_tokens": 0, "cache_write_tokens": 0,
                    "output_tokens": 0, "reasoning_tokens": 0, "price": null
                },
                "browser_time": 0,
                "proxy_bytes": 0,
                "requests": 0
            }
        }
    })
}

/// Queued `ExplicitEngine` timeouts preserve their reduced first-dispatched
/// wire `params["timeout"]` verbatim across `run_moved` (without subtracting
/// primary RTT or redirect handshake), clamp the redirect handshake to
/// `min(timeout.connect, first_dispatched_ms)`, and leave resolved `timeout.*`
/// defaults unset so the target Group member applies defaults afresh (ADR 0038).
#[test]
fn explicit_engine_timeout_preserved_clamped_and_default_refreshed_on_run_moved() {
    // Part 1 & 3: explicit timeout preserved verbatim across RTT + handshake,
    // and default-governed call leaves params["timeout"] absent on target.
    goodfetch_test_support::runtime().block_on(async {
        let (p_tx, p_rx) = oneshot::channel();
        let (t1_tx, t1_rx) = oneshot::channel();
        let (t2_tx, t2_rx) = oneshot::channel();
        let (network, dials) = MultiDial::network(vec![
            DialStep::Accept(p_tx),
            DialStep::Accept(t1_tx),
            DialStep::Accept(t2_tx),
        ]);

        let primary = async {
            let (mut lines, mut writer) = p_rx.await.unwrap();
            let h = read_peer(&mut lines).await.unwrap();
            send_peer(&mut writer, &hello_ok(&h["id"], "inst-primary", Some(1))).await;

            // Case A: blocker holds the single slot for 1_200 ms.
            let b1 = read_peer(&mut lines).await.unwrap();
            assert_eq!(b1["method"], ENGINE_INFO.name);
            tokio::time::sleep(Duration::from_millis(1_200)).await;
            send_peer(
                &mut writer,
                &json!({ "jsonrpc": "2.0", "id": b1["id"], "result": {} }),
            )
            .await;

            let goto1 = read_peer(&mut lines).await.unwrap();
            assert_eq!(goto1["method"], PAGE_GOTO.name);
            assert_eq!(goto1["params"]["timeout"], json!(3_800));
            // Simulate 300 ms primary RTT before run_moved.
            tokio::time::sleep(Duration::from_millis(300)).await;
            send_peer(
                &mut writer,
                &run_moved_reply(&goto1["id"], Some("ws://127.0.0.1:9101")),
            )
            .await;

            // Case C: blocker holds slot for 1_200 ms; default-governed goto has no wire timeout.
            let b2 = read_peer(&mut lines).await.unwrap();
            assert_eq!(b2["method"], ENGINE_INFO.name);
            tokio::time::sleep(Duration::from_millis(1_200)).await;
            send_peer(
                &mut writer,
                &json!({ "jsonrpc": "2.0", "id": b2["id"], "result": {} }),
            )
            .await;

            let goto2 = read_peer(&mut lines).await.unwrap();
            assert_eq!(goto2["method"], PAGE_GOTO.name);
            assert!(goto2["params"].get("timeout").is_none());
            send_peer(
                &mut writer,
                &run_moved_reply(&goto2["id"], Some("ws://127.0.0.1:9102")),
            )
            .await;

            assert!(read_peer(&mut lines).await.is_none());
        };

        let target1 = async {
            let (mut lines, mut writer) = t1_rx.await.unwrap();
            let h = read_peer(&mut lines).await.unwrap();
            // Simulate 200 ms redirect handshake delay.
            tokio::time::sleep(Duration::from_millis(200)).await;
            send_peer(&mut writer, &hello_ok(&h["id"], "inst-target-1", Some(4))).await;

            let goto = read_peer(&mut lines).await.unwrap();
            assert_eq!(goto["method"], PAGE_GOTO.name);
            assert_eq!(
                goto["params"]["timeout"],
                json!(3_800),
                "must preserve exact first-dispatched timeout without subtracting RTT/handshake"
            );
            send_peer(
                &mut writer,
                &json!({ "jsonrpc": "2.0", "id": goto["id"], "result": { "ok": "explicit" } }),
            )
            .await;
            assert!(read_peer(&mut lines).await.is_none());
        };

        let target2 = async {
            let (mut lines, mut writer) = t2_rx.await.unwrap();
            let h = read_peer(&mut lines).await.unwrap();
            send_peer(&mut writer, &hello_ok(&h["id"], "inst-target-2", Some(4))).await;

            let goto = read_peer(&mut lines).await.unwrap();
            assert_eq!(goto["method"], PAGE_GOTO.name);
            assert!(
                goto["params"].get("timeout").is_none(),
                "default-governed call must refresh target defaults without injecting wire timeout"
            );
            send_peer(
                &mut writer,
                &json!({ "jsonrpc": "2.0", "id": goto["id"], "result": { "ok": "default" } }),
            )
            .await;
            assert!(read_peer(&mut lines).await.is_none());
        };

        let client = async {
            let (conn, _) = ClientConnection::open_within(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &exposed_endpoint(),
                hello(),
                ConnectTimeout::after(Duration::from_secs(10)),
                ListenerQueue::DEFAULT,
                None,
                None,
            )
            .await
            .unwrap();

            let blocker1 = conn
                .call::<Value>(ENGINE_INFO.name, &json!({}))
                .into_future();
            let explicit_goto = conn
                .call::<Value>(
                    PAGE_GOTO.name,
                    &json!({ "page_id": "p1", "url": "https://explicit.test/" }),
                )
                .wire_timeout("timeout.navigation")
                .timeout(Duration::from_millis(5_000))
                .into_future();
            let (blocker_res, explicit_res) = tokio::join!(blocker1, explicit_goto);
            blocker_res.unwrap();
            assert_eq!(explicit_res.unwrap()["ok"], "explicit");

            let blocker2 = conn
                .call::<Value>(ENGINE_INFO.name, &json!({}))
                .into_future();
            let default_goto = conn
                .call::<Value>(
                    PAGE_GOTO.name,
                    &json!({ "page_id": "p1", "url": "https://default.test/" }),
                )
                .wire_timeout("timeout.navigation")
                .into_future();
            let (second_blocker_res, default_res) = tokio::join!(blocker2, default_goto);
            second_blocker_res.unwrap();
            assert_eq!(default_res.unwrap()["ok"], "default");

            conn.close().await.unwrap();
        };

        tokio::join!(client, primary, target1, target2);
        assert_eq!(dials.load(Ordering::Acquire), 3);
    });

    // Part 2: redirect handshake clamps timeout.connect (10 s) against reduced first_dispatched_ms (150 ms).
    goodfetch_test_support::runtime().block_on(async {
        let (p_tx, p_rx) = oneshot::channel();
        let hang_started = Arc::new(Notify::new());
        let (network, dials) = MultiDial::network(vec![
            DialStep::Accept(p_tx),
            DialStep::Hang(Arc::clone(&hang_started)),
        ]);

        let primary = async {
            let (mut lines, mut writer) = p_rx.await.unwrap();
            let h = read_peer(&mut lines).await.unwrap();
            send_peer(&mut writer, &hello_ok(&h["id"], "inst-primary", Some(1))).await;

            let blocker = read_peer(&mut lines).await.unwrap();
            tokio::time::sleep(Duration::from_millis(350)).await;
            send_peer(
                &mut writer,
                &json!({ "jsonrpc": "2.0", "id": blocker["id"], "result": {} }),
            )
            .await;

            let goto = read_peer(&mut lines).await.unwrap();
            assert_eq!(goto["params"]["timeout"], json!(150));
            send_peer(
                &mut writer,
                &run_moved_reply(&goto["id"], Some("ws://127.0.0.1:9103")),
            )
            .await;
            assert!(read_peer(&mut lines).await.is_none());
        };

        let client = async {
            let (conn, _) = ClientConnection::open_within(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &exposed_endpoint(),
                hello(),
                ConnectTimeout::after(Duration::from_secs(10)),
                ListenerQueue::DEFAULT,
                None,
                None,
            )
            .await
            .unwrap();

            #[expect(
                clippy::disallowed_methods,
                reason = "paused-clock integration test measures Tokio virtual time elapsed"
            )]
            let start = tokio::time::Instant::now();
            let blocker = conn
                .call::<Value>(ENGINE_INFO.name, &json!({}))
                .into_future();
            let goto = conn
                .call::<Value>(
                    PAGE_GOTO.name,
                    &json!({ "page_id": "p1", "url": "https://clamp.test/" }),
                )
                .wire_timeout("timeout.navigation")
                .timeout(Duration::from_millis(500))
                .into_future();
            let (r_b, r_g) = tokio::join!(blocker, goto);
            r_b.unwrap();
            let err = r_g.expect_err("hanging redirect handshake must clamp to 150 ms");
            assert_eq!(err.code(), ErrorCode::DEADLINE_EXCEEDED);
            let elapsed = start.elapsed();
            assert!(
                elapsed >= Duration::from_millis(500) && elapsed < Duration::from_secs(2),
                "expected ~500 ms total (350 ms queue + 150 ms clamped handshake), got {elapsed:?}"
            );
            conn.close().await.unwrap();
        };

        tokio::join!(client, primary);
        assert_eq!(dials.load(Ordering::Acquire), 2);
    });
}

/// Client-kept deadlines (`KeptBy::Client`) on both `call` and `save_file`
/// carry remaining wall budget (`expires_at - now`, floored at 1 ms) into the
/// redirect handshake and temporary call, and fail closed with
/// `deadline_exceeded` without dialing when already expired (ADR 0038).
#[test]
fn client_kept_deadline_carries_remaining_wall_budget_and_fails_closed_when_expired() {
    let dir = tempfile::tempdir().unwrap();
    let out_ok = dir.path().join("ok.bin");
    let out_late = dir.path().join("late.bin");
    let out_expired = dir.path().join("expired.bin");

    goodfetch_test_support::runtime().block_on(async {
        let (p_tx, p_rx) = oneshot::channel();
        let (t_call_ok_tx, t_call_ok_rx) = oneshot::channel();
        let (t_call_late_tx, t_call_late_rx) = oneshot::channel();
        let (t_save_ok_tx, t_save_ok_rx) = oneshot::channel();
        let (t_save_late_tx, t_save_late_rx) = oneshot::channel();
        let (network, dials) = MultiDial::network(vec![
            DialStep::Accept(p_tx),
            DialStep::Accept(t_call_ok_tx),
            DialStep::Accept(t_call_late_tx),
            DialStep::Accept(t_save_ok_tx),
            DialStep::Accept(t_save_late_tx),
        ]);

        let primary = async {
            let (mut lines, mut writer) = p_rx.await.unwrap();
            let h = read_peer(&mut lines).await.unwrap();
            send_peer(&mut writer, &hello_ok(&h["id"], "inst-primary", Some(4))).await;

            // 1. call (1000 ms): 400 ms on primary -> run_moved -> succeeds within remaining 600 ms.
            let c1 = read_peer_request(&mut lines).await.unwrap();
            tokio::time::sleep(Duration::from_millis(400)).await;
            send_peer(
                &mut writer,
                &run_moved_reply(&c1["id"], Some("ws://127.0.0.1:9110")),
            )
            .await;

            // 2. call (1000 ms): 400 ms on primary -> run_moved -> target exceeds remaining 600 ms.
            let c2 = read_peer_request(&mut lines).await.unwrap();
            tokio::time::sleep(Duration::from_millis(400)).await;
            send_peer(
                &mut writer,
                &run_moved_reply(&c2["id"], Some("ws://127.0.0.1:9111")),
            )
            .await;

            // 3. call (500 ms): expires at 500 ms before run_moved -> 0 redirect dials!
            let c3 = read_peer_request(&mut lines).await.unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
            send_peer(
                &mut writer,
                &run_moved_reply(&c3["id"], Some("ws://127.0.0.1:9112")),
            )
            .await;

            // 4. save_file (1000 ms): 300 ms on primary -> run_moved -> succeeds on target.
            let s1 = read_peer_request(&mut lines).await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            send_peer(
                &mut writer,
                &run_moved_reply(&s1["id"], Some("ws://127.0.0.1:9113")),
            )
            .await;

            // 5. save_file (500 ms): 300 ms on primary -> target takes 200 ms on hello (expired after hello).
            let s2 = read_peer_request(&mut lines).await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            send_peer(
                &mut writer,
                &run_moved_reply(&s2["id"], Some("ws://127.0.0.1:9114")),
            )
            .await;

            // 6. save_file (500 ms): expires on primary at 500 ms -> 0 redirect dials!
            let s3 = read_peer_request(&mut lines).await.unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _ = writer
                .write_all(
                    &[
                        serde_json::to_vec(&run_moved_reply(
                            &s3["id"],
                            Some("ws://127.0.0.1:9115"),
                        ))
                        .unwrap(),
                        vec![b'\n'],
                    ]
                    .concat(),
                )
                .await;

            while read_peer(&mut lines).await.is_some() {}
        };

        let target_call_ok = async {
            let (mut lines, mut writer) = t_call_ok_rx.await.unwrap();
            let h = read_peer(&mut lines).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            send_peer(&mut writer, &hello_ok(&h["id"], "inst-t1", Some(4))).await;
            let req = read_peer(&mut lines).await.unwrap();
            tokio::time::sleep(Duration::from_millis(450)).await;
            send_peer(
                &mut writer,
                &json!({ "jsonrpc": "2.0", "id": req["id"], "result": { "ok": true } }),
            )
            .await;
            assert!(read_peer(&mut lines).await.is_none());
        };

        let target_call_late = async {
            let (mut lines, mut writer) = t_call_late_rx.await.unwrap();
            let h = read_peer(&mut lines).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            send_peer(&mut writer, &hello_ok(&h["id"], "inst-t2", Some(4))).await;
            let _req = read_peer(&mut lines).await.unwrap();
            // Hold past remaining 500 ms wall budget until client times out and closes temp link.
            while read_peer(&mut lines).await.is_some() {}
        };

        let target_save_ok = async {
            let (mut lines, mut writer) = t_save_ok_rx.await.unwrap();
            let h = read_peer(&mut lines).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            send_peer(&mut writer, &hello_ok(&h["id"], "inst-t3", Some(4))).await;
            let req = read_peer(&mut lines).await.unwrap();
            let _credit = read_peer(&mut lines).await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
            send_peer(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "$/chunk",
                    "params": {
                        "id": req["id"],
                        "offset": 0,
                        "data": BASE64.encode(b"saved-on-target")
                    }
                }),
            )
            .await;
            send_peer(
                &mut writer,
                &json!({ "jsonrpc": "2.0", "id": req["id"], "result": { "written": false } }),
            )
            .await;
            while read_peer(&mut lines).await.is_some() {}
        };

        let target_save_late = async {
            let (mut lines, mut writer) = t_save_late_rx.await.unwrap();
            let h = read_peer(&mut lines).await.unwrap();
            // Consume remaining 200 ms during hello so remaining_after is None.
            tokio::time::sleep(Duration::from_millis(200)).await;
            let _ = writer
                .write_all(
                    &[
                        serde_json::to_vec(&hello_ok(&h["id"], "inst-t4", Some(4))).unwrap(),
                        vec![b'\n'],
                    ]
                    .concat(),
                )
                .await;
            // Must close without ever sending the save request.
            assert!(read_peer(&mut lines).await.is_none());
        };

        let client = async {
            let (conn, _) = ClientConnection::open_within(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &exposed_endpoint(),
                hello(),
                ConnectTimeout::after(Duration::from_secs(10)),
                ListenerQueue::DEFAULT,
                None,
                None,
            )
            .await
            .unwrap();

            let ok = conn
                .call::<Value>("run.report", &json!({ "run_id": RUN_ID }))
                .timeout(Duration::from_millis(1_000))
                .await
                .expect("call finishes within remaining wall budget");
            assert_eq!(ok["ok"], true);

            let late = conn
                .call::<Value>("run.report", &json!({ "run_id": RUN_ID }))
                .timeout(Duration::from_millis(1_000))
                .await
                .expect_err("call exceeding remaining wall budget must time out");
            assert_eq!(late.code(), ErrorCode::DEADLINE_EXCEEDED);

            let dials_before_expired_call = dials.load(Ordering::Acquire);
            let expired = conn
                .call::<Value>("run.report", &json!({ "run_id": RUN_ID }))
                .timeout(Duration::from_millis(500))
                .await
                .expect_err("expired call must fail closed without dialing");
            assert_eq!(expired.code(), ErrorCode::DEADLINE_EXCEEDED);
            assert_eq!(dials.load(Ordering::Acquire), dials_before_expired_call);

            let saved: Value = conn
                .save_file(
                    "page.screenshot",
                    &json!({ "page_id": "p1" }),
                    &out_ok,
                    "screenshot",
                )
                .timeout(Duration::from_millis(1_000))
                .await
                .expect("redirected save succeeds within remaining wall budget");
            assert_eq!(saved["written"], false);

            let late_save: Result<Value, _> = conn
                .save_file(
                    "page.screenshot",
                    &json!({ "page_id": "p1" }),
                    &out_late,
                    "screenshot",
                )
                .timeout(Duration::from_millis(500))
                .await;
            assert_eq!(late_save.unwrap_err().code(), ErrorCode::DEADLINE_EXCEEDED);

            let dials_before_expired_save = dials.load(Ordering::Acquire);
            let expired_save: Result<Value, _> = conn
                .save_file(
                    "page.screenshot",
                    &json!({ "page_id": "p1" }),
                    &out_expired,
                    "screenshot",
                )
                .timeout(Duration::from_millis(500))
                .await;
            assert_eq!(
                expired_save.unwrap_err().code(),
                ErrorCode::DEADLINE_EXCEEDED
            );
            assert_eq!(dials.load(Ordering::Acquire), dials_before_expired_save);

            conn.close().await.unwrap();
        };

        tokio::join!(
            client,
            primary,
            target_call_ok,
            target_call_late,
            target_save_ok,
            target_save_late
        );
        assert_eq!(dials.load(Ordering::Acquire), 5);
    });

    #[expect(
        clippy::disallowed_methods,
        reason = "the test verifies the saved file output after the runtime completed"
    )]
    {
        assert_eq!(std::fs::read(&out_ok).unwrap(), b"saved-on-target");
        assert!(!out_late.exists());
        assert!(!out_expired.exists());
    }
}

/// Both `Published` (`session.events(events::Page)`) and explicit `EventStream`
/// (`events.subscribe { run_id }`) follow a single-hop `StreamRedirect`
/// carrying `after` (delivering `events.resync` and events from the target),
/// re-issue `events.subscribe { run_id, after }` on the primary Connection
/// when a redirected Subscription drops mid-stream (without redialing a stale
/// `advertise_url`), and fail closed on a second consecutive `StreamRedirect`
/// (ADR 0055).
#[test]
fn published_and_explicit_event_stream_follow_stream_redirect_carry_after_fail_on_second_and_reissue_on_primary()
 {
    // Part 1: Published Subscription (session.events(events::Page)) -> StreamRedirect + after
    // + mid-stream drop re-issue on primary + 2nd consecutive StreamRedirect fail-closed.
    goodfetch_test_support::runtime().block_on(async {
        let (p_tx, p_rx) = oneshot::channel();
        let (t1_tx, t1_rx) = oneshot::channel();
        let (t2_tx, t2_rx) = oneshot::channel();
        let (network, dials) = MultiDial::network(vec![
            DialStep::Accept(p_tx),
            DialStep::Accept(t1_tx),
            DialStep::Accept(t2_tx),
        ]);

        let primary = async {
            let (mut lines, mut writer) = p_rx.await.unwrap();
            let mut sub_opens = 0usize;
            while let Some(msg) = read_peer(&mut lines).await {
                match msg["method"].as_str().unwrap_or("") {
                    "hello" => {
                        send_peer(&mut writer, &hello_ok(&msg["id"], "inst-primary", Some(8)))
                            .await;
                    }
                    "run.start" => {
                        send_peer(
                            &mut writer,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": msg["id"],
                                "result": {
                                    "run_id": RUN_ID,
                                    "lifecycle": "running",
                                    "needs": "collie",
                                    "started_as": "new"
                                }
                            }),
                        )
                        .await;
                    }
                    "run.new_page" => {
                        send_peer(
                            &mut writer,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": msg["id"],
                                "result": { "page_id": "page-1", "session_id": "session-1" }
                            }),
                        )
                        .await;
                    }
                    "events.subscribe" => {
                        sub_opens += 1;
                        assert_eq!(msg["params"]["run_id"], json!(RUN_ID));
                        match sub_opens {
                            1 => {
                                assert!(msg["params"].get("after").is_none());
                                // Emit one event at pos 7, then redirect to target 1.
                                send_peer(
                                    &mut writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "method": "$/events",
                                        "params": {
                                            "id": msg["id"],
                                            "events": [{
                                                "position": 7,
                                                "event": "session.page",
                                                "data": { "page_id": "page-primary", "session_id": "session-1" }
                                            }]
                                        }
                                    }),
                                )
                                .await;
                                send_peer(
                                    &mut writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": msg["id"],
                                        "result": {
                                            "redirect": {
                                                "url": "ws://127.0.0.1:9120",
                                                "owner": "member-b"
                                            }
                                        }
                                    }),
                                )
                                .await;
                            }
                            2 => {
                                // Mid-stream drop on target 1 re-issues on primary carrying target's last_read!
                                assert_eq!(
                                    msg["params"]["after"],
                                    json!({ "engine_instance": "inst-target-1", "position": 12 })
                                );
                                send_peer(
                                    &mut writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "method": "$/events",
                                        "params": {
                                            "id": msg["id"],
                                            "events": [{
                                                "position": 15,
                                                "event": "session.page",
                                                "data": { "page_id": "page-reissued", "session_id": "session-1" }
                                            }]
                                        }
                                    }),
                                )
                                .await;
                            }
                            3 => {
                                // Second stream test: redirect to target 2 which emits a 2nd StreamRedirect.
                                send_peer(
                                    &mut writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": msg["id"],
                                        "result": {
                                            "redirect": {
                                                "url": "ws://127.0.0.1:9121",
                                                "owner": "member-b"
                                            }
                                        }
                                    }),
                                )
                                .await;
                            }
                            other => panic!("unexpected events.subscribe #{other}: {msg}"),
                        }
                    }
                    "$/cancel" => {
                        let cancelled_id = &msg["params"]["id"];
                        send_peer(
                            &mut writer,
                            &json!({ "jsonrpc": "2.0", "id": cancelled_id, "result": {} }),
                        )
                        .await;
                    }
                    "run.abort" => {
                        send_peer(&mut writer, &run_abort_reply(&msg["id"])).await;
                    }
                    _ => {}
                }
            }
            assert_eq!(sub_opens, 3);
        };

        let target1 = async {
            let (mut lines, mut writer) = t1_rx.await.unwrap();
            let h = read_peer(&mut lines).await.unwrap();
            send_peer(&mut writer, &hello_ok(&h["id"], "inst-target-1", Some(8))).await;

            let sub = read_peer(&mut lines).await.unwrap();
            assert_eq!(sub["method"], EVENTS_SUBSCRIBE.name);
            assert_eq!(sub["params"]["run_id"], json!(RUN_ID));
            assert_eq!(
                sub["params"]["after"],
                json!({ "engine_instance": "inst-primary", "position": 7 })
            );
            let _credit = read_peer(&mut lines).await.unwrap();

            send_peer(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "$/events",
                    "params": {
                        "id": sub["id"],
                        "events": [
                            { "position": 11, "event": "events.resync", "data": { "runs": [], "needs_you": [] } },
                            { "position": 12, "event": "session.page", "data": { "page_id": "page-target", "session_id": "session-1" } }
                        ]
                    }
                }),
            )
            .await;
            // Drop temporary redirected WebSocket mid-stream (EOF without reply)!
            writer.shutdown().await.unwrap();
        };

        let target2 = async {
            let (mut lines, mut writer) = t2_rx.await.unwrap();
            let h = read_peer(&mut lines).await.unwrap();
            send_peer(&mut writer, &hello_ok(&h["id"], "inst-target-2", Some(8))).await;

            let sub = read_peer(&mut lines).await.unwrap();
            assert_eq!(sub["method"], EVENTS_SUBSCRIBE.name);
            let _credit = read_peer(&mut lines).await.unwrap();

            // Second consecutive StreamRedirect must fail closed (zero loops).
            send_peer(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": sub["id"],
                    "result": {
                        "redirect": {
                            "url": "ws://127.0.0.1:9122",
                            "owner": "member-c"
                        }
                    }
                }),
            )
            .await;
            assert!(read_peer(&mut lines).await.is_none());
        };

        let client = async {
            let (conn, _) = ClientConnection::open_within(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &exposed_endpoint(),
                hello(),
                ConnectTimeout::after(Duration::from_secs(10)),
                ListenerQueue::DEFAULT,
                None,
                None,
            )
            .await
            .unwrap();
            let run = conn.start().await.unwrap();
            let page = run.new_page().await.unwrap();

            let mut pages = page.session().events(events::Page);
            let p1 = pages.next().await.unwrap().unwrap();
            assert_eq!(p1.id().0.as_str(), "page-primary");
            let p2 = pages.next().await.unwrap().unwrap();
            assert_eq!(p2.id().0.as_str(), "page-target");
            let p3 = pages.next().await.unwrap().unwrap();
            assert_eq!(p3.id().0.as_str(), "page-reissued");
            assert_eq!(dials.load(Ordering::Acquire), 2, "mid-stream drop must re-issue on primary without redialing");
            drop(pages);

            // Second stream hits consecutive StreamRedirect -> fails closed with run_moved.
            let mut second = page.session().events(events::Page);
            let err = second
                .next()
                .await
                .unwrap()
                .expect_err("second consecutive StreamRedirect must fail closed");
            assert_eq!(err.code(), ErrorCode::RUN_MOVED);
            assert_eq!(dials.load(Ordering::Acquire), 3);
            drop(second);

            run.close().await.unwrap();
            conn.close().await.unwrap();
        };

        tokio::join!(client, primary, target1, target2);
    });

    // Part 2: Explicit EventStream (`connection.stream("events.subscribe", ...)`)
    // -> StreamRedirect with after + events.resync + mid-stream primary re-issue
    // + 2nd consecutive StreamRedirect fail-closed.
    goodfetch_test_support::runtime().block_on(async {
        let (p_tx, p_rx) = oneshot::channel();
        let (t1_tx, t1_rx) = oneshot::channel();
        let (t2_tx, t2_rx) = oneshot::channel();
        let (network, dials) = MultiDial::network(vec![
            DialStep::Accept(p_tx),
            DialStep::Accept(t1_tx),
            DialStep::Accept(t2_tx),
        ]);

        let primary = async {
            let (mut lines, mut writer) = p_rx.await.unwrap();
            let mut sub_opens = 0usize;
            while let Some(msg) = read_peer(&mut lines).await {
                match msg["method"].as_str().unwrap_or("") {
                    "hello" => {
                        send_peer(&mut writer, &hello_ok(&msg["id"], "inst-primary", Some(8)))
                            .await;
                    }
                    "events.subscribe" => {
                        sub_opens += 1;
                        assert_eq!(msg["params"]["run_id"], json!(RUN_ID));
                        match sub_opens {
                            1 => {
                                send_peer(
                                    &mut writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "method": "$/events",
                                        "params": {
                                            "id": msg["id"],
                                            "events": [{
                                                "position": 3,
                                                "event": "session.page",
                                                "data": { "page_id": "p-0", "session_id": "s-0" }
                                            }]
                                        }
                                    }),
                                )
                                .await;
                                send_peer(
                                    &mut writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": msg["id"],
                                        "result": {
                                            "redirect": {
                                                "url": "ws://127.0.0.1:9130",
                                                "owner": "member-b"
                                            }
                                        }
                                    }),
                                )
                                .await;
                            }
                            2 => {
                                assert_eq!(
                                    msg["params"]["after"],
                                    json!({ "engine_instance": "inst-target-1", "position": 9 })
                                );
                                send_peer(
                                    &mut writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "method": "$/events",
                                        "params": {
                                            "id": msg["id"],
                                            "events": [{
                                                "position": 14,
                                                "event": "events.resync",
                                                "data": { "runs": [{ "run_id": RUN_ID, "source": "reissued" }], "needs_you": [] }
                                            }]
                                        }
                                    }),
                                )
                                .await;
                                send_peer(
                                    &mut writer,
                                    &json!({ "jsonrpc": "2.0", "id": msg["id"], "result": {} }),
                                )
                                .await;
                            }
                            3 => {
                                send_peer(
                                    &mut writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": msg["id"],
                                        "result": {
                                            "redirect": {
                                                "url": "ws://127.0.0.1:9131",
                                                "owner": "member-b"
                                            }
                                        }
                                    }),
                                )
                                .await;
                            }
                            other => panic!("unexpected explicit events.subscribe #{other}"),
                        }
                    }
                    _ => {}
                }
            }
            assert_eq!(sub_opens, 3);
        };

        let target1 = async {
            let (mut lines, mut writer) = t1_rx.await.unwrap();
            let h = read_peer(&mut lines).await.unwrap();
            send_peer(&mut writer, &hello_ok(&h["id"], "inst-target-1", Some(8))).await;

            let sub = read_peer(&mut lines).await.unwrap();
            assert_eq!(sub["method"], EVENTS_SUBSCRIBE.name);
            assert_eq!(sub["params"]["run_id"], json!(RUN_ID));
            assert_eq!(
                sub["params"]["after"],
                json!({ "engine_instance": "inst-primary", "position": 3 })
            );
            let _credit = read_peer(&mut lines).await.unwrap();

            send_peer(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "$/events",
                    "params": {
                        "id": sub["id"],
                        "events": [{
                            "position": 9,
                            "event": "events.resync",
                            "data": { "runs": [{ "run_id": RUN_ID, "source": "target" }], "needs_you": [] }
                        }]
                    }
                }),
            )
            .await;
            writer.shutdown().await.unwrap();
        };

        let target2 = async {
            let (mut lines, mut writer) = t2_rx.await.unwrap();
            let h = read_peer(&mut lines).await.unwrap();
            send_peer(&mut writer, &hello_ok(&h["id"], "inst-target-2", Some(8))).await;

            let sub = read_peer(&mut lines).await.unwrap();
            let _credit = read_peer(&mut lines).await.unwrap();
            send_peer(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": sub["id"],
                    "result": {
                        "redirect": {
                            "url": "ws://127.0.0.1:9132",
                            "owner": "member-c"
                        }
                    }
                }),
            )
            .await;
            assert!(read_peer(&mut lines).await.is_none());
        };

        let client = async {
            let (conn, _) = ClientConnection::open_within(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &exposed_endpoint(),
                hello(),
                ConnectTimeout::after(Duration::from_secs(10)),
                ListenerQueue::DEFAULT,
                None,
                None,
            )
            .await
            .unwrap();

            let mut explicit = conn.stream::<Value>(
                EVENTS_SUBSCRIBE.name,
                &json!({ "run_id": RUN_ID }),
                "events.resync",
            );
            let from_target = explicit.next().await.unwrap().unwrap();
            assert_eq!(from_target["runs"][0]["source"], "target");
            let from_reissue = explicit.next().await.unwrap().unwrap();
            assert_eq!(from_reissue["runs"][0]["source"], "reissued");
            assert!(explicit.next().await.is_none());
            assert_eq!(dials.load(Ordering::Acquire), 2);

            let mut second = conn.stream::<Value>(
                EVENTS_SUBSCRIBE.name,
                &json!({ "run_id": RUN_ID }),
                "events.resync",
            );
            let err = second
                .next()
                .await
                .unwrap()
                .expect_err("second explicit StreamRedirect must fail closed");
            assert_eq!(err.code(), ErrorCode::RUN_MOVED);
            assert_eq!(dials.load(Ordering::Acquire), 3);

            conn.close().await.unwrap();
        };

        tokio::join!(client, primary, target1, target2);
    });
}

/// Explicit global `events.subscribe {}` (or empty `run_id`) must fail closed
/// without dialing any redirect peer on both `StreamRedirect` and `run_moved`
/// (ADR 0055, `#5219` AC 4).
#[test]
fn explicit_global_events_subscribe_refuses_stream_redirect_and_run_moved_without_dialing() {
    goodfetch_test_support::runtime().block_on(async {
        let (p_tx, p_rx) = oneshot::channel();
        let (network, dials) = MultiDial::network(vec![DialStep::Accept(p_tx)]);

        let primary = async {
            let (mut lines, mut writer) = p_rx.await.unwrap();
            let h = read_peer(&mut lines).await.unwrap();
            send_peer(&mut writer, &hello_ok(&h["id"], "inst-primary", Some(8))).await;

            let mut sub_opens = 0u32;
            while let Some(msg) = read_peer(&mut lines).await {
                if msg.get("method").and_then(Value::as_str) != Some(EVENTS_SUBSCRIBE.name) {
                    continue;
                }
                sub_opens += 1;
                match sub_opens {
                    1 => {
                        // Global `{}` receiving `StreamRedirect`.
                        assert!(msg["params"].get("run_id").is_none());
                        send_peer(
                            &mut writer,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": msg["id"],
                                "result": {
                                    "redirect": {
                                        "url": "ws://127.0.0.1:9141",
                                        "owner": "member-b"
                                    }
                                }
                            }),
                        )
                        .await;
                    }
                    2 => {
                        // Global `{}` receiving `run_moved`.
                        assert!(msg["params"].get("run_id").is_none());
                        send_peer(
                            &mut writer,
                            &run_moved_reply(&msg["id"], Some("ws://127.0.0.1:9142")),
                        )
                        .await;
                    }
                    3 => {
                        // Empty `run_id: ""` receiving `StreamRedirect`.
                        assert_eq!(msg["params"]["run_id"], json!(""));
                        send_peer(
                            &mut writer,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": msg["id"],
                                "result": {
                                    "redirect": {
                                        "url": "ws://127.0.0.1:9143",
                                        "owner": "member-b"
                                    }
                                }
                            }),
                        )
                        .await;
                    }
                    other => panic!("unexpected events.subscribe #{other}"),
                }
            }
            assert_eq!(sub_opens, 3);
        };

        let client = async {
            let (conn, _) = ClientConnection::open_within(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &exposed_endpoint(),
                hello(),
                ConnectTimeout::after(Duration::from_secs(10)),
                ListenerQueue::DEFAULT,
                None,
                None,
            )
            .await
            .unwrap();

            let mut global_redirect =
                conn.stream::<Value>(EVENTS_SUBSCRIBE.name, &json!({}), "events.resync");
            let err1 = global_redirect
                .next()
                .await
                .unwrap()
                .expect_err("global events.subscribe must refuse StreamRedirect");
            assert_eq!(err1.code(), ErrorCode::RUN_MOVED);

            let mut global_moved =
                conn.stream::<Value>(EVENTS_SUBSCRIBE.name, &json!({}), "events.resync");
            let err2 = global_moved
                .next()
                .await
                .unwrap()
                .expect_err("global events.subscribe must refuse run_moved");
            assert_eq!(err2.code(), ErrorCode::RUN_MOVED);

            let mut empty_run_id = conn.stream::<Value>(
                EVENTS_SUBSCRIBE.name,
                &json!({ "run_id": "" }),
                "events.resync",
            );
            let err3 = empty_run_id
                .next()
                .await
                .unwrap()
                .expect_err("empty run_id events.subscribe must refuse StreamRedirect");
            assert_eq!(err3.code(), ErrorCode::RUN_MOVED);

            assert_eq!(
                dials.load(Ordering::Acquire),
                1,
                "global/empty-run_id events.subscribe must perform zero redirect dials"
            );
            conn.close().await.unwrap();
        };

        tokio::join!(client, primary);
    });
}
