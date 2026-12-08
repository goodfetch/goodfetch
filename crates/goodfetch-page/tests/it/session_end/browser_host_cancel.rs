//! Cancellation of a call forwarded through a Browser host (ADRs 0022, 0038
//! and 0099): the driving engine forwards `$/cancel` and waits for the remote
//! Browser host to settle the call before answering `call_cancelled` to the
//! Client, so a subsequent `page.reload` never races remote teardown of a
//! cancelled `page.add_init_script`, raw calls flush `trace/calls.jsonl` after
//! settlement, an already-finished remote call preserves its result, and a
//! dropped or wedged Browser host link stays cleanly bounded.
#![expect(
    clippy::disallowed_methods,
    reason = "tests run on the test Clock and Entropy and inspect run trace files (ADR 0059)"
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{
    self, ConnectionReader, ConnectionWriter, DaemonListener, Network,
};
use goodfetch_engine::{Channel, Composition, Dependencies, Engine, Identity};
use goodfetch_page::Launcher;
use goodfetch_page::page_value::HandlerPages;
use goodfetch_protocol::catalog::{PROTOCOL_VERSION, Product};
use goodfetch_protocol::connection::{CALL_CANCELLED, CANCEL, ProductVersion};
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::events::{CREDIT, EVENTS};
use goodfetch_protocol::home::{self, RUN_TRACE_CALLS, RUNS};
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::events::PAGE_ON;
use goodfetch_protocol::page::functions::PAGE_ADD_INIT_SCRIPT;
use goodfetch_protocol::page::session::RUN_NEW_SESSION;
use goodfetch_protocol::run::{RUN_FINISH, RUN_PROGRESS, RUN_START};
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{Notify, watch};

use crate::handler_page::NoBlocks;

/// Visibly fake non-secret test token written to a temporary `token_file`.
const TEST_TOKEN: &str = "browser-host-cancel-test-token-not-a-secret";

/// Holds Tokio's paused current-thread clock still during real loopback TCP
/// I/O (cf. `crates/goodfetch-engine/tests/it/held_clock.rs` and
/// `docs/testing/injection-and-determinism.md`), preventing Tokio's
/// paused-clock auto-advance from firing the 5s cancel-settlement timer early
/// on an idle poll cycle while real socket frames are in flight.
struct ClockHold {
    release: Option<std::sync::mpsc::Sender<()>>,
    task: Option<tokio::task::JoinHandle<bool>>,
}

impl ClockHold {
    fn acquire() -> Self {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let task = tokio::task::spawn_blocking(move || released.recv().is_err());
        Self {
            release: Some(release),
            task: Some(task),
        }
    }

    /// Releases the clock hold, advances the paused clock by `duration`, and
    /// re-acquires the hold for any subsequent real loopback TCP I/O.
    async fn advance(&mut self, duration: Duration) {
        drop(self.release.take());
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        tokio::time::advance(duration).await;
        *self = Self::acquire();
    }

