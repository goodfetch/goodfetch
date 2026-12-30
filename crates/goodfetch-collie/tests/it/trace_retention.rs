//! End-to-end Run trace retention, size-cap eviction, erasure, and full-disk
//! integration tests on Collie's executable, each with its own port-0 Collie
//! Daemon and Goodfetch home (`#374`, `#1038`; ADRs 0023, 0031, 0122, 0140):
//! - Retention table (`when_needed`, `always`, `never`), Live view takeover
//!   retention and `never` Audit-log privacy (recording actor, takeover,
//!   input start/end, and handback with zero images, keys, or DOM snapshots).
//! - Diagnostic size cap (`trace.max_size`) dropping oldest frames first while
//!   preserving DOM snapshots and the network log, evicting oldest non-video
//!   segments with gap marks when non-video data alone exceeds the cap,
//!   exposing `gaps.json` and `trace.har` in `run.trace`, and erasing the
//!   trace on `run.discard`.
//! - Real tmpfs storage levels (`low` stops frames while keeping DOM snapshots
//!   and network; `critical` on the trace mount stops only the trace with
//!   `no_trace` without stopping the Run) and failed diagnostic writes
//!   (`write_failed`) stopping only the trace and not the Run.
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests inspect SQLite, tmpfs mounts, and Daemon WebSockets on their own threads"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration tests open real WebSockets to the Daemon executable (ADR 0060)"
)]

use std::io::{Cursor, Read as _};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use goodfetch_protocol::live_view::CHANNEL_PATH;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{DaemonEndpoint, ProvingGround, TestEnv, browser_cache};
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use tungstenite::handshake::client::generate_key;
use tungstenite::{Message, WebSocket};
use zip::ZipArchive;

use crate::COLLIE;
use crate::daemon_run::{ANY_PORT, Foreground, opened as open_daemon, token, took_a_free_port};
use crate::endpoint::audit_entries;
use crate::page::{allow_private, opened};

const SEED: u64 = 1038;
const MESSAGE_DEADLINE: Duration = Duration::from_secs(30);

fn proving_ground_settings(proving_ground: &ProvingGround, extra: Map<String, Value>) -> Value {
    let mut resolve: Map<String, Value> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), json!([address])))
        .collect();
    if let Some(Value::Object(own)) = extra
        .get("network")
        .and_then(|network| network.get("resolve"))
    {
        resolve.extend(own.clone());
    }
    let mut settings = extra;
    allow_private(&mut settings, resolve.keys());
    settings
        .entry("network")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .expect("test `network` settings are an object")
        .insert("resolve".to_owned(), Value::Object(resolve));
    Value::Object(settings)
}

fn open_live_view(address: SocketAddr, tok: &str, session: &str) -> WebSocket<TcpStream> {
    let request = tungstenite::http::Request::builder()
        .uri(format!("ws://{address}{CHANNEL_PATH}"))
        .header("Host", address.to_string())
        .header("Origin", format!("http://{address}"))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", generate_key())
        .body(())
        .unwrap();
    let stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(MESSAGE_DEADLINE)).unwrap();
    let (mut socket, _) = tungstenite::client(request, stream).unwrap();
    socket
        .send(Message::text(
            json!({
                "kind": "open",
                "token": tok,
                "session": session,
                "screen": { "width": 800, "height": 600, "device_pixel_ratio": 1.0 },
            })
            .to_string(),
        ))
        .unwrap();
    socket
}

fn await_lv_kind(socket: &mut WebSocket<TcpStream>, expected: &str) -> Value {
    let deadline = Instant::now() + MESSAGE_DEADLINE;
    while Instant::now() < deadline {
        match socket.read() {
            Ok(Message::Text(text)) => {
                let msg: Value = serde_json::from_str(&text).unwrap();
                if msg["kind"] == json!(expected) {
                    return msg;
                }
            }
            Ok(Message::Ping(payload)) => {
                let _ = socket.send(Message::Pong(payload));
            }
            Ok(Message::Close(_)) | Err(_) => {
                panic!("Live view WebSocket closed while waiting for `{expected}`");
            }
            Ok(_) => {}
        }
    }
    panic!("timed out waiting for Live view message `{expected}`");
}

fn take_control_type_and_hand_back(address: SocketAddr, tok: &str, session: &str) {
    let mut socket = open_live_view(address, tok, session);
    assert_eq!(
        await_lv_kind(&mut socket, "opened")["session"],
        json!(session)
    );
    socket
        .send(Message::text(
            json!({ "kind": "control", "act": "take" }).to_string(),
        ))
        .unwrap();
    let granted = await_lv_kind(&mut socket, "control_result");
    assert_eq!(granted["outcome"]["status"], json!("granted"), "{granted}");
    socket
        .send(Message::text(
            json!({
                "kind": "input",
                "input": { "device": "key", "press": "down", "code": "KeyQ", "key": "a" },
            })
            .to_string(),
        ))
        .unwrap();
    socket
        .send(Message::text(
            json!({
                "kind": "input",
                "input": { "device": "key", "press": "up", "code": "KeyQ", "key": "a" },
            })
            .to_string(),
        ))
        .unwrap();
    socket
        .send(Message::text(
            json!({ "kind": "control", "act": "hand_back" }).to_string(),
        ))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let msg = await_lv_kind(&mut socket, "control");
        if msg["holder"] == json!("automation") || msg["holder"] == json!("waiting") {
            break;
        }
    }
    drop(socket);
}

