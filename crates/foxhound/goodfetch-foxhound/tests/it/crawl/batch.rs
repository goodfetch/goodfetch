//! Indexed batch execution and delivery-cursor resume (`batch.start`,
//! `batch.append`, `batch.deliver`, `batch.snapshot`, `batch.retry`; spec
//! #4753, #4819, #4820) integration tests against a controlled loopback HTTP
//! origin with deterministic slow/fast synchronization and request-log oracle.
#![expect(
    clippy::disallowed_types,
    reason = "integration tests bind a loopback HTTP origin and coordinate threads with Condvar/Mutex"
)]

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use goodfetch_test_client::{Attached, HomeLayout};
use goodfetch_test_support::{TestEnv, cli};
use rstest::rstest;
use rusqlite::Connection;
use serde_json::{Value, json};

use crate::{FOXHOUND, attached};

#[derive(Clone)]
enum RouteAction {
    Html {
        status: u16,
        reason: &'static str,
        body: String,
    },
    Text {
        status: u16,
        reason: &'static str,
        body: String,
    },
    Flaky {
        failures: Arc<AtomicUsize>,
        ok_body: String,
    },
    Gated {
        gate: Arc<(Mutex<bool>, Condvar)>,
        body: String,
    },
}

/// Loopback HTTP/1.1 origin supporting concurrent connections, a deterministic
/// gate for slow-A / fast-B ordering, flaky responses for retry verification,
/// and a request-log oracle.
struct BatchOrigin {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<String>>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl BatchOrigin {
    fn start(routes: BTreeMap<String, RouteAction>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback batch origin");
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let routes = Arc::new(routes);

        let stop_loop = Arc::clone(&stop);
        let reqs_loop = Arc::clone(&requests);
        let routes_loop = Arc::clone(&routes);

        #[expect(
            clippy::disallowed_methods,
            reason = "test fixture runs a synchronous loopback HTTP accept loop on a dedicated thread"
        )]
        let thread = thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_loop.load(Ordering::Acquire) {
                    break;
                }
                let reqs = Arc::clone(&reqs_loop);
                let routes = Arc::clone(&routes_loop);
                #[expect(
                    clippy::disallowed_methods,
                    reason = "test fixture serves each loopback HTTP connection on a dedicated thread"
                )]
                thread::spawn(move || serve_connection(&mut stream, &reqs, &routes));
            }
        });

        Self {
            addr,
            stop,
            requests,
            thread: Some(thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn count(&self, path: &str) -> usize {
        self.requests
            .lock()
            .expect("batch test lock not poisoned")
            .iter()
            .filter(|entry| entry.as_str() == path)
            .count()
    }

    fn requests(&self) -> Vec<String> {
        self.requests
            .lock()
            .expect("batch test lock not poisoned")
            .clone()
    }
}

impl Drop for BatchOrigin {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn serve_connection(
    stream: &mut TcpStream,
    requests: &Arc<Mutex<Vec<String>>>,
    routes: &Arc<BTreeMap<String, RouteAction>>,
) {
    let mut buf = [0_u8; 4096];
    let mut raw = Vec::new();
    loop {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.windows(4).any(|w| w == b"\r\n\r\n") || raw.len() >= 16_384 {
                    break;
                }
            }
        }
    }
    let head = String::from_utf8_lossy(&raw);
    let Some(target) = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .map(str::to_owned)
    else {
        return;
    };
    requests
        .lock()
        .expect("batch test lock not poisoned")
        .push(target.clone());

    let (status, reason, content_type, body) = match routes.get(&target) {
        Some(RouteAction::Html {
            status,
            reason,
            body,
        }) => (*status, *reason, "text/html; charset=utf-8", body.clone()),
        Some(RouteAction::Text {
            status,
            reason,
            body,
        }) => (*status, *reason, "text/plain; charset=utf-8", body.clone()),
        Some(RouteAction::Flaky { failures, ok_body }) => {
            let prev = failures.try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                Some(n.saturating_sub(1))
            });
            if prev.unwrap_or(0) > 0 {
                (
                    500,
                    "Internal Server Error",
                    "text/plain; charset=utf-8",
                    "temporary failure".to_owned(),
                )
            } else {
                (200, "OK", "text/html; charset=utf-8", ok_body.clone())
            }
        }
        Some(RouteAction::Gated { gate, body }) => {
            let (lock, cvar) = &**gate;
            let mut open = lock.lock().expect("batch test lock not poisoned");
            while !*open {
                open = cvar.wait(open).expect("batch test lock not poisoned");
            }
            (200, "OK", "text/html; charset=utf-8", body.clone())
        }
        None => (
            404,
            "Not Found",
            "text/plain; charset=utf-8",
            "not found".to_owned(),
        ),
    };

    let wire = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(wire.as_bytes());
    let _ = stream.flush();
}

fn loopback_settings(extra: &Value) -> Value {
    let mut base = json!({
        "egress": { "private_ranges": ["127.0.0.1/32"] },
        "fetch": { "tier": "http" },
        "politeness": { "domain": { "delay": 0, "concurrency": 4 } },
    });
    if let (Some(base_obj), Some(extra_obj)) = (base.as_object_mut(), extra.as_object()) {
        for (k, v) in extra_obj {
            base_obj.insert(k.clone(), v.clone());
        }
    }
    base
}

fn release_gate(gate: &Arc<(Mutex<bool>, Condvar)>) {
    let (lock, cvar) = &**gate;
    let mut open = lock.lock().expect("batch test lock not poisoned");
    *open = true;
    cvar.notify_all();
}