    async fn finish(mut self) {
        drop(self.release.take());
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for ClockHold {
    fn drop(&mut self) {
        drop(self.release.take());
    }
}

/// Minimal `HandlerPages` stand-in that serves no local product pages.
struct NoServedPages;

impl HandlerPages for NoServedPages {
    fn value(
        &self,
        _run: &goodfetch_protocol::run::RunId,
        _session: &goodfetch_protocol::page::SessionId,
        _opening: goodfetch_page::page_value::PageOpening<'_>,
    ) -> goodfetch_page::page_value::PageValue {
        goodfetch_page::page_value::PageValue::empty()
    }

    fn observer(
        &self,
        _run: &goodfetch_protocol::run::RunId,
        _session: &goodfetch_protocol::page::SessionId,
        _opening: goodfetch_page::page_value::PageOpening<'_>,
    ) -> Option<goodfetch_page::page_value::Observer> {
        None
    }

    fn call(
        &self,
        _page_id: &PageId,
        _operation: &'static str,
        _params: goodfetch_engine::ReadParams<'_>,
        _context: &goodfetch_engine::CallContext,
    ) -> Option<goodfetch_engine::GuardAnswer> {
        None
    }
}

fn dependencies(env: &TestEnv) -> Dependencies {
    Dependencies {
        environment: BTreeMap::new(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(env.home().to_owned()),
        clock: Clock::paused(env.start_time()),
        entropy: Entropy::seeded(env.seed()),
        blocking: BlockingPolicy::Inline,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions::default(),
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
    }
}

fn build_engine() -> Engine {
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_page::contribution_with(
            (Vec::new(), Launcher::Executable),
            NoServedPages,
            Arc::new(NoBlocks),
        ));
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("1.4.0").expect("invariant: version"),
        channel: Channel::CratesIo,
    };
    Engine::new(identity, &composition)
        .expect("invariant: composition")
        .with_metrics(Metrics::none())
}

async fn write_json_line(writer: &mut ConnectionWriter, message: &Value) {
    let mut bytes = serde_json::to_vec(message).expect("invariant: JSON");
    bytes.push(b'\n');
    writer
        .write_all(&bytes)
        .await
        .expect("invariant: connection writable");
    writer.flush().await.expect("invariant: connection flushed");
}

async fn read_reply(
    lines: &mut tokio::io::Lines<BufReader<ConnectionReader>>,
    expected_id: i64,
) -> Value {
    loop {
        let line = lines
            .next_line()
            .await
            .expect("invariant: readable")
            .expect("invariant: engine replies");
        let message: Value = serde_json::from_str(&line).expect("invariant: valid JSON");
        if message["id"] == json!(expected_id) {
            return message;
        }
    }
}

/// How the scripted remote Browser host responds to `$/cancel` for an in-flight
/// `page.add_init_script` or `page.on`.
#[derive(Clone, Copy)]
enum RemoteCancelBehavior {
    /// Holds the remote `call_cancelled` reply until `release_cancel` fires,
    /// then marks the init script unregistered and replies `call_cancelled`.
    HoldUntilReleased,
    /// Holds until `release_cancel` fires, then replies `Ok({})` as if the
    /// remote call finished right before `$/cancel` took effect (ADR 0038).
    FinishBeforeCancel,
    /// Drops the TCP connection immediately when `$/cancel` arrives.
    DropConnection,
    /// Never replies to `$/cancel` (simulating a wedged remote host).
    NeverReply,
    /// On `$/cancel` for `page.on`, emits 48 `$/events` batches (>32 channel
    /// depth) followed by `Ok({})` (ADR 0038).
    StreamFloodThenOk,
    /// On `$/cancel` for `page.on`, emits 48 `$/events` batches (>32 channel
    /// depth) followed by `call_cancelled` (`by: "client"`).
    StreamFloodThenCancelled,
}

struct HostHandles {
    script_registered: Arc<watch::Sender<bool>>,
    reload_saw_registered: Arc<watch::Sender<bool>>,
    credit_received: Arc<Notify>,
    cancel_received: Arc<Notify>,
    release_cancel: Arc<Notify>,
}

impl HostHandles {
    fn new() -> Self {
        Self {
            script_registered: Arc::new(watch::Sender::new(false)),
            reload_saw_registered: Arc::new(watch::Sender::new(false)),
            credit_received: Arc::new(Notify::new()),
            cancel_received: Arc::new(Notify::new()),
            release_cancel: Arc::new(Notify::new()),
        }
    }
}

async fn write_stream_flood_batches(writer: &mut ConnectionWriter, call_id: &Value, count: u32) {
    for seq in 1..=count {
        write_json_line(
            writer,
            &json!({
                "jsonrpc": "2.0",
                "method": EVENTS,
                "params": {
                    "id": call_id,
                    "events": [{
                        "event": "page.console",
                        "position": seq,
                        "data": {
                            "page_id": "remote-p1",
                            "level": "log",
                            "text": format!("flood-{seq}"),
                        }
                    }]
                }
            }),
        )
        .await;
    }
}

async fn handle_host_cancel(
    writer: &mut ConnectionWriter,
    behavior: RemoteCancelBehavior,
    handles: &HostHandles,
    cancelled_id: Value,
) -> bool {
    handles.cancel_received.notify_one();
    match behavior {
        RemoteCancelBehavior::HoldUntilReleased => {
            handles.release_cancel.notified().await;
            handles.script_registered.send_replace(false);
            write_json_line(
                writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": cancelled_id,
                    "error": {
                        "code": -32000,
                        "message": "The call was cancelled by its Client.",
                        "data": {
                            "code": CALL_CANCELLED.name,
                            "retryable": false,
                            "by": "client",
                        }
                    }
                }),
            )
            .await;
            true
        }
        RemoteCancelBehavior::FinishBeforeCancel => {
            handles.release_cancel.notified().await;
            write_json_line(
                writer,
                &json!({ "jsonrpc": "2.0", "id": cancelled_id, "result": {} }),
            )
            .await;
            true
        }
        RemoteCancelBehavior::DropConnection => false,
        RemoteCancelBehavior::NeverReply => true,
        RemoteCancelBehavior::StreamFloodThenOk => {
            write_stream_flood_batches(writer, &cancelled_id, 48).await;
            write_json_line(
                writer,
                &json!({ "jsonrpc": "2.0", "id": cancelled_id, "result": {} }),
            )
            .await;
            true
        }
        RemoteCancelBehavior::StreamFloodThenCancelled => {
            write_stream_flood_batches(writer, &cancelled_id, 48).await;
            write_json_line(
                writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": cancelled_id,
                    "error": {
                        "code": -32000,
                        "message": "The call was cancelled by its Client.",
                        "data": {
                            "code": CALL_CANCELLED.name,
                            "retryable": false,
                            "by": "client",
                        }
                    }
                }),
            )
            .await;
            true
        }
    }
}