fn total_segment_bytes(run_folder: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(run_folder.join("trace")) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| {
            e.file_name().to_str().is_some_and(|n| {
                n.starts_with("segment-")
                    && Path::new(n)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
            })
        })
        .filter_map(|e| e.metadata().ok().map(|m| m.len()))
        .sum()
}

/// Retention table on Collie's port-0 Daemon:
/// - `when_needed` prunes a clean `verified` browser Run while retaining Runs
///   with an Effect or a Live view takeover.
/// - `always` retains a clean `verified` browser Run.
/// - `never` keeps zero diagnostic trace files, marks `no_trace` (`never`) on
///   report and Timeline, records `feature_switched_off`, and still records
///   required Live view takeover/input/handback Audit entries with zero
///   images, keys, or DOM snapshots.
///
/// Covers: `story:12-70`, `setting:trace.keep`
#[test]
fn retention_table_live_view_takeover_and_never_audit_preserve_required_evidence() {
    let env = TestEnv::new();
    env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n"));
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let mut daemon = Foreground::start(
        &env,
        COLLIE,
        &[("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap())],
    );
    let endpoint = daemon.serving();
    assert!(took_a_free_port(&endpoint), "{endpoint:?}");
    let DaemonEndpoint::Tcp(address) = endpoint else {
        panic!("foreground Daemon listens on TCP");
    };
    let daemon_tok = token(&env);
    let mut client = open_daemon(&env, &endpoint);
    let url = proving_ground.url("catalog.test", "/catalog/1");
    let mut id = 1_i64;
    let mut next_id = || {
        let cur = id;
        id += 1;
        cur
    };

    // 1. Clean `verified` Run with default `trace.keep: when_needed` -> pruned.
    let started = client.call(
        next_id(),
        "run.start",
        &json!({
            "run_id": "ret-clean",
            "settings": proving_ground_settings(&proving_ground, Map::new()),
        }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let page = opened(&client.call(next_id(), "run.new_page", &json!({ "run_id": "ret-clean" })));
    assert_eq!(
        client.call(
            next_id(),
            "page.goto",
            &json!({ "page_id": page.page_id, "url": url }),
        )["result"]["response"]["status"],
        json!(200)
    );
    assert_eq!(
        client.call(next_id(), "run.finish", &json!({ "run_id": "ret-clean" }))["result"]["lifecycle"],
        json!("finished")
    );
    let clean_timeline = client.call(next_id(), "run.timeline", &json!({ "run_id": "ret-clean" }));
    let clean_trace = client.call(next_id(), "run.trace", &json!({ "run_id": "ret-clean" }));
    assert_eq!(
        clean_timeline["result"]["no_trace"]["reason"],
        json!("not_needed"),
        "{clean_timeline}"
    );
    assert!(clean_trace["result"]["trace"].is_null(), "{clean_trace}");
    assert_eq!(
        total_segment_bytes(&HomeLayout::of(env.home()).run_folder("ret-clean")),
        0
    );

    // 2. `when_needed` Run with declared Effect -> retained.
    assert!(
        client
            .call(
                next_id(),
                "run.start",
                &json!({
                    "run_id": "ret-effect",
                    "settings": proving_ground_settings(&proving_ground, Map::new()),
                }),
            )
            .get("result")
            .is_some()
    );
    let eff_page = opened(&client.call(
        next_id(),
        "run.new_page",
        &json!({ "run_id": "ret-effect" }),
    ));
    assert_eq!(
        client.call(
            next_id(),
            "page.goto",
            &json!({ "page_id": eff_page.page_id, "url": url }),
        )["result"]["response"]["status"],
        json!(200)
    );
    let eff_open = client.call(
        next_id(),
        "effect.open",
        &json!({ "run_id": "ret-effect", "key": "submit-order" }),
    );
    let eff_entry = eff_open["result"]["entry"].as_str().unwrap().to_owned();
    assert_eq!(
        client.call(
            next_id(),
            "effect.close",
            &json!({
                "run_id": "ret-effect",
                "entry": eff_entry,
                "outcome": { "ended": "returned", "output": 1 },
            }),
        )["result"]["judged"],
        json!("done")
    );
    client.call(next_id(), "run.finish", &json!({ "run_id": "ret-effect" }));
    let effect_timeline = client.call(
        next_id(),
        "run.timeline",
        &json!({ "run_id": "ret-effect" }),
    );
    let effect_trace = client.call(next_id(), "run.trace", &json!({ "run_id": "ret-effect" }));
    assert!(
        effect_timeline["result"]["no_trace"].is_null(),
        "{effect_timeline}"
    );
    assert!(
        effect_timeline["result"]["steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["kind"] == json!("effect")),
        "{effect_timeline}"
    );
    assert!(
        effect_trace["result"]["trace"].is_object(),
        "{effect_trace}"
    );

    // 3. `when_needed` Run with real Live view takeover -> retained.
    assert!(
        client
            .call(
                next_id(),
                "run.start",
                &json!({
                    "run_id": "ret-takeover",
                    "settings": proving_ground_settings(&proving_ground, Map::new()),
                }),
            )
            .get("result")
            .is_some()
    );
    let tk_created = client.call(
        next_id(),
        "run.new_page",
        &json!({ "run_id": "ret-takeover" }),
    );
    let tk_session = tk_created["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let tk_page = tk_created["result"]["page_id"].as_str().unwrap().to_owned();
    assert_eq!(
        client.call(
            next_id(),
            "page.goto",
            &json!({ "page_id": tk_page, "url": url }),
        )["result"]["response"]["status"],
        json!(200)
    );
    take_control_type_and_hand_back(address, &daemon_tok, &tk_session);
    client.call(
        next_id(),
        "run.finish",
        &json!({ "run_id": "ret-takeover" }),
    );
    let tk_tl = client.call(
        next_id(),
        "run.timeline",
        &json!({ "run_id": "ret-takeover" }),
    );
    assert!(tk_tl["result"]["no_trace"].is_null(), "{tk_tl}");
    assert!(
        !tk_tl["result"]["steps"].as_array().unwrap().is_empty(),
        "{tk_tl}"
    );
    let tk_db = Connection::open(HomeLayout::of(env.home()).run_file("ret-takeover")).unwrap();
    let had_takeover: i64 = tk_db
        .query_row(
            "SELECT had_takeover FROM trace_meta WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(had_takeover, 1);

    // 4. `always` clean `verified` Run -> retained.
    let mut always_extra = Map::new();
    always_extra.insert("trace".to_owned(), json!({ "keep": "always" }));
    assert!(
        client
            .call(
                next_id(),
                "run.start",
                &json!({
                    "run_id": "ret-always",
                    "settings": proving_ground_settings(&proving_ground, always_extra),
                }),
            )
            .get("result")
            .is_some()
    );
    let al_page = opened(&client.call(
        next_id(),
        "run.new_page",
        &json!({ "run_id": "ret-always" }),
    ));
    assert_eq!(
        client.call(
            next_id(),
            "page.goto",
            &json!({ "page_id": al_page.page_id, "url": url }),
        )["result"]["response"]["status"],
        json!(200)
    );
    client.call(next_id(), "run.finish", &json!({ "run_id": "ret-always" }));
    let al_tl = client.call(
        next_id(),
        "run.timeline",
        &json!({ "run_id": "ret-always" }),
    );
    assert!(al_tl["result"]["no_trace"].is_null(), "{al_tl}");
    assert_ne!(
        al_tl["result"]["steps"].as_array().unwrap().as_slice(),
        &[] as &[Value]
    );

    // 5. `never` Run with real Live view takeover + keystroke: zero trace files,
    //    `no_trace` mark + `feature_switched_off` + takeover/handback Audit entries
    //    containing zero images, keystrokes, or DOM snapshots.
    let mut never_extra = Map::new();
    never_extra.insert("trace".to_owned(), json!({ "keep": "never" }));
    assert!(
        client
            .call(
                next_id(),
                "run.start",
                &json!({
                    "run_id": "ret-never",
                    "settings": proving_ground_settings(&proving_ground, never_extra),
                }),
            )
            .get("result")
            .is_some()
    );
    let nv_created = client.call(next_id(), "run.new_page", &json!({ "run_id": "ret-never" }));
    let nv_session = nv_created["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let nv_page = nv_created["result"]["page_id"].as_str().unwrap().to_owned();
    assert_eq!(
        client.call(
            next_id(),
            "page.goto",
            &json!({ "page_id": nv_page, "url": url }),
        )["result"]["response"]["status"],
        json!(200)
    );
    take_control_type_and_hand_back(address, &daemon_tok, &nv_session);
    let nv_report = client.call(next_id(), "run.finish", &json!({ "run_id": "ret-never" }));
    let never_timeline = client.call(next_id(), "run.timeline", &json!({ "run_id": "ret-never" }));
    let never_trace = client.call(next_id(), "run.trace", &json!({ "run_id": "ret-never" }));
    drop(client);
    assert!(daemon.terminate());

    assert_eq!(
        never_timeline["result"]["no_trace"]["reason"],
        json!("never")
    );
    assert_eq!(never_timeline["result"]["steps"], json!([]));
    assert!(never_trace["result"]["trace"].is_null());
    assert!(
        !HomeLayout::of(env.home())
            .run_folder("ret-never")
            .join("trace")
            .exists(),
        "trace.keep=never must create no trace folder"
    );
    assert!(
        nv_report["result"]["weakened"]
            .as_array()
            .is_some_and(|w| w.iter().any(|entry| entry["key"] == json!("trace.keep"))),
        "trace.keep=never must appear in report.weakened: {nv_report}"
    );

    let audit = audit_entries(&env);
    let nv_audit: Vec<&Value> = audit
        .iter()
        .filter(|e| e["run_id"] == json!("ret-never"))
        .collect();
    assert!(
        nv_audit.iter().any(|e| {
            e["kind"] == json!("feature_switched_off")
                && e["details"]["setting"] == json!("trace.keep")
                && e["details"]["value"] == json!("never")
        }),
        "expected feature_switched_off audit entry for trace.keep=never: {nv_audit:?}"
    );
    assert!(
        nv_audit
            .iter()
            .any(|e| e["kind"] == json!("live_view_control_taken")),
        "expected live_view_control_taken audit entry under trace.keep=never: {nv_audit:?}"
    );
    assert!(
        nv_audit
            .iter()
            .any(|e| e["kind"] == json!("live_view_control_handed_back")),
        "expected live_view_control_handed_back audit entry under trace.keep=never: {nv_audit:?}"
    );
    let audit_serialized = serde_json::to_string(&nv_audit).unwrap();
    assert!(
        !audit_serialized.contains("KeyQ")
            && !audit_serialized.contains("image/jpeg")
            && !audit_serialized.contains("dom_snapshot"),
        "takeover audit under trace.keep=never must contain zero keys, images, or DOM: {audit_serialized}"
    );
}

/// Diagnostic size cap (`trace.max_size`) on Collie's port-0 Daemon:
/// - Video/frames are evicted oldest-first while preserving DOM snapshots and
///   the network log, exposing `gaps.json` and `trace.har` inside `run.trace`.
/// - When non-video data alone exceeds a tight cap, oldest segments are
///   evicted and marked with `segments_evicted` / `oversized_entry` gaps while
///   keeping the most recent steps.
/// - `run.discard` erases the Run's trace folder and `trace-copies/` completely.
///
/// Covers: `story:12-71`, `setting:trace.max_size`, `setting:trace.frame_interval`, `operation:run.discard`
#[test]
fn size_cap_evicts_frames_first_then_non_video_segments_and_discard_erases_trace() {
    let env = TestEnv::new();
    env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n"));
    let proving_ground = ProvingGround::start(&env, SEED + 1).unwrap();
    let cache = browser_cache(&env).unwrap();

    let mut daemon = Foreground::start(
        &env,
        COLLIE,
        &[("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap())],
    );
    let endpoint = daemon.serving();
    assert!(took_a_free_port(&endpoint), "{endpoint:?}");
    let mut client = open_daemon(&env, &endpoint);
    let forms_url = proving_ground.url("access.test", "/page-events/forms");
    let events_url = proving_ground.url("access.test", "/page-events");
    let mut id = 1_i64;
    let mut next_id = || {
        let cur = id;
        id += 1;
        cur
    };

    // 1. Video-first cap eviction (64 KiB cap with 150ms frames + guarded actions).
    let video_cap: u64 = 64 * 1024;
    let mut extra = Map::new();
    extra.insert(
        "trace".to_owned(),
        json!({ "keep": "always", "max_size": video_cap, "frame_interval": 150 }),
    );
    assert!(
        client
            .call(
                next_id(),
                "run.start",
                &json!({
                    "run_id": "cap-video",
                    "settings": proving_ground_settings(&proving_ground, extra),
                }),
            )
            .get("result")
            .is_some()
    );
    let page = opened(&client.call(next_id(), "run.new_page", &json!({ "run_id": "cap-video" })));
    assert_eq!(
        client.call(
            next_id(),
            "page.goto",
            &json!({ "page_id": page.page_id, "url": events_url }),
        )["result"]["response"]["status"],
        json!(200)
    );
    // Allow several periodic frames to accumulate alongside network + actions.
    std::thread::sleep(Duration::from_millis(600));
    for round in 1..=3_u32 {
        let goto = client.call(
            next_id(),
            "page.goto",
            &json!({ "page_id": page.page_id, "url": forms_url }),
        );
        assert_eq!(goto["result"]["response"]["status"], json!(200), "{goto}");
        let filled = client.call(
            next_id(),
            "locator.fill",
            &json!({
                "locator": { "page_id": page.page_id, "selector": "input[name='q']" },
                "value": format!("cap-query-{round}"),
            }),
        );
        assert!(filled.get("result").is_some(), "{filled}");
        let clicked = client.call(
            next_id(),
            "locator.click",
            &json!({
                "locator": { "page_id": page.page_id, "selector": "#search-submit" },
            }),
        );
        assert!(clicked.get("result").is_some(), "{clicked}");
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(
        client.call(next_id(), "run.finish", &json!({ "run_id": "cap-video" }))["result"]["lifecycle"],
        json!("finished")
    );

    let video_folder = HomeLayout::of(env.home()).run_folder("cap-video");
    let video_bytes = total_segment_bytes(&video_folder);
    assert!(
        video_bytes <= video_cap,
        "diagnostic segments ({video_bytes} B) must stay <= trace.max_size ({video_cap} B)"
    );
    let video_tl = client.call(
        next_id(),
        "run.timeline",
        &json!({ "run_id": "cap-video", "limit": 500 }),
    );
    let video_gaps = video_tl["result"]["gaps"].as_array().unwrap();
    assert!(
        video_gaps.iter().any(|g| {
            g["reason"] == json!("frames_evicted") || g["reason"] == json!("oversized_entry")
        }),
        "expected frame/cap eviction gap on Timeline: {video_tl}"
    );
    let video_steps = video_tl["result"]["steps"].as_array().unwrap();
    assert!(
        video_steps.iter().any(|s| s["kind"] == json!("network")),
        "network log must survive video-first cap eviction: {video_tl}"
    );
    assert!(
        video_steps
            .iter()
            .any(|s| s["kind"] == json!("action") && s["dom_snapshot"].is_object()),
        "DOM snapshots must survive video-first cap eviction: {video_tl}"
    );

    // Exported trace copy ZIP must carry `gaps.json` and `trace.har`.
    let trace_copy = client.call(next_id(), "run.trace", &json!({ "run_id": "cap-video" }));
    let zip_path = trace_copy["result"]["trace"]["location"].as_str().unwrap();
    let zip_bytes = std::fs::read(zip_path).unwrap();
    let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
    let mut gaps_text = String::new();
    archive
        .by_name("gaps.json")
        .expect("trace copy ZIP must include gaps.json when gaps exist")
        .read_to_string(&mut gaps_text)
        .unwrap();
    let gaps_json: Value = serde_json::from_str(&gaps_text).unwrap();
    assert!(!gaps_json.as_array().unwrap().is_empty(), "{gaps_json}");
    assert!(archive.by_name("trace.har").is_ok());

    // `run.discard` erases the Run and its trace completely.
    let discarded = client.call(next_id(), "run.discard", &json!({ "run_id": "cap-video" }));
    assert_eq!(discarded["result"]["run_id"], json!("cap-video"));
    assert!(
        !video_folder.exists(),
        "run.discard must erase run folder, trace/, and trace-copies/"
    );
    let after_discard = client.call(next_id(), "run.timeline", &json!({ "run_id": "cap-video" }));
    assert_eq!(
        after_discard["error"]["data"]["code"],
        json!("run_not_found"),
        "{after_discard}"
    );

    // 2. Non-video overflow under a tight cap (12 KiB, frame_interval=0).
    let tight_cap: u64 = 12 * 1024;
    let mut tight_extra = Map::new();
    tight_extra.insert(
        "trace".to_owned(),
        json!({ "keep": "always", "max_size": tight_cap, "frame_interval": 0 }),
    );
    assert!(
        client
            .call(
                next_id(),
                "run.start",
                &json!({
                    "run_id": "cap-tight",
                    "settings": proving_ground_settings(&proving_ground, tight_extra),
                }),
            )
            .get("result")
            .is_some()
    );
    let tight_page =
        opened(&client.call(next_id(), "run.new_page", &json!({ "run_id": "cap-tight" })));
    assert_eq!(
        client.call(
            next_id(),
            "page.goto",
            &json!({ "page_id": tight_page.page_id, "url": forms_url }),
        )["result"]["response"]["status"],
        json!(200)
    );
    for round in 1..=5_u32 {
        assert!(
            client
                .call(
                    next_id(),
                    "locator.fill",
                    &json!({
                        "locator": { "page_id": tight_page.page_id, "selector": "input[name='q']" },
                        "value": format!("tight-{round}"),
                    }),
                )
                .get("result")
                .is_some()
        );
    }
    client.call(next_id(), "run.finish", &json!({ "run_id": "cap-tight" }));
    let tight_tl = client.call(
        next_id(),
        "run.timeline",
        &json!({ "run_id": "cap-tight", "limit": 500 }),
    );
    drop(client);
    assert!(daemon.terminate());

    let tight_bytes = total_segment_bytes(&HomeLayout::of(env.home()).run_folder("cap-tight"));
    assert!(
        tight_bytes <= tight_cap,
        "tight cap segments ({tight_bytes} B) must stay <= {tight_cap} B"
    );
    let tight_gaps = tight_tl["result"]["gaps"].as_array().unwrap();
    assert!(
        !tight_gaps.is_empty(),
        "tight non-video cap must mark eviction/bounding gaps: {tight_tl}"
    );
    assert!(
        !tight_tl["result"]["steps"].as_array().unwrap().is_empty(),
        "most recent steps must survive tight non-video eviction: {tight_tl}"
    );
}

/// Real size-capped tmpfs on Collie's port-0 Daemon (Linux):
/// - Filling the trace folder's dedicated tmpfs to `low` stops frames while
///   keeping DOM snapshots and network logging and records a `low_storage` gap.
/// - Filling it to `critical` stops only the trace with `no_trace`
///   (`storage_critical`) without stopping the Run, which finishes cleanly.
/// - A failed diagnostic write (`/dev/full`) stops only the trace with
///   `no_trace` (`write_failed`) and never stops the Run.
///
/// Covers: `story:12-72`, `setting:storage.low_free`, `setting:storage.critical_free`
#[cfg(target_os = "linux")]
#[test]
fn size_capped_tmpfs_stops_frames_at_low_trace_at_critical_and_handles_write_failure() {
    use goodfetch_protocol::home::{DaemonFile, RUN_TRACE_CDP_COMMANDS};
    use goodfetch_test_client::DaemonClient;
    use goodfetch_test_support::{
        fill_filesystem, free_filesystem, inside_mount, tmpfs_mounted_home,
    };

    const MIB: u64 = 1 << 20;
    const HOME_SIZE: u64 = 128 * MIB;
    const TRACE_SIZE: u64 = 64 * MIB;
    const LOW_ROOM: u64 = 30 * MIB;
    const CRITICAL_ROOM: u64 = 10 * MIB;
    const OWN_TRACE: &str = "set -e; mkdir -p \"$1\"; mount -t tmpfs -o \"size=$2\" tmpfs \"$1\"; \
        shift 2; exec \"$@\"";

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED + 2).unwrap();
    let cache = browser_cache(&env).unwrap();
    // `tmpfs_mounted_home` runs inside `unshare --user --map-root-user --mount`
    // (mapped UID 0), where Chromium refuses to start without `--no-sandbox`.
    env.user_configuration(&format!(
        "storage.low_free = 41943040\nstorage.critical_free = 20971520\n\
         governor.sample_interval = 100\ndaemon.address = \"{ANY_PORT}\"\n\
         security.browser_sandbox = false\n"
    ));

    let trace_dir = HomeLayout::of(env.home())
        .run_folder("tmpfs-trace")
        .join("trace");
    let mut command = tmpfs_mounted_home(&env, HOME_SIZE, "sh");
    command
        .args(["-c", OWN_TRACE, "sh"])
        .arg(&trace_dir)
        .arg(TRACE_SIZE.to_string())
        .args([COLLIE, "daemon", "run"])
        .env("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap());

    let mut daemon = Foreground::spawned(&env, &mut command);
    let endpoint = daemon.serving();
    assert!(took_a_free_port(&endpoint), "{endpoint:?}");
    let pid = daemon.process.child().id();
    let tok = std::fs::read_to_string(inside_mount(
        pid,
        &HomeLayout::of(env.home()).daemon_file(DaemonFile::Token),
    ))
    .unwrap();
    let mut client = DaemonClient::opened(&endpoint, &crate::daemon_hello(&tok));
    let forms_url = proving_ground.url("access.test", "/page-events/forms");

    let mut id = 1_i64;
    let mut next_id = || {
        let cur = id;
        id += 1;
        cur
    };

    let mut extra = Map::new();
    extra.insert(
        "trace".to_owned(),
        json!({ "keep": "always", "frame_interval": 150 }),
    );
    assert!(
        client
            .call(
                next_id(),
                "run.start",
                &json!({
                    "run_id": "tmpfs-trace",
                    "settings": proving_ground_settings(&proving_ground, extra),
                }),
            )
            .get("result")
            .is_some()
    );
    let page = opened(&client.call(
        next_id(),
        "run.new_page",
        &json!({ "run_id": "tmpfs-trace" }),
    ));
    assert_eq!(
        client.call(
            next_id(),
            "page.goto",
            &json!({ "page_id": page.page_id, "url": forms_url }),
        )["result"]["response"]["status"],
        json!(200)
    );
    // 1. Healthy action captures frame + DOM snapshot.
    assert!(
        client
            .call(
                next_id(),
                "locator.fill",
                &json!({
                    "locator": { "page_id": page.page_id, "selector": "input[name='q']" },
                    "value": "before-low",
                }),
            )
            .get("result")
            .is_some()
    );

    // 2. Fill dedicated trace tmpfs to `low` (home stays normal): frames stop,
    //    DOM snapshots & network continue.
    let low_filler = fill_filesystem(pid, &trace_dir, LOW_ROOM);
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let prog = client.call(
            next_id(),
            "run.progress",
            &json!({ "run_id": "tmpfs-trace" }),
        );
        if prog["result"]["storage"]["level"] == json!("low") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let before_low_tl = client.call(
        next_id(),
        "run.timeline",
        &json!({ "run_id": "tmpfs-trace", "limit": 500 }),
    );
    let max_step_before_low = before_low_tl["result"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["step_id"].as_u64())
        .max()
        .unwrap_or(0);
    assert!(
        client
            .call(
                next_id(),
                "locator.fill",
                &json!({
                    "locator": { "page_id": page.page_id, "selector": "input[name='q']" },
                    "value": "during-low",
                }),
            )
            .get("result")
            .is_some()
    );
    let low_tl = client.call(
        next_id(),
        "run.timeline",
        &json!({ "run_id": "tmpfs-trace", "after": max_step_before_low, "limit": 500 }),
    );
    let low_action = low_tl["result"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["kind"] == json!("action") && s["name"] == json!("locator.fill"))
        .unwrap_or_else(|| panic!("expected locator.fill step during low storage: {low_tl}"));
    assert!(
        low_action["frame"].is_null(),
        "frames must stop at low storage: {low_action}"
    );
    assert!(
        low_action["dom_snapshot"].is_object(),
        "DOM snapshots must continue at low storage: {low_action}"
    );
    assert!(
        low_tl["result"]["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["reason"] == json!("low_storage")),
        "expected low_storage gap: {low_tl}"
    );
    free_filesystem(&low_filler);

    // 3. Fill dedicated trace tmpfs to `critical` (home stays normal): trace
    //    stops with `no_trace`, while the Run itself continues and finishes.
    let crit_filler = fill_filesystem(pid, &trace_dir, CRITICAL_ROOM);
    let crit_deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_crit_no_trace = false;
    while Instant::now() < crit_deadline {
        let tl = client.call(
            next_id(),
            "run.timeline",
            &json!({ "run_id": "tmpfs-trace" }),
        );
        if tl["result"]["no_trace"]["reason"] == json!("storage_critical") {
            saw_crit_no_trace = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        saw_crit_no_trace,
        "critical trace tmpfs must stop tracing with storage_critical no_trace mark"
    );
    // Run itself is still alive and finishes cleanly.
    assert_eq!(
        client.call(
            next_id(),
            "page.goto",
            &json!({ "page_id": page.page_id, "url": forms_url }),
        )["result"]["response"]["status"],
        json!(200)
    );
    let crit_finished = client.call(next_id(), "run.finish", &json!({ "run_id": "tmpfs-trace" }));
    assert_eq!(
        crit_finished["result"]["lifecycle"],
        json!("finished"),
        "critical trace tmpfs must not stop the Run: {crit_finished}"
    );
    assert!(
        crit_finished["result"]["warnings"]
            .as_array()
            .is_some_and(|w| w.iter().any(|entry| {
                entry["code"] == json!("no_trace")
                    && entry["details"]["reason"] == json!("storage_critical")
            })),
        "expected storage_critical no_trace warning on report: {crit_finished}"
    );
    free_filesystem(&crit_filler);

    // 4. Failed diagnostic write (`/dev/full`): stops only the trace with
    //    `no_trace` (`write_failed`), never stopping the Run.
    let fail_run_folder = HomeLayout::of(env.home()).run_folder("write-fail-it");
    let cdp_log_in_mount = inside_mount(pid, &fail_run_folder.join(RUN_TRACE_CDP_COMMANDS));
    std::fs::create_dir_all(cdp_log_in_mount.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink("/dev/full", &cdp_log_in_mount).unwrap();

    let mut wf_extra = Map::new();
    wf_extra.insert("browser".to_owned(), json!({ "cdp_command_log": true }));
    wf_extra.insert("trace".to_owned(), json!({ "keep": "always" }));
    assert!(
        client
            .call(
                next_id(),
                "run.start",
                &json!({
                    "run_id": "write-fail-it",
                    "settings": proving_ground_settings(&proving_ground, wf_extra),
                }),
            )
            .get("result")
            .is_some()
    );
    let wf_page = opened(&client.call(
        next_id(),
        "run.new_page",
        &json!({ "run_id": "write-fail-it" }),
    ));
    assert_eq!(
        client.call(
            next_id(),
            "page.goto",
            &json!({ "page_id": wf_page.page_id, "url": forms_url }),
        )["result"]["response"]["status"],
        json!(200)
    );
    let wf_finished = client.call(
        next_id(),
        "run.finish",
        &json!({ "run_id": "write-fail-it" }),
    );
    let wf_tl = client.call(
        next_id(),
        "run.timeline",
        &json!({ "run_id": "write-fail-it" }),
    );
    drop(client);
    assert!(daemon.terminate());

    assert_eq!(
        wf_finished["result"]["lifecycle"],
        json!("finished"),
        "failed diagnostic write must not stop the Run: {wf_finished}"
    );
    assert!(
        wf_finished["result"]["warnings"]
            .as_array()
            .is_some_and(|w| w.iter().any(|entry| {
                entry["code"] == json!("no_trace")
                    && entry["details"]["reason"] == json!("write_failed")
            })),
        "expected write_failed no_trace warning on report: {wf_finished}"
    );
    assert_eq!(
        wf_tl["result"]["no_trace"]["reason"],
        json!("write_failed"),
        "{wf_tl}"
    );
    assert!(
        wf_tl["result"]["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["reason"] == json!("write_failed")),
        "expected write_failed gap on Timeline: {wf_tl}"
    );
}

/// R2-B7 (`T7b`): Real Live view `control { act: "take" }` commits
/// `trace_meta.had_takeover = 1` durably BEFORE returning
/// `control_result: granted`, so killing the Daemon immediately after grant
/// (before `hand_back` or `run.finish`), restarting, resuming, and finishing
/// cleanly as `verified` still retains the trace under `trace.keep: when_needed`.
#[test]
fn live_view_takeover_crash_before_finish_retains_when_needed_trace() {
    let env = TestEnv::new();
    env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n"));
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let url = proving_ground.url("catalog.test", "/catalog/1");
    let run_id = "t7b-takeover-crash";

    // Epoch 1: start Run with default `trace.keep: when_needed`, navigate,
    // take Live view control, verify immediate SQLite durability, then SIGKILL.
    let mut daemon1 = Foreground::start(
        &env,
        COLLIE,
        &[("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap())],
    );
    let endpoint1 = daemon1.serving();
    let DaemonEndpoint::Tcp(address1) = endpoint1 else {
        panic!("foreground Daemon listens on TCP");
    };
    let tok1 = token(&env);
    let mut client1 = open_daemon(&env, &endpoint1);
    assert!(
        client1
            .call(
                1,
                "run.start",
                &json!({
                    "run_id": run_id,
                    "settings": proving_ground_settings(&proving_ground, Map::new()),
                }),
            )
            .get("result")
            .is_some()
    );
    let created = client1.call(2, "run.new_page", &json!({ "run_id": run_id }));
    let session = created["result"]["session_id"].as_str().unwrap().to_owned();
    let page_id = created["result"]["page_id"].as_str().unwrap().to_owned();
    assert_eq!(
        client1.call(3, "page.goto", &json!({ "page_id": page_id, "url": url }))["result"]["response"]
            ["status"],
        json!(200)
    );

    let mut socket = open_live_view(address1, &tok1, &session);
    assert_eq!(
        await_lv_kind(&mut socket, "opened")["session"],
        json!(session)
    );
    socket
        .send(Message::text(
            json!({ "kind": "control", "act": "take" }).to_string(),
        ))
        .unwrap();
    let granted = await_lv_kind(&mut socket, "control_result");
    assert_eq!(granted["outcome"]["status"], json!("granted"), "{granted}");

    // IMMEDIATELY after receiving `granted` (before `hand_back` or `run.finish`),
    // SQLite `trace_meta.had_takeover` MUST already be durably `1`.
    let db_before_crash = Connection::open(HomeLayout::of(env.home()).run_file(run_id)).unwrap();
    let had_takeover_immediate: i64 = db_before_crash
        .query_row(
            "SELECT had_takeover FROM trace_meta WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        had_takeover_immediate, 1,
        "trace_meta.had_takeover must be durably 1 before control_result:granted returns"
    );
    drop(db_before_crash);

    // Crash the Daemon uncleanly (`SIGKILL`) before `run.finish`.
    drop(socket);
    drop(client1);
    daemon1.process.child().kill().unwrap();
    let _ = daemon1.process.child().wait();

    // Epoch 2: restart Daemon, resume, finish cleanly (`verified`), verify retention.
    let mut daemon2 = Foreground::start(
        &env,
        COLLIE,
        &[("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap())],
    );
    let endpoint2 = daemon2.serving();
    let mut client2 = open_daemon(&env, &endpoint2);
    let resumed = client2.call(1, "run.resume", &json!({ "run_id": run_id }));
    assert!(resumed.get("result").is_some(), "{resumed}");
    let finished = client2.call(2, "run.finish", &json!({ "run_id": run_id }));
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    assert_eq!(
        finished["result"]["verdict"],
        json!("verified"),
        "{finished}"
    );

    let timeline = client2.call(3, "run.timeline", &json!({ "run_id": run_id }));
    let trace_reply = client2.call(4, "run.trace", &json!({ "run_id": run_id }));
    drop(client2);
    assert!(daemon2.terminate());

    assert!(
        timeline["result"]["no_trace"].is_null(),
        "takeover before crash must retain trace under when_needed: {timeline}"
    );
    assert!(
        !timeline["result"]["steps"].as_array().unwrap().is_empty(),
        "retained trace must contain steps: {timeline}"
    );
    assert!(
        trace_reply["result"]["trace"].is_object(),
        "retained trace must return archive: {trace_reply}"
    );
}