/// Five-input batch `[slow A, fast B, B#frag, invalid URL, denied C]`:
/// - retains immutable positions 0..=4 (including invalid and refused inputs);
/// - proves duplicate correlation from Frontier admission identity with 1 fetch for B;
/// - delivers fast B and B#frag while slow A is still held at the origin barrier;
/// - resumes cleanly with a `DeliveryCursor` after disconnecting while A waits;
/// - reconciles all 5 positions in strict ascending order via count- and byte-bounded
///   `batch.snapshot`.
///
/// Covers: `operation:batch.start`, `operation:batch.deliver`, `operation:batch.snapshot`
#[test]
fn batch_five_input_delivery_order_duplicate_proof_cursor_resume_and_snapshot() {
    let env = TestEnv::new();
    let slow_gate = Arc::new((Mutex::new(false), Condvar::new()));
    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        RouteAction::Text {
            status: 200,
            reason: "OK",
            body: "User-agent: *\nAllow: /\n".to_owned(),
        },
    );
    routes.insert(
        "/slow-a".to_owned(),
        RouteAction::Gated {
            gate: Arc::clone(&slow_gate),
            body: "<html><body><main><h1>Slow A</h1><p>Slow body A.</p></main></body></html>"
                .to_owned(),
        },
    );
    routes.insert(
        "/fast-b".to_owned(),
        RouteAction::Html {
            status: 200,
            reason: "OK",
            body: "<html><body><main><h1>Fast B</h1><p>Fast body B.</p></main></body></html>"
                .to_owned(),
        },
    );
    let origin = BatchOrigin::start(routes);
    let mut engine = attached(&env);

    let started = engine.call(
        "batch-start",
        "batch.start",
        &json!({
            "run_id": "batch-five",
            "inputs": [
                { "url": origin.url("/slow-a") },
                { "url": origin.url("/fast-b") },
                { "url": origin.url("/fast-b#section-2") },
                { "url": "not a valid url" },
                { "url": "ftp://denied.example.test/blocked" },
            ],
            "settings": loopback_settings(&json!({})),
        }),
        &mut |handle| panic!("code-free batch must not dispatch handler: {handle}"),
    );
    assert!(started.get("error").is_none(), "{started}");
    let start_res = &started["result"];
    assert_eq!(start_res["accepted_positions"], json!(5));
    let positions = start_res["positions"].as_array().expect("positions array");
    assert_eq!(positions.len(), 5);
    assert_eq!(positions[0]["correlation"]["kind"], json!("admitted"));
    assert_eq!(positions[1]["correlation"]["kind"], json!("admitted"));
    assert_eq!(positions[2]["correlation"]["kind"], json!("duplicate_of"));
    assert_eq!(positions[2]["correlation"]["original_position"], json!(1));
    assert!(
        positions[2]["correlation"]["proof"]["matched_identity"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "duplicate correlation must carry Frontier admission identity proof: {}",
        positions[2]
    );
    assert_eq!(positions[3]["correlation"]["kind"], json!("invalid_input"));
    assert_eq!(positions[4]["correlation"]["kind"], json!("refused"));

    // Drain deliveries while slow A is STILL blocked at the origin barrier:
    // invalid(3), refused(4), fast-b(1), and duplicate(2) must all arrive before slow-a(0).
    let mut delivered_before_release = Vec::new();
    let mut cursor: Option<String> = None;
    while !delivered_before_release
        .iter()
        .any(|item: &Value| item["position"] == json!(1))
        || !delivered_before_release
            .iter()
            .any(|item: &Value| item["position"] == json!(2))
    {
        let mut params = json!({
            "run_id": "batch-five",
            "limit": 2,
            "wait": true,
        });
        if let Some(after) = &cursor {
            params["after"] = json!(after);
        }
        let page = engine.call("deliver-live", "batch.deliver", &params, &mut |handle| {
            panic!("unexpected handler: {handle}")
        });
        assert!(page.get("error").is_none(), "{page}");
        let items = page["result"]["items"].as_array().expect("items");
        assert!(items.len() <= 2, "{page}");
        delivered_before_release.extend(items.iter().cloned());
        if let Some(next) = page["result"]["next"].as_str() {
            cursor = Some(next.to_owned());
        }
    }
    assert!(
        !delivered_before_release
            .iter()
            .any(|item| item["position"] == json!(0)),
        "slow A must not have delivered before gate release: {delivered_before_release:?}"
    );
    let saved_cursor = cursor.expect("cursor recorded before gate release");
    assert_eq!(
        origin.count("/fast-b"),
        1,
        "duplicate B#frag must reuse single fetch of /fast-b"
    );

    // Release slow A and resume strictly from `saved_cursor`.
    release_gate(&slow_gate);
    let mut resumed_items = Vec::new();
    let mut next_cursor = Some(saved_cursor);
    loop {
        let mut params = json!({
            "run_id": "batch-five",
            "limit": 4,
            "wait": true,
        });
        if let Some(after) = &next_cursor {
            params["after"] = json!(after);
        }
        let page = engine.call("deliver-resume", "batch.deliver", &params, &mut |handle| {
            panic!("unexpected handler: {handle}")
        });
        assert!(page.get("error").is_none(), "{page}");
        let items = page["result"]["items"].as_array().expect("items");
        resumed_items.extend(items.iter().cloned());
        if let Some(next) = page["result"]["next"].as_str() {
            next_cursor = Some(next.to_owned());
        }
        if page["result"]["ended"] == json!(true) {
            break;
        }
    }
    assert!(
        resumed_items
            .iter()
            .any(|item| item["position"] == json!(0)),
        "resumed delivery stream must deliver slow A: {resumed_items:?}"
    );
    assert!(
        !resumed_items
            .iter()
            .any(|item| item["position"] == json!(1)),
        "resuming from cursor must not redeliver fast B: {resumed_items:?}"
    );

    // Reconcile all 5 positions with a count- and byte-bounded pinned snapshot.
    let mut snapshot_entries = Vec::new();
    let mut through_delivery: Option<u64> = None;
    let mut through_digest: Option<String> = None;
    let mut through_positions: Option<u64> = None;
    let mut after_position: Option<u64> = None;
    let mut pages_read = 0usize;
    loop {
        let mut params = json!({
            "run_id": "batch-five",
            "limit": 2,
            "max_bytes": 4096,
        });
        if let Some(td) = through_delivery {
            params["through_delivery"] = json!(td);
        }
        if let Some(digest) = &through_digest {
            params["through_digest"] = json!(digest);
        }
        if let Some(tp) = through_positions {
            params["through_positions"] = json!(tp);
        }
        if let Some(ap) = after_position {
            params["after_position"] = json!(ap);
        }
        let page = engine.call("snapshot-page", "batch.snapshot", &params, &mut |handle| {
            panic!("unexpected handler: {handle}")
        });
        assert!(page.get("error").is_none(), "{page}");
        let res = &page["result"];
        pages_read += 1;
        through_delivery = res["through_delivery"].as_u64();
        through_digest = res["through_digest"].as_str().map(str::to_owned);
        through_positions = res["total_positions"].as_u64();
        assert_eq!(res["complete"], json!(true), "{res}");
        let entries = res["entries"].as_array().expect("entries");
        assert!(entries.len() <= 2, "{page}");
        snapshot_entries.extend(entries.iter().cloned());
        match res["next_after_position"].as_u64() {
            Some(pos) => after_position = Some(pos),
            None => break,
        }
    }
    assert!(pages_read >= 3, "expected multi-page bounded snapshot");
    let ordered_positions: Vec<u64> = snapshot_entries
        .iter()
        .map(|entry| entry["position"].as_u64().unwrap())
        .collect();
    assert_eq!(ordered_positions, vec![0, 1, 2, 3, 4]);
    assert_eq!(snapshot_entries[0]["outcome"]["kind"], json!("succeeded"));
    assert_eq!(snapshot_entries[1]["outcome"]["kind"], json!("succeeded"));
    assert_eq!(snapshot_entries[2]["outcome"]["kind"], json!("succeeded"));
    assert_eq!(snapshot_entries[3]["kind"], json!("invalid_input"));
    assert_eq!(snapshot_entries[4]["kind"], json!("refused"));
    assert_eq!(origin.count("/fast-b"), 1);
}