async fn run_scripted_browser_host(
    mut listener: DaemonListener,
    behavior: RemoteCancelBehavior,
    handles: HostHandles,
) {
    let conn = listener
        .accept()
        .await
        .expect("invariant: driving engine connects to scripted Browser host");
    let (reader, mut writer) = conn.split();
    let mut lines = BufReader::new(reader).lines();
    let mut active_call_id: Option<Value> = None;

    while let Some(line) = lines.next_line().await.expect("invariant: tcp readable") {
        let msg: Value = serde_json::from_str(&line).expect("invariant: valid JSON");
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            continue;
        };
        if method == CREDIT {
            if active_call_id.as_ref() == Some(&msg["params"]["id"]) {
                handles.credit_received.notify_one();
            }
            continue;
        }
        if method == CANCEL {
            let cancelled_id = msg["params"]["id"].clone();
            if active_call_id.as_ref() == Some(&cancelled_id) {
                if !handle_host_cancel(&mut writer, behavior, &handles, cancelled_id).await {
                    return;
                }
                active_call_id = None;
            }
            continue;
        }
        let Some(id) = msg.get("id").cloned() else {
            continue;
        };
        if !handle_host_request(&mut writer, method, id, &msg, &handles, &mut active_call_id).await
        {
            break;
        }
    }
}

async fn handle_host_request(
    writer: &mut ConnectionWriter,
    method: &str,
    id: Value,
    msg: &Value,
    handles: &HostHandles,
    init_script_id: &mut Option<Value>,
) -> bool {
    match method {
        "hello" => {
            write_json_line(
                writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "product": "collie",
                        "product_version": "1.4.0",
                        "protocol_version": PROTOCOL_VERSION.to_string(),
                        "engine_instance": "scripted-browser-host",
                    }
                }),
            )
            .await;
        }
        "run.start" => {
            let run_id = msg["params"]["run_id"].clone();
            write_json_line(
                writer,
                &json!({ "jsonrpc": "2.0", "id": id, "result": { "run_id": run_id } }),
            )
            .await;
        }
        "events.subscribe" => {}
        "run.new_session" => {
            write_json_line(
                writer,
                &json!({ "jsonrpc": "2.0", "id": id, "result": { "session_id": "remote-s1" } }),
            )
            .await;
        }
        "session.new_page" => {
            write_json_line(
                writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "session_id": "remote-s1", "page_id": "remote-p1" }
                }),
            )
            .await;
        }
        "page.add_init_script" => {
            handles.script_registered.send_replace(true);
            *init_script_id = Some(id);
        }
        "page.on" => {
            *init_script_id = Some(id);
        }
        "page.reload" => {
            if *handles.script_registered.borrow() {
                handles.reload_saw_registered.send_replace(true);
            }
            write_json_line(
                writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "url": "https://example.test/", "status": 200 }
                }),
            )
            .await;
        }
        "run.finish" => {
            write_json_line(writer, &json!({ "jsonrpc": "2.0", "id": id, "result": {} })).await;
            return false;
        }
        other => {
            write_json_line(
                writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32601,
                        "message": format!("unexpected method `{other}`"),
                        "data": { "code": "method_not_found", "retryable": false }
                    }
                }),
            )
            .await;
        }
    }
    true
}