// Invalid and refused inputs settle at admission. A third position keeps both views
// resumable even when the first two serialized rows fit exactly.
fn settled_batch(env: &TestEnv) -> Attached {
    let mut engine = attached(env);
    let started = engine.call(
        "start",
        "batch.start",
        &json!({
            "run_id": "batch-bytes",
            "inputs": [
                { "url": "not a valid url" },
                { "url": "ftp://denied.example.test/blocked" },
                { "url": "bad-3" },
            ],
        }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert_eq!(started["result"]["initial_upper_bound"], 3, "{started}");
    let finished = engine.call(
        "finish",
        "run.finish",
        &json!({ "run_id": "batch-bytes" }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert!(finished.get("error").is_none(), "{finished}");
    engine
}

#[rstest]
#[case::delivery_one_byte("batch.deliver", "items", |_| 1, 1)]
#[case::delivery_one_byte_short_of_two("batch.deliver", "items", |pair| pair - 1, 1)]
#[case::delivery_exactly_two("batch.deliver", "items", |pair| pair, 2)]
#[case::snapshot_one_byte("batch.snapshot", "entries", |_| 1, 1)]
#[case::snapshot_one_byte_short_of_two("batch.snapshot", "entries", |pair| pair - 1, 1)]
#[case::snapshot_exactly_two("batch.snapshot", "entries", |pair| pair, 2)]
fn a_byte_bounded_batch_page_resumes_after_the_last_returned_position(
    #[case] method: &str,
    #[case] key: &str,
    #[case] budget: fn(usize) -> usize,
    #[case] count: usize,
) {
    let env = TestEnv::new();
    let mut engine = settled_batch(&env);
    let full = engine.call(
        "full",
        method,
        &json!({ "run_id": "batch-bytes" }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    let rows = full["result"][key]
        .as_array()
        .expect("unbounded batch page");
    assert_eq!(rows.len(), 3, "{full}");
    let first_bytes = serde_json::to_vec(&rows[0]).unwrap().len();
    let second_bytes = serde_json::to_vec(&rows[1]).unwrap().len();
    assert!(
        first_bytes < second_bytes,
        "{method} fixture needs a larger second row, got {first_bytes} and {second_bytes} bytes"
    );
    let pair_bytes = first_bytes + second_bytes;

    let page = engine.call(
        "byte-bounded",
        method,
        &json!({ "run_id": "batch-bytes", "max_bytes": budget(pair_bytes) }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );

    let result = &page["result"];
    assert_eq!(result[key], json!(rows[..count]), "{page}");
    let last = &rows[count - 1];
    if method == "batch.deliver" {
        assert_eq!(result["ended"], json!(false), "{page}");
        assert_eq!(result["next"], last["cursor"], "{page}");
    } else {
        assert_eq!(result["next_after_position"], last["position"], "{page}");
    }
}

/// Malformed batch envelope (`inputs: []`) fails atomically with `invalid_params`
/// and creates zero positions / zero Run state.
///
/// Covers: `operation:batch.start`
#[test]
fn batch_malformed_envelope_fails_atomically_with_zero_positions() {
    let env = TestEnv::new();
    let mut engine = attached(&env);

    let refused = engine.call(
        "empty-batch",
        "batch.start",
        &json!({
            "run_id": "empty-batch-run",
            "inputs": [],
        }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert_eq!(
        refused["error"]["data"]["code"],
        json!("invalid_params"),
        "{refused}"
    );
    assert!(
        !HomeLayout::of(env.home())
            .run_file("empty-batch-run")
            .exists(),
        "malformed batch must create zero Run state"
    );
}

/// Explicit `batch.retry` updates an existing input position's latest outcome
/// without creating a new `InputPosition`, setting `attempt_superseded: true`.
///
/// Covers: `operation:batch.start`, `operation:batch.retry`, `operation:batch.snapshot`
#[test]
fn batch_retry_updates_existing_position_without_creating_new_position() {
    let env = TestEnv::new();
    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        RouteAction::Text {
            status: 200,
            reason: "OK",
            body: "User-agent: *\nAllow: /\n".to_owned(),
        },
    );
    routes.insert(
        "/flaky".to_owned(),
        RouteAction::Flaky {
            failures: Arc::new(AtomicUsize::new(1)),
            ok_body:
                "<html><body><main><h1>Recovered</h1><p>Second try ok.</p></main></body></html>"
                    .to_owned(),
        },
    );
    let origin = BatchOrigin::start(routes);
    let mut engine = attached(&env);

    let started = engine.call(
        "start-flaky",
        "batch.start",
        &json!({
            "run_id": "batch-retry-run",
            "inputs": [{ "url": origin.url("/flaky") }],
            "settings": loopback_settings(&json!({
                "crawl": { "retry": { "max": 0 } },
            })),
        }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert!(started.get("error").is_none(), "{started}");
    let report1 = engine.call(
        "finish-1",
        "run.finish",
        &json!({ "run_id": "batch-retry-run" }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert!(report1.get("error").is_none(), "{report1}");

    let before = engine.call(
        "snap-before",
        "batch.snapshot",
        &json!({ "run_id": "batch-retry-run" }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert_eq!(before["result"]["total_positions"], json!(1));
    assert_eq!(
        before["result"]["entries"][0]["outcome"]["kind"],
        json!("failed"),
        "{before}"
    );

    let retried = engine.call(
        "retry-0",
        "batch.retry",
        &json!({
            "run_id": "batch-retry-run",
            "positions": [0],
            "settings": loopback_settings(&json!({})),
        }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert!(retried.get("error").is_none(), "{retried}");
    assert_eq!(retried["result"]["retried_requests"], json!(1));
    assert_eq!(retried["result"]["retried_positions"], json!([0]));

    let report2 = engine.call(
        "finish-2",
        "run.finish",
        &json!({ "run_id": "batch-retry-run" }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert!(report2.get("error").is_none(), "{report2}");

    let after = engine.call(
        "snap-after",
        "batch.snapshot",
        &json!({ "run_id": "batch-retry-run" }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert_eq!(after["result"]["total_positions"], json!(1));
    let entry0 = &after["result"]["entries"][0];
    assert_eq!(entry0["position"], json!(0));
    assert_eq!(entry0["attempt_superseded"], json!(true));
    assert_eq!(entry0["outcome"]["kind"], json!("succeeded"));
    assert_eq!(
        entry0["record_refs"].as_array().map(Vec::len),
        Some(1),
        "{entry0}"
    );
}

/// Delivery cursor continuity across writer epoch move vs Checkpoint rollback
/// and foreign-batch refusal:
/// - foreign batch cursor fails with `cursor_invalid`;
/// - clean writer epoch move (identical `batch_deliveries`) continues cleanly
///   with ZERO extra origin requests;
/// - Checkpoint rollback replacing a delivery under the same `run_id`
///   invalidates the old cursor with `cursor_invalid`.
///
/// Covers: `operation:batch.deliver`, `error:cursor_invalid`
#[test]
fn batch_cursor_survives_epoch_move_and_rejects_foreign_and_rolled_back_history() {
    let env = TestEnv::new();
    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        RouteAction::Text {
            status: 200,
            reason: "OK",
            body: "User-agent: *\nAllow: /\n".to_owned(),
        },
    );
    routes.insert(
        "/p1".to_owned(),
        RouteAction::Html {
            status: 200,
            reason: "OK",
            body: "<html><body><main><h1>P1</h1></main></body></html>".to_owned(),
        },
    );
    routes.insert(
        "/p2".to_owned(),
        RouteAction::Html {
            status: 200,
            reason: "OK",
            body: "<html><body><main><h1>P2</h1></main></body></html>".to_owned(),
        },
    );
    let origin = BatchOrigin::start(routes);
    let mut engine = attached(&env);

    let s1 = engine.call(
        "start-1",
        "batch.start",
        &json!({
            "run_id": "batch-alpha",
            "inputs": [{ "url": origin.url("/p1") }, { "url": origin.url("/p2") }],
            "settings": loopback_settings(&json!({})),
        }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert!(s1.get("error").is_none(), "{s1}");
    let _ = engine.call(
        "finish-alpha",
        "run.finish",
        &json!({ "run_id": "batch-alpha" }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );

    let s2 = engine.call(
        "start-2",
        "batch.start",
        &json!({
            "run_id": "batch-beta",
            "inputs": [{ "url": origin.url("/p1") }],
            "settings": loopback_settings(&json!({})),
        }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert!(s2.get("error").is_none(), "{s2}");
    let _ = engine.call(
        "finish-beta",
        "run.finish",
        &json!({ "run_id": "batch-beta" }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );

    let first_page = engine.call(
        "deliver-1",
        "batch.deliver",
        &json!({ "run_id": "batch-alpha", "limit": 1 }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    let cursor_1 = first_page["result"]["items"][0]["cursor"]
        .as_str()
        .expect("cursor 1")
        .to_owned();
    let requests_before_reads = origin.requests().len();

    // 1. Foreign batch cursor refused with `cursor_invalid`.
    let foreign = engine.call(
        "deliver-foreign",
        "batch.deliver",
        &json!({ "run_id": "batch-beta", "after": cursor_1 }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert_eq!(
        foreign["error"]["data"]["code"],
        json!("cursor_invalid"),
        "{foreign}"
    );

    // 2. Clean writer epoch move (epoch N -> N+1 with unchanged batch_deliveries)
    //    must keep cursor valid with ZERO extra origin requests.
    let run_db = HomeLayout::of(env.home()).run_file("batch-alpha");
    {
        #[expect(
            clippy::disallowed_methods,
            reason = "test opens SQLite directly to seed or inspect fixture database"
        )]
        let conn = Connection::open(&run_db).unwrap();
        #[expect(
            clippy::disallowed_methods,
            reason = "test updates fixture SQLite row outside any Shared path"
        )]
        conn.execute("UPDATE run SET epoch = epoch + 1", [])
            .unwrap();
    }
    let after_epoch_move = engine.call(
        "deliver-after-epoch",
        "batch.deliver",
        &json!({ "run_id": "batch-alpha", "after": cursor_1, "limit": 10 }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert!(
        after_epoch_move.get("error").is_none(),
        "clean epoch move must not invalidate cursor: {after_epoch_move}"
    );
    assert_eq!(
        after_epoch_move["result"]["items"].as_array().map(Vec::len),
        Some(1),
        "{after_epoch_move}"
    );
    let cursor_2 = after_epoch_move["result"]["items"][0]["cursor"]
        .as_str()
        .expect("cursor 2")
        .to_owned();

    // 3. Checkpoint rollback replacing delivery #2 under the same `run_id`
    //    invalidates `cursor_2` with `cursor_invalid`.
    {
        #[expect(
            clippy::disallowed_methods,
            reason = "test opens SQLite directly to seed or inspect fixture database"
        )]
        let conn = Connection::open(&run_db).unwrap();
        let replaced_digest = vec![0xAAu8; 32];
        #[expect(
            clippy::disallowed_methods,
            reason = "test updates fixture SQLite row outside any Shared path"
        )]
        conn.execute(
            "UPDATE batch_deliveries SET chain_digest = ?1 WHERE delivery_seq = 2",
            [replaced_digest],
        )
        .unwrap();
    }
    let after_rollback = engine.call(
        "deliver-after-rollback",
        "batch.deliver",
        &json!({ "run_id": "batch-alpha", "after": cursor_2 }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert_eq!(
        after_rollback["error"]["data"]["code"],
        json!("cursor_invalid"),
        "rollback replacing committed delivery must invalidate cursor: {after_rollback}"
    );
    assert_eq!(
        origin.requests().len(),
        requests_before_reads,
        "batch.deliver reads and refusals must trigger zero URL visits"
    );
}

/// Live `batch.append` assigns contiguous positions, stays invisible to an
/// already-pinned `batch.snapshot`, becomes visible in a fresh snapshot, and
/// fails cleanly with `run_not_found` once the batch closes.
///
/// Covers: `operation:batch.append`, `operation:batch.snapshot`
#[test]
fn batch_append_keeps_pinned_snapshot_stable_and_fails_cleanly_after_close() {
    let env = TestEnv::new();
    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        RouteAction::Text {
            status: 200,
            reason: "OK",
            body: "User-agent: *\nAllow: /\n".to_owned(),
        },
    );
    routes.insert(
        "/a".to_owned(),
        RouteAction::Html {
            status: 200,
            reason: "OK",
            body: "<html><body><main><h1>A</h1></main></body></html>".to_owned(),
        },
    );
    routes.insert(
        "/b".to_owned(),
        RouteAction::Html {
            status: 200,
            reason: "OK",
            body: "<html><body><main><h1>B</h1></main></body></html>".to_owned(),
        },
    );
    routes.insert(
        "/c".to_owned(),
        RouteAction::Html {
            status: 200,
            reason: "OK",
            body: "<html><body><main><h1>C</h1></main></body></html>".to_owned(),
        },
    );
    let origin = BatchOrigin::start(routes);
    let mut engine = attached(&env);

    let started = engine.call(
        "start-ka",
        "batch.start",
        &json!({
            "run_id": "batch-append-run",
            "inputs": [{ "url": origin.url("/a") }, { "url": origin.url("/b") }],
            "settings": loopback_settings(&json!({ "crawl": { "keep_alive": true } })),
        }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert!(started.get("error").is_none(), "{started}");

    // Pin page 1 at 2 positions before appending a 3rd input.
    let page1 = engine.call(
        "snap-p1",
        "batch.snapshot",
        &json!({ "run_id": "batch-append-run", "limit": 1 }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert!(page1.get("error").is_none(), "{page1}");
    let p1 = &page1["result"];
    assert_eq!(p1["total_positions"], json!(2));
    assert_eq!(p1["entries"].as_array().map(Vec::len), Some(1));
    assert_eq!(p1["next_after_position"], json!(0));

    // Append a 3rd input while live.
    let appended = engine.call(
        "append-c",
        "batch.append",
        &json!({
            "run_id": "batch-append-run",
            "inputs": [{ "url": origin.url("/c") }],
        }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert!(appended.get("error").is_none(), "{appended}");
    assert_eq!(appended["result"]["first_position"], json!(2));
    assert_eq!(appended["result"]["accepted_positions"], json!(1));

    // Page 2 of the pinned view must NOT see appended position 2.
    let mut p2_params = json!({
        "run_id": "batch-append-run",
        "through_delivery": p1["through_delivery"],
        "through_positions": p1["total_positions"],
        "after_position": p1["next_after_position"],
        "limit": 10,
    });
    if let Some(digest) = p1["through_digest"].as_str() {
        p2_params["through_digest"] = json!(digest);
    }
    let page2 = engine.call("snap-p2", "batch.snapshot", &p2_params, &mut |handle| {
        panic!("unexpected handler: {handle}")
    });
    assert!(page2.get("error").is_none(), "{page2}");
    assert_eq!(page2["result"]["total_positions"], json!(2));
    assert_eq!(page2["result"]["entries"].as_array().map(Vec::len), Some(1));
    assert_eq!(page2["result"]["entries"][0]["position"], json!(1));
    assert!(
        page2["result"].get("next_after_position").is_none()
            || page2["result"]["next_after_position"].is_null()
    );

    // Finish the keep-alive batch and confirm fresh snapshot sees all 3 positions.
    let finished = engine.call(
        "finish-ka",
        "run.finish",
        &json!({ "run_id": "batch-append-run" }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert!(finished.get("error").is_none(), "{finished}");

    let fresh = engine.call(
        "snap-fresh",
        "batch.snapshot",
        &json!({ "run_id": "batch-append-run" }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert_eq!(fresh["result"]["total_positions"], json!(3));
    assert_eq!(fresh["result"]["complete"], json!(true));

    // Appending after closure fails cleanly with `run_not_found` and creates zero orphaned positions.
    let closed_append = engine.call(
        "append-after-close",
        "batch.append",
        &json!({
            "run_id": "batch-append-run",
            "inputs": [{ "url": origin.url("/a") }],
        }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert_eq!(
        closed_append["error"]["data"]["code"],
        json!("run_not_found"),
        "{closed_append}"
    );
    let after_refusal = engine.call(
        "snap-after-refusal",
        "batch.snapshot",
        &json!({ "run_id": "batch-append-run" }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert_eq!(after_refusal["result"]["total_positions"], json!(3));
}

/// Detaching a batch on an Attached engine fails with `detach_unsupported`;
/// CLI `batch start`, `batch deliver`, `batch snapshot`, and `batch retry`
/// execute cleanly under `--json`.
///
/// Covers: `operation:batch.start`, `command:batch.start`, `command:batch.deliver`, `command:batch.snapshot`, `command:batch.retry`
#[test]
fn batch_detach_refused_on_attached_engine_and_cli_batch_subcommands_work() {
    let env = TestEnv::new();
    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        RouteAction::Text {
            status: 200,
            reason: "OK",
            body: "User-agent: *\nAllow: /\n".to_owned(),
        },
    );
    routes.insert(
        "/one".to_owned(),
        RouteAction::Html {
            status: 200,
            reason: "OK",
            body: "<html><body><main><h1>One</h1><p>CLI batch body.</p></main></body></html>"
                .to_owned(),
        },
    );
    let origin = BatchOrigin::start(routes);

    // 1. Detached batch on Attached engine -> `detach_unsupported`.
    let mut engine = attached(&env);
    let detach_err = engine.call(
        "detach-attached",
        "batch.start",
        &json!({
            "run_id": "detach-refused",
            "inputs": [{ "url": origin.url("/one") }],
            "detached": true,
            "settings": loopback_settings(&json!({})),
        }),
        &mut |handle| panic!("unexpected handler: {handle}"),
    );
    assert_eq!(
        detach_err["error"]["data"]["code"],
        json!("detach_unsupported"),
        "{detach_err}"
    );
    let _ = engine.finished();

    // 2. CLI `batch start` / `batch snapshot` / `batch deliver` / `batch retry`.
    let settings_path = env.folder().join("batch-settings.json");
    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous CLI integration test writes a temporary settings fixture file"
    )]
    std::fs::write(&settings_path, loopback_settings(&json!({})).to_string()).unwrap();
    let settings_arg = settings_path.to_str().unwrap();

    let started = cli(&env, FOXHOUND)
        .args([
            "batch",
            "start",
            &origin.url("/one"),
            "--run-id",
            "cli-batch-1",
            "--settings",
            settings_arg,
            "--json",
        ])
        .run()
        .unwrap();
    assert_eq!(started.exit, Some(0), "batch start failed: {started:?}");
    let started_json: Value = serde_json::from_str(started.stdout.trim()).unwrap();
    assert_eq!(started_json["run_id"], json!("cli-batch-1"));
    assert_eq!(started_json["accepted_positions"], json!(1));

    let snapshot = cli(&env, FOXHOUND)
        .args(["batch", "snapshot", "--run-id", "cli-batch-1", "--json"])
        .run()
        .unwrap();
    assert_eq!(
        snapshot.exit,
        Some(0),
        "batch snapshot failed: {snapshot:?}"
    );
    let snapshot_json: Value = serde_json::from_str(snapshot.stdout.trim()).unwrap();
    assert_eq!(snapshot_json["total_positions"], json!(1));

    let delivered = cli(&env, FOXHOUND)
        .args(["batch", "deliver", "--run-id", "cli-batch-1", "--json"])
        .run()
        .unwrap();
    assert_eq!(
        delivered.exit,
        Some(0),
        "batch deliver failed: {delivered:?}"
    );
    let delivered_json: Value = serde_json::from_str(delivered.stdout.trim()).unwrap();
    assert_eq!(delivered_json["run_id"], json!("cli-batch-1"));

    let retried = cli(&env, FOXHOUND)
        .args(["batch", "retry", "--run-id", "cli-batch-1", "--json"])
        .run()
        .unwrap();
    assert_eq!(retried.exit, Some(0), "batch retry failed: {retried:?}");
    let retried_json: Value = serde_json::from_str(retried.stdout.trim()).unwrap();
    assert_eq!(retried_json["retried_requests"], json!(0));
}

struct BatchDaemonAlwaysPick;

impl goodfetch_engine::daemon::Succession for BatchDaemonAlwaysPick {
    fn is_pick(&self) -> bool {
        true
    }

    fn begin_handover(&self) -> Box<dyn Send> {
        Box::new(())
    }
}

/// Named token authorization on batch operations (#4820, ADR 0149):
/// - a read-only Named token is rejected on `batch.start` with
///   `token_not_authorized` (`reason: "read_only_scope"`) and creates zero Run state;
/// - the same read-only token may read deliveries of a Named-token-owned batch
///   via `batch.deliver`;
/// - revoking that token mid-wait while `batch.deliver(wait: true)` is parked
///   causes the wait loop to fail immediately on wakeup with
///   `token_not_authorized` (`reason: "revoked"`) without leaking the post-revocation
///   delivery, while an unrevoked full token continues reading cleanly.
///
/// Covers: `operation:batch.start`, `operation:batch.deliver`, `error:token_not_authorized`
#[test]
fn batch_named_token_rejects_read_only_start_and_mid_wait_revocation() {
    use std::path::Path;
    use std::time::Duration;

    use goodfetch_engine::accounts::{AccountsStore, TokenScope};
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::daemon::{DaemonEnd, DaemonOptions, Drain, Holds};
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::ops::Ops;
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::tasks::BlockingPolicy;
    use goodfetch_engine::transport::{
        self, ConnectionReader, ConnectionWriter, InMemoryDialer, Network,
    };
    use goodfetch_engine::{Channel, Dependencies, Engine, Identity};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::{HELLO, ProductVersion, Surface};
    use goodfetch_protocol::daemon::DaemonEndpoint;
    use goodfetch_test_client::Hello;
    use jiff::Timestamp;
    use secrecy::SecretString;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    const DAEMON_TOKEN: &str = "batch-auth-daemon-token";
    const WRITER_TOKEN: &str = "batch-auth-writer-token";
    const OBSERVER_TOKEN: &str = "batch-auth-observer-token";
    const PRODUCT_VERSION: &str = "1.4.0";

    struct LineClient {
        lines: tokio::io::Lines<BufReader<ConnectionReader>>,
        writer: ConnectionWriter,
    }

    impl LineClient {
        async fn connect(dialer: &InMemoryDialer, token: &str) -> Self {
            let (reader, writer) = dialer.connect().await.unwrap().split();
            let mut client = Self {
                lines: BufReader::new(reader).lines(),
                writer,
            };
            let hello = Hello::needing(Product::Foxhound)
                .surface(Surface::Rust)
                .with(|params| {
                    params.product_version = ProductVersion::parse(PRODUCT_VERSION).unwrap();
                    params.token = Some(token.to_owned());
                })
                .params();
            let greeted = client.call("hello", HELLO, hello).await;
            assert!(greeted.get("result").is_some(), "hello failed: {greeted}");
            client
        }

        async fn send_req(&mut self, id: &str, method: &str, params: Value) {
            let line = format!(
                "{}\n",
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": method,
                    "params": params,
                })
            );
            self.writer.write_all(line.as_bytes()).await.unwrap();
            self.writer.flush().await.unwrap();
        }

        async fn next_json(&mut self) -> Value {
            let line = self
                .lines
                .next_line()
                .await
                .unwrap()
                .expect("daemon connection remained open");
            serde_json::from_str(&line).unwrap()
        }

        async fn call(&mut self, id: &str, method: &str, params: Value) -> Value {
            self.send_req(id, method, params).await;
            self.next_json().await
        }
    }

    let env = TestEnv::new();
    let slow_gate = Arc::new((Mutex::new(false), Condvar::new()));
    let mut routes = BTreeMap::new();
    routes.insert(
        "/robots.txt".to_owned(),
        RouteAction::Text {
            status: 200,
            reason: "OK",
            body: "User-agent: *\nAllow: /\n".to_owned(),
        },
    );
    routes.insert(
        "/slow-a".to_owned(),
        RouteAction::Gated {
            gate: Arc::clone(&slow_gate),
            body: "<html><body><main><h1>Slow A</h1></main></body></html>".to_owned(),
        },
    );
    routes.insert(
        "/fast-b".to_owned(),
        RouteAction::Html {
            status: 200,
            reason: "OK",
            body: "<html><body><main><h1>Fast B</h1></main></body></html>".to_owned(),
        },
    );
    let origin = BatchOrigin::start(routes);

    let accounts_path = env.home().join("1").join("accounts-store.sqlite");
    let accounts = AccountsStore::open(&accounts_path, None).unwrap();
    let now: Timestamp = "2026-01-05T09:00:00Z".parse().unwrap();
    accounts
        .add_scoped_named_token(
            "batch-writer",
            &SecretString::from(WRITER_TOKEN),
            TokenScope::Full,
            now,
        )
        .unwrap();
    accounts
        .add_scoped_named_token(
            "batch-observer",
            &SecretString::from(OBSERVER_TOKEN),
            TokenScope::ReadOnly,
            now,
        )
        .unwrap();
    let revocations = accounts.revocations();

    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse(PRODUCT_VERSION).unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = goodfetch_foxhound::composition();
    let engine = Engine::new(identity, &composition).unwrap();

    let runtime = goodfetch_test_support::real_time_runtime();
    runtime.block_on(async {
        let (network, dialer) = transport::in_memory();
        let (listener, _) = Network::InMemory(network)
            .listen(Path::new("batch-auth-daemon.sock"))
            .unwrap();
        let dependencies = Dependencies {
            environment: BTreeMap::new(),
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: Home::new(env.home().to_owned()),
            clock: Clock::system(),
            entropy: Entropy::from_os().unwrap(),
            blocking: BlockingPolicy::Threads,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
        };
        let daemon_options = DaemonOptions {
            token: DAEMON_TOKEN.to_owned(),
            endpoint: DaemonEndpoint::Unix("batch-auth-daemon.sock".into()),
            pid: 4243,
            idle_timeout: Duration::from_secs(600),
            keep_alive: false,
            holds: Holds::new(),
            succession: Arc::new(BatchDaemonAlwaysPick),
            drain: Drain {
                asked: None,
                grace: Duration::from_secs(30),
            },
            install: None,
            ops: Ops::default(),
            websocket: None,
            live_view: None,
            accounts: Some(accounts),
            http_listener: None,
        };

        let scenario = async {
            let mut observer = LineClient::connect(&dialer, OBSERVER_TOKEN).await;
            let mut writer = LineClient::connect(&dialer, WRITER_TOKEN).await;

            // 1. Read-only Named token is rejected on `batch.start`.
            let denied = observer
                .call(
                    "ro-start",
                    "batch.start",
                    json!({
                        "run_id": "batch-auth-denied",
                        "inputs": [{ "url": origin.url("/fast-b") }],
                        "settings": loopback_settings(&json!({})),
                    }),
                )
                .await;
            assert_eq!(
                denied["error"]["data"]["code"],
                json!("token_not_authorized"),
                "{denied}"
            );
            assert_eq!(
                denied["error"]["data"]["reason"],
                json!("read_only_scope"),
                "{denied}"
            );
            assert_eq!(
                denied["error"]["data"]["operation"],
                json!("batch.start"),
                "{denied}"
            );
            assert!(
                !HomeLayout::of(env.home())
                    .run_file("batch-auth-denied")
                    .exists(),
                "rejected batch.start must create zero Run state"
            );

            // 2. Full Named token starts the live batch with slow-a + fast-b.
            let started = writer
                .call(
                    "full-start",
                    "batch.start",
                    json!({
                        "run_id": "batch-auth-live",
                        "inputs": [
                            { "url": origin.url("/slow-a") },
                            { "url": origin.url("/fast-b") },
                        ],
                        "settings": loopback_settings(&json!({})),
                    }),
                )
                .await;
            assert!(started.get("error").is_none(), "{started}");

            // 3. Read-only Named token reads fast-b via `batch.deliver` (same TokenHolder class).
            let mut cursor_after_b: Option<String> = None;
            let mut seen_fast_b = false;
            while !seen_fast_b {
                let mut params = json!({
                    "run_id": "batch-auth-live",
                    "limit": 2,
                    "wait": true,
                });
                if let Some(after) = &cursor_after_b {
                    params["after"] = json!(after);
                }
                let page = observer
                    .call("obs-deliver-1", "batch.deliver", params)
                    .await;
                assert!(page.get("error").is_none(), "{page}");
                let items = page["result"]["items"].as_array().expect("items");
                if items.iter().any(|item| item["position"] == json!(1)) {
                    seen_fast_b = true;
                }
                if let Some(next) = page["result"]["next"].as_str() {
                    cursor_after_b = Some(next.to_owned());
                }
            }
            let cursor_after_b = cursor_after_b.expect("cursor recorded after fast-b");

            // 4. Park `observer` inside `batch.deliver(wait: true)` while slow-a is gated.
            // Pipeline a `batch.snapshot` probe immediately after so its reply proves
            // `deliver-wait` already passed RPC dispatch authority checks.
            observer
                .send_req(
                    "deliver-wait",
                    "batch.deliver",
                    json!({
                        "run_id": "batch-auth-live",
                        "after": cursor_after_b,
                        "limit": 2,
                        "wait": true,
                    }),
                )
                .await;
            observer
                .send_req(
                    "probe-dispatched",
                    "batch.snapshot",
                    json!({
                        "run_id": "batch-auth-live",
                        "limit": 1,
                    }),
                )
                .await;
            let probe = observer.next_json().await;
            assert_eq!(probe["id"], json!("probe-dispatched"), "{probe}");
            assert!(probe.get("error").is_none(), "{probe}");

            // Confirm `deliver-wait` is still actively waiting (slow-a gate is closed).
            assert!(
                tokio::time::timeout(Duration::from_millis(50), observer.next_json())
                    .await
                    .is_err(),
                "deliver-wait must stay parked while slow-a is gated"
            );

            // 5. Revoke observer mid-wait and release slow-a to wake `reader.changed()`.
            revocations.mark_revoked("batch-observer");
            release_gate(&slow_gate);

            let revoked = observer.next_json().await;
            assert_eq!(revoked["id"], json!("deliver-wait"), "{revoked}");
            assert_eq!(
                revoked["error"]["data"]["code"],
                json!("token_not_authorized"),
                "mid-wait token revocation must fail batch.deliver: {revoked}"
            );
            assert_eq!(
                revoked["error"]["data"]["reason"],
                json!("revoked"),
                "{revoked}"
            );
            assert_eq!(
                revoked["error"]["data"]["operation"],
                json!("batch.deliver"),
                "{revoked}"
            );

            // 6. Unrevoked full writer token still receives slow-a and finishes cleanly.
            let mut delivered_slow_a = false;
            let mut next_cursor = Some(cursor_after_b);
            while !delivered_slow_a {
                let mut params = json!({
                    "run_id": "batch-auth-live",
                    "limit": 2,
                    "wait": true,
                });
                if let Some(after) = &next_cursor {
                    params["after"] = json!(after);
                }
                let page = writer.call("writer-deliver", "batch.deliver", params).await;
                assert!(page.get("error").is_none(), "{page}");
                if page["result"]["items"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item["position"] == json!(0)))
                {
                    delivered_slow_a = true;
                }
                if let Some(next) = page["result"]["next"].as_str() {
                    next_cursor = Some(next.to_owned());
                }
                if page["result"]["ended"] == json!(true) {
                    break;
                }
            }
            assert!(
                delivered_slow_a,
                "active writer token must receive slow-a after observer revocation"
            );

            let finished = writer
                .call(
                    "writer-finish",
                    "run.finish",
                    json!({ "run_id": "batch-auth-live" }),
                )
                .await;
            assert!(finished.get("error").is_none(), "{finished}");

            drop(observer);
            drop(writer);
            let mut admin = LineClient::connect(&dialer, DAEMON_TOKEN).await;
            let stopped = admin.call("stop-daemon", "daemon.stop", json!({})).await;
            assert!(stopped.get("error").is_none(), "{stopped}");
        };

        let (served, ()) = tokio::join!(
            engine.run_daemon(listener, dependencies, daemon_options),
            scenario
        );
        assert!(
            matches!(served, DaemonEnd::Stopped),
            "expected DaemonEnd::Stopped, got {served:?}"
        );
    });
}