async fn open_remote_page(
    writer: &mut ConnectionWriter,
    lines: &mut tokio::io::Lines<BufReader<ConnectionReader>>,
    run_id: &str,
    host_addr: &str,
    token_path: &Path,
    personal_connect: Option<&Notify>,
) -> String {
    write_json_line(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "hello",
            "params": {
                "protocol_version": PROTOCOL_VERSION.to_string(),
                "surface": "rust",
                "needs": "collie",
                "product_version": "1.4.0",
            }
        }),
    )
    .await;
    let hello = read_reply(lines, 0).await;
    assert_eq!(hello["result"]["product"], "collie", "{hello}");

    let mut host = json!({
        "address": host_addr,
        "token_file": token_path.to_string_lossy(),
    });
    if personal_connect.is_some() {
        host["mode"] = json!("personal");
    }
    write_json_line(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": RUN_START.name,
            "params": {
                "run_id": run_id,
                "settings": { "browser": { "host": host } }
            }
        }),
    )
    .await;
    let started = read_reply(lines, 1).await;
    assert!(started["result"].is_object(), "{started}");

    write_json_line(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": RUN_NEW_SESSION.name,
            "params": { "run_id": run_id }
        }),
    )
    .await;
    if let Some(connect_now) = personal_connect {
        connect_now.notify_one();
    }
    let session = read_reply(lines, 2).await;
    let session_id = session["result"]["session_id"]
        .as_str()
        .expect("session_id")
        .to_owned();

    write_json_line(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session.new_page",
            "params": { "session_id": session_id }
        }),
    )
    .await;
    let opened = read_reply(lines, 3).await;
    opened["result"]["page_id"]
        .as_str()
        .expect("page_id")
        .to_owned()
}

fn with_scripted_host<F, Fut>(behavior: RemoteCancelBehavior, run_id: &'static str, scenario: F)
where
    F: FnOnce(
        TestEnv,
        ConnectionWriter,
        tokio::io::Lines<BufReader<ConnectionReader>>,
        String,
        HostHandles,
        ClockHold,
    ) -> Fut,
    Fut: std::future::Future<Output = ClockHold>,
{
    let env = TestEnv::new();
    let token_path = env.folder().join("browser-host.token");
    std::fs::write(&token_path, TEST_TOKEN).expect("invariant: write token file");
    let engine = build_engine();
    let handles = HostHandles::new();
    let client_handles = HostHandles {
        script_registered: Arc::clone(&handles.script_registered),
        reload_saw_registered: Arc::clone(&handles.reload_saw_registered),
        credit_received: Arc::clone(&handles.credit_received),
        cancel_received: Arc::clone(&handles.cancel_received),
        release_cancel: Arc::clone(&handles.release_cancel),
    };

    goodfetch_test_support::runtime().block_on(async {
        let clock_hold = ClockHold::acquire();
        let (listener, endpoint) = Network::Os
            .listen_at("127.0.0.1:0".parse().expect("invariant: loopback addr"))
            .await
            .expect("invariant: loopback listener");
        let DaemonEndpoint::Tcp(addr) = endpoint else {
            panic!("expected TCP endpoint");
        };
        let host = run_scripted_browser_host(listener, behavior, handles);
        let (network, dialer) = transport::in_memory();
        let deps = dependencies(&env);
        let client = async {
            let (reader, mut writer) = dialer
                .connect()
                .await
                .expect("invariant: engine listens")
                .split();
            let mut lines = BufReader::new(reader).lines();
            let page_id = open_remote_page(
                &mut writer,
                &mut lines,
                run_id,
                &addr.to_string(),
                &token_path,
                None,
            )
            .await;
            scenario(env, writer, lines, page_id, client_handles, clock_hold).await
        };

        let (served, (), clock_hold) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            host,
            client
        );
        clock_hold.finish().await;
        served.expect("invariant: engine ran");
    });
}

/// Cancelling a `page.add_init_script` call forwarded to a Browser host waits
/// until the remote Browser host settles the cancellation before replying
/// `call_cancelled` to the Client, so a subsequent `page.reload` never runs
/// while the cancelled init script is still registered.
#[test]
fn browser_host_cancel_settles_remotely_before_answering_client() {
    with_scripted_host(
        RemoteCancelBehavior::HoldUntilReleased,
        "run-cancel-race",
        |_env, mut writer, mut lines, page_id, handles, clock_hold| async move {
            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": PAGE_ADD_INIT_SCRIPT.name,
                    "params": {
                        "page_id": page_id,
                        "function": "(mark) => { window.initScriptMark = mark; }",
                        "arg": "cancelled at once",
                    }
                }),
            )
            .await;
            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "method": CANCEL,
                    "params": { "id": 4 }
                }),
            )
            .await;

            handles.cancel_received.notified().await;

            let cancelled = {
                let mut reply_fut = std::pin::pin!(read_reply(&mut lines, 4));
                for _ in 0..16 {
                    tokio::select! {
                        biased;
                        premature = &mut reply_fut => {
                            panic!(
                                "driving engine replied before remote Browser host settled cancel: {premature}"
                            );
                        }
                        () = tokio::task::yield_now() => {}
                    }
                }
                handles.release_cancel.notify_one();
                reply_fut.await
            };
            assert_eq!(
                cancelled["error"]["data"]["code"],
                json!(CALL_CANCELLED.name),
                "{cancelled}"
            );

            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": "page.reload",
                    "params": { "page_id": page_id }
                }),
            )
            .await;
            let reloaded = read_reply(&mut lines, 5).await;
            assert!(reloaded["result"].is_object(), "{reloaded}");
            assert!(
                !*handles.reload_saw_registered.borrow(),
                "page.reload raced remote cancel teardown and saw the init script still registered"
            );

            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 6,
                    "method": RUN_FINISH.name,
                    "params": { "run_id": "run-cancel-race" }
                }),
            )
            .await;
            let _ = read_reply(&mut lines, 6).await;
            writer.shutdown().await.expect("invariant: shutdown");
            clock_hold
        },
    );
}

/// A raw call (`_meta.raw = true`) cancelled through a Browser host also waits
/// for remote cancel settlement and flushes `trace/calls.jsonl` before replying
/// `call_cancelled` (ADR 0099).
#[test]
fn browser_host_raw_call_cancel_settles_remotely_and_flushes_trace() {
    with_scripted_host(
        RemoteCancelBehavior::HoldUntilReleased,
        "run-cancel-raw",
        |env, mut writer, mut lines, page_id, handles, clock_hold| async move {
            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": PAGE_ADD_INIT_SCRIPT.name,
                    "params": {
                        "_meta": { "raw": true },
                        "page_id": page_id,
                        "function": "() => {}",
                    }
                }),
            )
            .await;
            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "method": CANCEL,
                    "params": { "id": 4 }
                }),
            )
            .await;

            handles.cancel_received.notified().await;

            let cancelled = {
                let mut reply_fut = std::pin::pin!(read_reply(&mut lines, 4));
                for _ in 0..16 {
                    tokio::select! {
                        biased;
                        premature = &mut reply_fut => {
                            panic!(
                                "driving engine answered raw call before remote cancel settled: {premature}"
                            );
                        }
                        () = tokio::task::yield_now() => {}
                    }
                }
                handles.release_cancel.notify_one();
                reply_fut.await
            };
            assert_eq!(
                cancelled["error"]["data"]["code"],
                json!(CALL_CANCELLED.name),
                "{cancelled}"
            );

            let calls_path = home::per_major(
                env.home(),
                &ProductVersion::parse("1.4.0").expect("invariant: version"),
            )
            .join(RUNS)
            .join("run-cancel-raw")
            .join(RUN_TRACE_CALLS);
            let trace = std::fs::read_to_string(&calls_path).expect("trace/calls.jsonl written");
            let entries: Vec<Value> = trace
                .lines()
                .map(|line| serde_json::from_str(line).expect("valid trace json"))
                .collect();
            assert_eq!(entries.len(), 1, "{entries:?}");
            assert_eq!(entries[0]["operation"], json!(PAGE_ADD_INIT_SCRIPT.name));
            assert_eq!(entries[0]["ended"], json!({ "failed": "call_cancelled" }));

            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": RUN_FINISH.name,
                    "params": { "run_id": "run-cancel-raw" }
                }),
            )
            .await;
            let _ = read_reply(&mut lines, 5).await;
            writer.shutdown().await.expect("invariant: shutdown");
            clock_hold
        },
    );
}

/// If the remote Browser host already completed a call before `$/cancel` took
/// effect, the driving engine preserves the normal result (ADR 0038).
#[test]
fn browser_host_cancel_preserves_result_when_remote_call_already_finished() {
    with_scripted_host(
        RemoteCancelBehavior::FinishBeforeCancel,
        "run-cancel-finished",
        |_env, mut writer, mut lines, page_id, handles, clock_hold| async move {
            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": PAGE_ADD_INIT_SCRIPT.name,
                    "params": {
                        "page_id": page_id,
                        "function": "() => {}",
                    }
                }),
            )
            .await;
            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "method": CANCEL,
                    "params": { "id": 4 }
                }),
            )
            .await;

            handles.cancel_received.notified().await;
            handles.release_cancel.notify_one();

            let reply = read_reply(&mut lines, 4).await;
            assert_eq!(reply["result"], json!({}), "{reply}");

            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": RUN_FINISH.name,
                    "params": { "run_id": "run-cancel-finished" }
                }),
            )
            .await;
            let _ = read_reply(&mut lines, 5).await;
            writer.shutdown().await.expect("invariant: shutdown");
            clock_hold
        },
    );
}

/// Dropping the remote Browser host link while settling `$/cancel` answers
/// `call_cancelled` (`by: "client"`) promptly instead of hanging or failing
/// with `browser_host_unreachable`.
#[test]
fn browser_host_cancel_returns_call_cancelled_when_link_drops() {
    with_scripted_host(
        RemoteCancelBehavior::DropConnection,
        "run-cancel-drop",
        |_env, mut writer, mut lines, page_id, handles, clock_hold| async move {
            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": PAGE_ADD_INIT_SCRIPT.name,
                    "params": {
                        "page_id": page_id,
                        "function": "() => {}",
                    }
                }),
            )
            .await;
            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "method": CANCEL,
                    "params": { "id": 4 }
                }),
            )
            .await;

            handles.cancel_received.notified().await;
            let reply = read_reply(&mut lines, 4).await;
            assert_eq!(
                reply["error"]["data"],
                json!({ "code": "call_cancelled", "retryable": false, "by": "client" }),
                "{reply}"
            );

            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": RUN_FINISH.name,
                    "params": { "run_id": "run-cancel-drop" }
                }),
            )
            .await;
            let _ = read_reply(&mut lines, 5).await;
            writer.shutdown().await.expect("invariant: shutdown");
            clock_hold
        },
    );
}

/// Dropping the remote Browser host link while settling `$/cancel` on a raw
/// call (`_meta.raw = true`) answers `call_cancelled` (`by: "client"`) without
/// panicking and flushes `trace/calls.jsonl` (ADR 0099).
#[test]
fn browser_host_raw_call_cancel_flushes_trace_when_link_drops() {
    with_scripted_host(
        RemoteCancelBehavior::DropConnection,
        "run-cancel-raw-drop",
        |env, mut writer, mut lines, page_id, handles, clock_hold| async move {
            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": PAGE_ADD_INIT_SCRIPT.name,
                    "params": {
                        "_meta": { "raw": true },
                        "page_id": page_id,
                        "function": "() => {}",
                    }
                }),
            )
            .await;
            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "method": CANCEL,
                    "params": { "id": 4 }
                }),
            )
            .await;

            handles.cancel_received.notified().await;
            let reply = read_reply(&mut lines, 4).await;
            assert_eq!(
                reply["error"]["data"],
                json!({ "code": "call_cancelled", "retryable": false, "by": "client" }),
                "{reply}"
            );

            let calls_path = home::per_major(
                env.home(),
                &ProductVersion::parse("1.4.0").expect("invariant: version"),
            )
            .join(RUNS)
            .join("run-cancel-raw-drop")
            .join(RUN_TRACE_CALLS);
            let trace = std::fs::read_to_string(&calls_path).expect("trace/calls.jsonl written");
            let entries: Vec<Value> = trace
                .lines()
                .map(|line| serde_json::from_str(line).expect("valid trace json"))
                .collect();
            assert_eq!(entries.len(), 1, "{entries:?}");
            assert_eq!(entries[0]["operation"], json!(PAGE_ADD_INIT_SCRIPT.name));
            assert_eq!(entries[0]["ended"], json!({ "failed": "call_cancelled" }));

            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": RUN_FINISH.name,
                    "params": { "run_id": "run-cancel-raw-drop" }
                }),
            )
            .await;
            let _ = read_reply(&mut lines, 5).await;
            writer.shutdown().await.expect("invariant: shutdown");
            clock_hold
        },
    );
}

/// A wedged remote Browser host that never replies to `$/cancel` stays bounded
/// by the cancel-settlement deadline and answers `call_cancelled` (`by: "client"`).
#[test]
fn browser_host_cancel_is_bounded_when_remote_never_replies() {
    with_scripted_host(
        RemoteCancelBehavior::NeverReply,
        "run-cancel-timeout",
        |_env, mut writer, mut lines, page_id, handles, mut clock_hold| async move {
            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": PAGE_ADD_INIT_SCRIPT.name,
                    "params": {
                        "page_id": page_id,
                        "function": "() => {}",
                    }
                }),
            )
            .await;
            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "method": CANCEL,
                    "params": { "id": 4 }
                }),
            )
            .await;

            handles.cancel_received.notified().await;
            // Hold the paused clock until `$/cancel` actually crossed loopback
            // TCP, then release and advance past the 5s cancel-settlement bound
            // explicitly so auto-advance can never fire prematurely under load.
            let reply = {
                let mut reply_fut = std::pin::pin!(read_reply(&mut lines, 4));
                for _ in 0..16 {
                    tokio::select! {
                        biased;
                        premature = &mut reply_fut => {
                            panic!(
                                "driving engine replied before cancel settlement deadline elapsed: {premature}"
                            );
                        }
                        () = tokio::task::yield_now() => {}
                    }
                }
                clock_hold.advance(Duration::from_secs(6)).await;
                reply_fut.await
            };
            assert_eq!(
                reply["error"]["data"],
                json!({ "code": "call_cancelled", "retryable": false, "by": "client" }),
                "{reply}"
            );

            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": RUN_FINISH.name,
                    "params": { "run_id": "run-cancel-timeout" }
                }),
            )
            .await;
            let _ = read_reply(&mut lines, 5).await;
            writer.shutdown().await.expect("invariant: shutdown");
            clock_hold
        },
    );
}

fn run_streaming_flood_cancel(
    behavior: RemoteCancelBehavior,
    run_id: &'static str,
    assert_reply: impl FnOnce(&Value) + Send + 'static,
) {
    with_scripted_host(
        behavior,
        run_id,
        move |_env, mut writer, mut lines, page_id, handles, clock_hold| async move {
            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": PAGE_ON.name,
                    "params": {
                        "page_id": page_id,
                        "event": "console",
                    }
                }),
            )
            .await;
            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "method": CREDIT,
                    "params": { "id": 4, "credits": 256 }
                }),
            )
            .await;
            handles.credit_received.notified().await;

            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "method": CANCEL,
                    "params": { "id": 4 }
                }),
            )
            .await;
            handles.cancel_received.notified().await;

            // With `clock_hold` still active (0s elapsed), `LinkReader` must
            // unblock past all 48 `$/events` batches and deliver the reply.
            let reply = read_reply(&mut lines, 4).await;
            assert_reply(&reply);

            // Confirm the Browser host link stays responsive for later calls.
            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": "page.reload",
                    "params": { "page_id": page_id }
                }),
            )
            .await;
            let reloaded = read_reply(&mut lines, 5).await;
            assert!(reloaded["result"].is_object(), "{reloaded}");

            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 6,
                    "method": RUN_FINISH.name,
                    "params": { "run_id": run_id }
                }),
            )
            .await;
            let _ = read_reply(&mut lines, 6).await;
            writer.shutdown().await.expect("invariant: shutdown");
            clock_hold
        },
    );
}

/// Cancelling a streaming `page.on` call while >32 `$/events` batches are in
/// flight ahead of a completed `Ok({})` reply must not deadlock `LinkReader`
/// and must preserve the normal `Ok({})` result (ADR 0038).
#[test]
fn browser_host_streaming_cancel_preserves_ok_past_32_event_batches() {
    run_streaming_flood_cancel(
        RemoteCancelBehavior::StreamFloodThenOk,
        "run-cancel-stream-ok",
        |reply| assert_eq!(reply["result"], json!({}), "{reply}"),
    );
}

/// Cancelling a streaming `page.on` call while >32 `$/events` batches are in
/// flight ahead of the remote `call_cancelled` reply must settle immediately
/// without stalling `LinkReader` for `CANCEL_SETTLE_TIMEOUT`.
#[test]
fn browser_host_streaming_cancel_settles_call_cancelled_past_32_event_batches() {
    run_streaming_flood_cancel(
        RemoteCancelBehavior::StreamFloodThenCancelled,
        "run-cancel-stream-err",
        |reply| {
            assert_eq!(
                reply["error"]["data"],
                json!({ "code": "call_cancelled", "retryable": false, "by": "client" }),
                "{reply}"
            );
        },
    );
}

async fn run_scripted_personal_host(
    addr: std::net::SocketAddr,
    connect_now: Arc<Notify>,
    drop_host: Arc<Notify>,
) {
    connect_now.notified().await;
    let conn = loop {
        match transport::connect_daemon(&DaemonEndpoint::Tcp(addr)).await {
            Ok(conn) => break conn,
            Err(_) => tokio::task::yield_now().await,
        }
    };
    let (reader, mut writer) = conn.split();
    let mut lines = BufReader::new(reader).lines();
    write_json_line(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "hello",
            "params": {
                "protocol_version": PROTOCOL_VERSION.to_string(),
                "surface": "browser_host",
                "needs": "collie",
                "product_version": "1.4.0",
                "token": TEST_TOKEN,
            }
        }),
    )
    .await;
    let hello_reply = read_reply(&mut lines, 1).await;
    assert!(hello_reply["result"].is_object(), "{hello_reply}");

    let handles = HostHandles::new();
    let mut active_id = None;
    loop {
        tokio::select! {
            biased;
            () = drop_host.notified() => break,
            line = lines.next_line() => {
                let Some(line) = line.expect("invariant: tcp readable") else {
                    break;
                };
                let msg: Value = serde_json::from_str(&line).expect("invariant: json");
                let Some(method) = msg.get("method").and_then(Value::as_str) else {
                    continue;
                };
                let Some(id) = msg.get("id").cloned() else {
                    continue;
                };
                if !handle_host_request(&mut writer, method, id, &msg, &handles, &mut active_id)
                    .await
                {
                    break;
                }
            }
        }
    }
    let _ = writer.shutdown().await;
}

async fn wait_for_offline_pause(
    writer: &mut ConnectionWriter,
    lines: &mut tokio::io::Lines<BufReader<ConnectionReader>>,
    run_id: &str,
) {
    let mut next_progress_id = 100_i64;
    loop {
        write_json_line(
            writer,
            &json!({
                "jsonrpc": "2.0",
                "id": next_progress_id,
                "method": RUN_PROGRESS.name,
                "params": { "run_id": run_id }
            }),
        )
        .await;
        let progress = read_reply(lines, next_progress_id).await;
        next_progress_id += 1;
        if progress["result"]["pauses"].as_array().is_some_and(|p| {
            p.iter()
                .any(|pause| pause["reason"] == json!("your browser is offline"))
        }) {
            return;
        }
        tokio::task::yield_now().await;
    }
}

/// Cancelling a cancellable call waiting in `wait_if_offline` on an offline
/// `Personal` Browser host must return `call_cancelled` with `by: "client"`
/// (not `by: "program"`) under `CancelMode::Settle`.
#[test]
fn personal_browser_host_offline_cancel_reports_cancelled_by_client() {
    const RUN_ID: &str = "run-personal-offline-cancel";
    let env = TestEnv::new();
    let token_path = env.folder().join("personal-host.token");
    std::fs::write(&token_path, TEST_TOKEN).expect("invariant: write token file");
    let engine = build_engine();

    goodfetch_test_support::runtime().block_on(async {
        let clock_hold = ClockHold::acquire();
        let addr = {
            let (_probe, endpoint) = Network::Os
                .listen_at("127.0.0.1:0".parse().expect("invariant: loopback addr"))
                .await
                .expect("invariant: probe listener");
            let DaemonEndpoint::Tcp(addr) = endpoint else {
                panic!("expected TCP endpoint");
            };
            addr
        };
        let connect_now = Arc::new(Notify::new());
        let drop_host = Arc::new(Notify::new());
        let personal_host =
            run_scripted_personal_host(addr, Arc::clone(&connect_now), Arc::clone(&drop_host));
        let (network, dialer) = transport::in_memory();
        let deps = dependencies(&env);
        let client = async {
            let (reader, mut writer) = dialer
                .connect()
                .await
                .expect("invariant: engine listens")
                .split();
            let mut lines = BufReader::new(reader).lines();
            let page_id = open_remote_page(
                &mut writer,
                &mut lines,
                RUN_ID,
                &addr.to_string(),
                &token_path,
                Some(&connect_now),
            )
            .await;

            drop_host.notify_one();
            wait_for_offline_pause(&mut writer, &mut lines, RUN_ID).await;

            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": PAGE_ADD_INIT_SCRIPT.name,
                    "params": {
                        "page_id": page_id,
                        "function": "() => {}",
                    }
                }),
            )
            .await;
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "method": CANCEL,
                    "params": { "id": 4 }
                }),
            )
            .await;

            let reply = read_reply(&mut lines, 4).await;
            assert_eq!(
                reply["error"]["data"],
                json!({ "code": "call_cancelled", "retryable": false, "by": "client" }),
                "{reply}"
            );

            write_json_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": RUN_FINISH.name,
                    "params": { "run_id": RUN_ID }
                }),
            )
            .await;
            let _ = read_reply(&mut lines, 5).await;
            writer.shutdown().await.expect("invariant: shutdown");
            clock_hold
        };

        let (served, (), clock_hold) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            personal_host,
            client
        );
        clock_hold.finish().await;
        served.expect("invariant: engine ran");
    });
}
