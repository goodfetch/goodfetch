//! App-state waiters through the client crate (ADRs 0080 and 0081; issue 1299):
//! paused-clock in-memory proofs of `Waiter::during` wire arming order and
//! action-failure cancellation, `Waiter::matching` remaining-budget re-arming
//! and timeout, `Waiter::no_timeout`, and `Page::wait_for_event` predicate
//! filtering, timeout, zero-timeout refusal, and drop cancellation; plus the
//! `waiters-arm-when-called-and-wait-for-timeout-is-removed` client conformance
//! case played against the Scripted engine as a Daemon in both async and
//! `blocking` faces.

use std::future::IntoFuture as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{
    ClientConnection, ConnectionRuntime, Count, DeadlineExceededDetails, ElementState, ErrorCode,
    LoadState, UrlMatcher, WaitedFor, Waiter, WebSocketEvent, blocking, events,
};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::catalog::ErrorGroup;
use goodfetch_protocol::settings::{RunOrigin, SettingInvalidDetails, SettingLimit, SettingsLayer};
use goodfetch_sync::AtomicBool;
use goodfetch_test_support::{TestEnv, case_logs};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;
use tokio_util::task::TaskTracker;

use crate::connection::{hello, reply, scripted};
use crate::scripted_daemon::{
    daemon_hello, scripted_daemon_hearing_patched, scripted_daemon_recorded,
};
use crate::start::code_group_retryable;

/// The Rust Daemon script for `waiters-arm-when-called-and-wait-for-timeout-is-removed`.
const SCRIPT: &str = "sdk-rust/time/waiters-arm-when-called-and-wait-for-timeout-is-removed.json";

/// Expected wire method order for the full async Daemon play.
const ASYNC_CLIENT_METHODS: &[&str] = &[
    "hello",
    "run.start",
    "run.new_page",
    "page.wait_for_response",
    "locator.click",
    "page.wait_for_request",
    "page.wait_for_request_finished",
    "page.wait_for_url",
    "page.wait_for_load_state",
    "page.wait_for_function",
    "locator.wait_for",
    "locator.wait_for_count",
    "locator.wait_for_count",
    "locator.wait_for_function",
    "page.on",
    "$/credit",
    "$/cancel",
    "page.wait_for_url",
    "$/cancel",
    "run.finish",
];

/// What the hand-played in-memory engine answers `hello` and lifecycle calls.
fn answered(method: &str) -> Value {
    match method {
        "hello" => json!({
            "protocol_version": "0.1",
            "product": "collie",
            "product_version": "0.0.0",
            "engine_instance": "01J0000000000000000000000",
        }),
        "run.start" => json!({
            "run_id": "01ke6p4ym0j8x3v5wq2rtbn7hc",
            "lifecycle": "running",
            "needs": "collie",
            "started_as": "new",
        }),
        "run.new_page" => json!({"page_id": "page-1", "session_id": "session-1"}),
        "run.abort" | "run.finish" => json!({
            "run_id": "01ke6p4ym0j8x3v5wq2rtbn7hc",
            "lifecycle": "finished",
            "verdict": "verified",
            "completeness": "complete",
            "started_at": "2026-01-01T00:00:00Z",
            "ended_at": "2026-01-01T00:00:00Z",
            "usage": {
                "model": {
                    "calls": 0,
                    "tokens": 0,
                    "input_tokens": 0,
                    "cache_read_tokens": 0,
                    "cache_write_tokens": 0,
                    "output_tokens": 0,
                    "reasoning_tokens": 0,
                    "price": null,
                },
                "browser_time": 0,
                "proxy_bytes": 0,
                "requests": 0,
            },
        }),
        _ => json!({}),
    }
}

fn sample_exchange(url: &str, status: u16, method: &str) -> Value {
    json!({
        "request": {
            "page_id": "page-1",
            "request_id": format!("req-{status}"),
            "url": url,
            "method": method,
            "headers": {"content-type": "application/json"},
            "resource_type": "fetch",
            "is_navigation_request": false,
            "redirect_chain": [],
        },
        "response": {
            "url": url,
            "status": status,
            "status_text": if status == 201 { "Created" } else { "OK" },
            "headers": {"content-type": "application/json"},
            "request_id": format!("req-{status}"),
            "from_service_worker": false,
        },
    })
}

fn console_event(text: &str) -> Value {
    json!({
        "page_id": "page-1",
        "type": "log",
        "text": text,
        "location": {"url": "https://app.example.test/app.js", "line_number": 1, "column_number": 0},
    })
}

fn events_batch(id: &Value, first: u64, events: &[(&str, Value)]) -> Vec<u8> {
    let entries: Vec<Value> = (first..)
        .zip(events)
        .map(
            |(position, (event, data))| json!({"position": position, "event": event, "data": data}),
        )
        .collect();
    let mut line = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "method": "$/events",
        "params": {"id": id, "events": entries},
    }))
    .unwrap();
    line.push(b'\n');
    line
}

fn error_reply(line: &str, code: i64, name: &str, message: &str) -> Vec<u8> {
    let request: Value = serde_json::from_str(line).unwrap();
    let mut out = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "error": {
            "code": code,
            "message": message,
            "data": {"code": name, "retryable": false},
        },
    }))
    .unwrap();
    out.push(b'\n');
    out
}

/// `Waiter::during` sends its arming request before driving the action, holds
/// the response until the action triggers it, and cancels the waiter with
/// `$/cancel` if the action fails (ADRs 0080 and 0081).
/// Covers: story:11-44
#[test]
fn waiter_during_arms_before_action_and_cancels_when_action_fails() {
    let (network, incoming) = scripted();
    let runtime = goodfetch_test_support::runtime();
    let ((status, method, action_err), heard) = runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let mut heard = Vec::new();
            let mut held_waiter: Option<String> = None;
            let mut failing_waiter_id: Option<Value> = None;
            let mut click_count = 0_usize;

            while let Some(line) = lines.next_line().await.unwrap() {
                let message: Value = serde_json::from_str(&line).unwrap();
                let rpc_method = message["method"].as_str().unwrap().to_owned();
                heard.push((rpc_method.clone(), message["params"].clone(), message["id"].clone()));

                match rpc_method.as_str() {
                    "page.wait_for_response" => {
                        if click_count == 0 {
                            held_waiter = Some(line);
                        } else {
                            failing_waiter_id = Some(message["id"].clone());
                        }
                    }
                    "locator.click" => {
                        click_count += 1;
                        if click_count == 1 {
                            assert!(
                                held_waiter.is_some(),
                                "page.wait_for_response must arrive before locator.click"
                            );
                            writer.write_all(&reply(&line, &json!({}))).await.unwrap();
                            let waiter_line = held_waiter.take().unwrap();
                            writer
                                .write_all(&reply(
                                    &waiter_line,
                                    &sample_exchange("https://app.example.test/submit", 201, "POST"),
                                ))
                                .await
                                .unwrap();
                        } else {
                            assert!(
                                failing_waiter_id.is_some(),
                                "second waiter must arm before second click"
                            );
                            writer
                                .write_all(&error_reply(
                                    &line,
                                    -32001,
                                    "closed",
                                    "click target closed",
                                ))
                                .await
                                .unwrap();
                        }
                    }
                    "$/cancel" => {
                        let id = message["params"]["id"].clone();
                        let mut cancelled = serde_json::to_vec(&json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": -32006,
                                "message": "cancelled",
                                "data": {"code": "call_cancelled", "retryable": false, "by": "client"},
                            },
                        }))
                        .unwrap();
                        cancelled.push(b'\n');
                        writer.write_all(&cancelled).await.unwrap();
                    }
                    _ => {
                        if message.get("id").is_some() {
                            writer
                                .write_all(&reply(&line, &answered(&rpc_method)))
                                .await
                                .unwrap();
                        }
                    }
                }
            }
            writer.shutdown().await.unwrap();
            heard
        };

        let client = async {
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &Endpoint::InMemory,
                hello(),
            )
            .await
            .unwrap();
            let run = connection.start().await.unwrap();
            let page = run.new_page().await.unwrap();

            let (exchange, _clicked) = page
                .wait_for_response("**/submit")
                .timeout(Duration::from_secs(5))
                .during(page.locator("#submit").click())
                .await
                .unwrap();
            let status = exchange.response().status();
            let req_method = exchange.request().method.clone();

            let action_err = page
                .wait_for_response("**/never")
                .during(page.locator("#broken").click())
                .await
                .unwrap_err();

            run.finish().await.unwrap();
            connection.close().await.unwrap();
            (status, req_method, action_err)
        };

        tokio::join!(client, peer)
    });

    assert_eq!(status, 201);
    assert_eq!(method, "POST");
    assert_eq!(action_err.code(), ErrorCode::CLOSED);

    let methods: Vec<&str> = heard.iter().map(|(m, _, _)| m.as_str()).collect();
    let first_wait = methods
        .iter()
        .position(|m| *m == "page.wait_for_response")
        .unwrap();
    let first_click = methods.iter().position(|m| *m == "locator.click").unwrap();
    assert!(
        first_wait < first_click,
        "waiter must be sent before click: {methods:?}"
    );

    let second_wait_id = heard
        .iter()
        .filter(|(m, _, _)| m == "page.wait_for_response")
        .nth(1)
        .unwrap()
        .2
        .clone();
    assert!(
        heard
            .iter()
            .any(|(m, params, _)| m == "$/cancel" && params["id"] == second_wait_id),
        "failing action must cancel the armed waiter: {heard:?}"
    );
}

/// `Waiter::matching` re-arms with the remaining timeout budget on a rejected
/// match, fails with `deadline_exceeded` when the budget is spent, and
/// `Waiter::no_timeout` sends `timeout: null` on the wire (ADRs 0080 and 0081).
/// Covers: story:11-44, story:11-45
#[test]
fn waiter_matching_rearms_with_remaining_budget_times_out_and_no_timeout_sends_null() {
    let (network, incoming) = scripted();
    let runtime = goodfetch_test_support::runtime();
    let ((matched_status, timed_out), heard) = runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let mut heard = Vec::new();
            let mut response_calls = 0_usize;

            while let Some(line) = lines.next_line().await.unwrap() {
                let message: Value = serde_json::from_str(&line).unwrap();
                let rpc_method = message["method"].as_str().unwrap().to_owned();
                heard.push((rpc_method.clone(), message["params"].clone()));

                match rpc_method.as_str() {
                    "page.wait_for_response" => {
                        response_calls += 1;
                        match response_calls {
                            1 => {
                                // Advance paused clock by 200 ms before returning a non-matching 202.
                                tokio::time::sleep(Duration::from_millis(200)).await;
                                writer
                                    .write_all(&reply(
                                        &line,
                                        &sample_exchange(
                                            "https://app.example.test/items",
                                            202,
                                            "GET",
                                        ),
                                    ))
                                    .await
                                    .unwrap();
                            }
                            2 => {
                                // Matching 200 on the re-armed call.
                                writer
                                    .write_all(&reply(
                                        &line,
                                        &sample_exchange(
                                            "https://app.example.test/items",
                                            200,
                                            "GET",
                                        ),
                                    ))
                                    .await
                                    .unwrap();
                            }
                            3 => {
                                // Spend the whole 300 ms budget before returning a non-matching 202.
                                tokio::time::sleep(Duration::from_millis(300)).await;
                                writer
                                    .write_all(&reply(
                                        &line,
                                        &sample_exchange(
                                            "https://app.example.test/slow",
                                            202,
                                            "GET",
                                        ),
                                    ))
                                    .await
                                    .unwrap();
                            }
                            _ => unreachable!("unexpected extra wait_for_response call"),
                        }
                    }
                    _ => {
                        if message.get("id").is_some() {
                            writer
                                .write_all(&reply(&line, &answered(&rpc_method)))
                                .await
                                .unwrap();
                        }
                    }
                }
            }
            writer.shutdown().await.unwrap();
            heard
        };

        let client = async {
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &Endpoint::InMemory,
                hello(),
            )
            .await
            .unwrap();
            let run = connection.start().await.unwrap();
            let page = run.new_page().await.unwrap();

            let matched = page
                .wait_for_response("**/items")
                .matching(|ex| ex.response().status() == 200)
                .timeout(Duration::from_millis(500))
                .await
                .unwrap();

            let timed_out = page
                .wait_for_response("**/slow")
                .matching(|ex| ex.response().status() == 200)
                .timeout(Duration::from_millis(300))
                .await
                .unwrap_err();

            page.wait_for_load_state()
                .state(LoadState::NetworkIdle)
                .no_timeout()
                .await
                .unwrap();

            run.finish().await.unwrap();
            connection.close().await.unwrap();
            (matched.response().status(), timed_out)
        };

        tokio::join!(client, peer)
    });

    assert_eq!(matched_status, 200);

    let response_timeouts: Vec<&Value> = heard
        .iter()
        .filter(|(m, _)| m == "page.wait_for_response")
        .map(|(_, p)| &p["timeout"])
        .collect();
    assert_eq!(
        response_timeouts,
        vec![&json!(500), &json!(300), &json!(300)],
        "second attempt must carry the remaining 300 ms budget and third must not re-arm past 0 ms"
    );

    assert_eq!(
        code_group_retryable(&timed_out),
        (
            ErrorCode::DEADLINE_EXCEEDED,
            ErrorGroup::DeadlineExceeded,
            true
        )
    );
    let details: DeadlineExceededDetails = timed_out.details().unwrap();
    assert_eq!(details.elapsed, 300);
    assert_eq!(
        details.limit,
        SettingLimit {
            key: "timeout.wait".to_owned(),
            value: json!(300),
            layer: SettingsLayer::Run,
            origin: Some(RunOrigin::Argument),
        }
    );

    let load_state_params = heard
        .iter()
        .find(|(m, _)| m == "page.wait_for_load_state")
        .map(|(_, p)| p)
        .unwrap();
    assert_eq!(load_state_params["state"], json!("networkidle"));
    assert_eq!(load_state_params["timeout"], Value::Null);
}

/// `Page::wait_for_event` filters with `.matching(...)`, cancels `page.on` on
/// match, enforces `.timeout(...)` on the paused clock, refuses zero timeout
/// locally without wire traffic, and sends `$/cancel` when dropped (ADRs 0080
/// and 0081).
/// Covers: story:11-46
#[test]
fn wait_for_event_filters_times_out_refuses_zero_and_cancels_on_drop() {
    let (network, incoming) = scripted();
    let runtime = goodfetch_test_support::runtime();
    let (drop_armed_tx, drop_armed_rx) = tokio::sync::oneshot::channel();

    let ((matched_text, timed_out, zero_err), heard) = runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let mut heard = Vec::new();
            let mut on_count = 0_usize;
            let mut drop_armed_tx = Some(drop_armed_tx);

            while let Some(line) = lines.next_line().await.unwrap() {
                let message: Value = serde_json::from_str(&line).unwrap();
                let rpc_method = message["method"].as_str().unwrap().to_owned();
                heard.push((
                    rpc_method.clone(),
                    message["params"].clone(),
                    message["id"].clone(),
                ));

                match rpc_method.as_str() {
                    "page.on" => {
                        on_count += 1;
                        if on_count == 3
                            && let Some(tx) = drop_armed_tx.take()
                        {
                            let _gone = tx.send(());
                        }
                    }
                    "$/credit" => {
                        if on_count == 1 {
                            let id = &message["params"]["id"];
                            writer
                                .write_all(&events_batch(
                                    id,
                                    1,
                                    &[
                                        ("page.console", console_event("skip")),
                                        ("page.console", console_event("matched")),
                                    ],
                                ))
                                .await
                                .unwrap();
                        }
                    }
                    "$/cancel" => {
                        let id = message["params"]["id"].clone();
                        let mut ended = serde_json::to_vec(&json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {},
                        }))
                        .unwrap();
                        ended.push(b'\n');
                        writer.write_all(&ended).await.unwrap();
                    }
                    _ => {
                        if message.get("id").is_some() {
                            writer
                                .write_all(&reply(&line, &answered(&rpc_method)))
                                .await
                                .unwrap();
                        }
                    }
                }
            }
            writer.shutdown().await.unwrap();
            heard
        };

        let client = async {
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &Endpoint::InMemory,
                hello(),
            )
            .await
            .unwrap();
            let run = connection.start().await.unwrap();
            let page = run.new_page().await.unwrap();

            // 1. Predicate skips "skip" and resolves on "matched".
            let matched = page
                .wait_for_event(events::Console)
                .matching(|msg| msg.text == "matched")
                .timeout(Duration::from_secs(5))
                .await
                .unwrap();

            // 2. Timeout expires on paused clock without events.
            let timed_out = page
                .wait_for_event(events::Console)
                .timeout(Duration::from_millis(250))
                .await
                .unwrap_err();

            // 3. Zero timeout fails locally before sending `page.on`.
            let zero_err = page
                .wait_for_event(events::Console)
                .timeout(Duration::ZERO)
                .await
                .unwrap_err();

            // 4. Dropping the future sends `$/cancel`.
            {
                let mut waiting = std::pin::pin!(
                    page.wait_for_event(events::Console)
                        .no_timeout()
                        .into_future()
                );
                tokio::select! {
                    res = &mut waiting => panic!("no event sent for dropped waiter: {res:?}"),
                    _ = drop_armed_rx => {}
                }
            }

            run.finish().await.unwrap();
            connection.close().await.unwrap();
            (matched.text, timed_out, zero_err)
        };

        tokio::join!(client, peer)
    });

    assert_eq!(matched_text, "matched");

    assert_eq!(
        code_group_retryable(&timed_out),
        (
            ErrorCode::DEADLINE_EXCEEDED,
            ErrorGroup::DeadlineExceeded,
            true
        )
    );
    let details: DeadlineExceededDetails = timed_out.details().unwrap();
    assert_eq!(details.elapsed, 250);
    assert_eq!(details.waited_for, WaitedFor::named("page.console"));
    assert_eq!(
        details.limit,
        SettingLimit {
            key: "timeout.wait".to_owned(),
            value: json!(250),
            layer: SettingsLayer::Run,
            origin: Some(RunOrigin::Argument),
        }
    );

    assert_eq!(
        code_group_retryable(&zero_err),
        (ErrorCode::SETTING_INVALID, ErrorGroup::Program, false)
    );
    let zero_details: SettingInvalidDetails = zero_err.details().unwrap();
    assert_eq!(zero_details.key, "timeout.wait");
    assert!(
        zero_err
            .fix()
            .is_some_and(|fix| fix.contains(".no_timeout()")),
        "{zero_err:?}"
    );

    // Exactly 3 `page.on` calls (zero timeout sent none), each cancelled by its own id.
    let on_ids: Vec<&Value> = heard
        .iter()
        .filter(|(m, _, _)| m == "page.on")
        .map(|(_, _, id)| id)
        .collect();
    assert_eq!(on_ids.len(), 3, "{heard:?}");
    let cancel_ids: Vec<&Value> = heard
        .iter()
        .filter(|(m, _, _)| m == "$/cancel")
        .map(|(_, params, _)| &params["id"])
        .collect();
    assert_eq!(
        cancel_ids, on_ids,
        "every page.on call must be cancelled: {heard:?}"
    );
}

/// `Page::wait_for_event(events::WebSocket)` hands back a live `WebSocket`
/// whose `.events()` stream delivers subsequent frames and `Close` (for both
/// async and `blocking`), cancels `page.on` only once the socket closes or is
/// dropped, and ignores predicate-rejected or later unrelated sockets.
/// Covers: story:11-46
#[test]
fn wait_for_event_websocket_delivers_live_events_and_cancels_on_close_or_drop() {
    let (network, incoming) = scripted();
    let runtime = goodfetch_test_support::runtime();
    let ((ws1_url, ws1_frames, ws1_closed), heard) = runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let mut heard = Vec::new();
            let mut on_ids: Vec<Value> = Vec::new();
            let mut eval_count = 0_usize;

            while let Some(line) = lines.next_line().await.unwrap() {
                let message: Value = serde_json::from_str(&line).unwrap();
                let rpc_method = message["method"].as_str().unwrap().to_owned();
                heard.push((
                    rpc_method.clone(),
                    message["params"].clone(),
                    message["id"].clone(),
                ));

                match rpc_method.as_str() {
                    "page.on" => {
                        on_ids.push(message["id"].clone());
                    }
                    "$/credit" => {
                        let id = &message["params"]["id"];
                        if on_ids.len() == 1 && id == &on_ids[0] {
                            writer
                                .write_all(&events_batch(
                                    id,
                                    1,
                                    &[
                                        (
                                            "page.web_socket",
                                            json!({
                                                "page_id": "page-1",
                                                "web_socket_id": "ws-skip",
                                                "url": "wss://app.example.test/skip",
                                            }),
                                        ),
                                        (
                                            "web_socket.frame_received",
                                            json!({
                                                "page_id": "page-1",
                                                "web_socket_id": "ws-skip",
                                                "payload": "ignored",
                                                "binary": false,
                                            }),
                                        ),
                                        (
                                            "page.web_socket",
                                            json!({
                                                "page_id": "page-1",
                                                "web_socket_id": "ws-1",
                                                "url": "wss://app.example.test/live",
                                            }),
                                        ),
                                        (
                                            "web_socket.frame_received",
                                            json!({
                                                "page_id": "page-1",
                                                "web_socket_id": "ws-1",
                                                "payload": "hello-1",
                                                "binary": false,
                                            }),
                                        ),
                                    ],
                                ))
                                .await
                                .unwrap();
                        } else if on_ids.len() == 2 && id == &on_ids[1] {
                            writer
                                .write_all(&events_batch(
                                    id,
                                    1,
                                    &[(
                                        "page.web_socket",
                                        json!({
                                            "page_id": "page-1",
                                            "web_socket_id": "ws-drop",
                                            "url": "wss://app.example.test/drop",
                                        }),
                                    )],
                                ))
                                .await
                                .unwrap();
                        }
                    }
                    "page.evaluate" => {
                        eval_count += 1;
                        writer
                            .write_all(&reply(&line, &json!({"value": eval_count})))
                            .await
                            .unwrap();
                        if eval_count == 1 {
                            writer
                                .write_all(&events_batch(
                                    &on_ids[0],
                                    5,
                                    &[
                                        (
                                            "page.web_socket",
                                            json!({
                                                "page_id": "page-1",
                                                "web_socket_id": "ws-other",
                                                "url": "wss://app.example.test/other",
                                            }),
                                        ),
                                        (
                                            "web_socket.frame_received",
                                            json!({
                                                "page_id": "page-1",
                                                "web_socket_id": "ws-other",
                                                "payload": "other-socket",
                                                "binary": false,
                                            }),
                                        ),
                                        (
                                            "web_socket.frame_sent",
                                            json!({
                                                "page_id": "page-1",
                                                "web_socket_id": "ws-1",
                                                "payload": "ping",
                                                "binary": false,
                                            }),
                                        ),
                                        (
                                            "web_socket.frame_received",
                                            json!({
                                                "page_id": "page-1",
                                                "web_socket_id": "ws-1",
                                                "payload": "pong",
                                                "binary": false,
                                            }),
                                        ),
                                        (
                                            "web_socket.close",
                                            json!({
                                                "page_id": "page-1",
                                                "web_socket_id": "ws-1",
                                            }),
                                        ),
                                    ],
                                ))
                                .await
                                .unwrap();
                        }
                    }
                    "$/cancel" => {
                        let id = message["params"]["id"].clone();
                        let mut ended = serde_json::to_vec(&json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {},
                        }))
                        .unwrap();
                        ended.push(b'\n');
                        writer.write_all(&ended).await.unwrap();
                    }
                    _ => {
                        if message.get("id").is_some() {
                            writer
                                .write_all(&reply(&line, &answered(&rpc_method)))
                                .await
                                .unwrap();
                        }
                    }
                }
            }
            writer.shutdown().await.unwrap();
            heard
        };

        let client = async {
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &Endpoint::InMemory,
                hello(),
            )
            .await
            .unwrap();
            let run = connection.start().await.unwrap();
            let page = run.new_page().await.unwrap();

            // 1. Live WebSocket delivers same-batch + subsequent frames + Close.
            let ws = page
                .wait_for_event(events::WebSocket)
                .matching(|socket| socket.url.ends_with("/live"))
                .timeout(Duration::from_secs(5))
                .await
                .unwrap();
            let ws_url = ws.url.clone();
            let mut ws_events = ws.events();

            let first = ws_events.next().await.unwrap().unwrap();
            let mut frames = Vec::new();
            match first {
                WebSocketEvent::FrameReceived(frame) => frames.push(frame.payload),
                other => panic!("expected first frame_received, got {other:?}"),
            }

            // Trigger later frames and close while `page.on` is still open.
            page.evaluate("() => 1").await.unwrap();

            let mut closed = false;
            while let Some(ev) = ws_events.next().await {
                match ev.unwrap() {
                    WebSocketEvent::FrameSent(frame) => {
                        frames.push(format!("sent:{}", frame.payload));
                    }
                    WebSocketEvent::FrameReceived(frame) => frames.push(frame.payload),
                    WebSocketEvent::Close(_) => closed = true,
                    other => panic!("unexpected WebSocketEvent: {other:?}"),
                }
            }

            // 2. Dropping a matched WebSocket before Close cancels its `page.on`.
            {
                let ws_drop = page
                    .wait_for_event(events::WebSocket)
                    .timeout(Duration::from_secs(5))
                    .await
                    .unwrap();
                assert_eq!(ws_drop.web_socket_id, "ws-drop");
            }

            run.finish().await.unwrap();
            connection.close().await.unwrap();
            (ws_url, frames, closed)
        };

        tokio::join!(client, peer)
    });

    assert_eq!(ws1_url, "wss://app.example.test/live");
    assert_eq!(ws1_frames, vec!["hello-1", "sent:ping", "pong"]);
    assert!(ws1_closed);

    let on_ids: Vec<&Value> = heard
        .iter()
        .filter(|(m, _, _)| m == "page.on")
        .map(|(_, _, id)| id)
        .collect();
    assert_eq!(on_ids.len(), 2, "{heard:?}");
    let cancel_ids: Vec<&Value> = heard
        .iter()
        .filter(|(m, _, _)| m == "$/cancel")
        .map(|(_, params, _)| &params["id"])
        .collect();
    assert_eq!(
        cancel_ids, on_ids,
        "first page.on cancels on WebSocket close and second cancels on drop: {heard:?}"
    );
    let eval_pos = heard
        .iter()
        .position(|(m, _, _)| m == "page.evaluate")
        .unwrap();
    let first_cancel_pos = heard
        .iter()
        .position(|(m, params, _)| m == "$/cancel" && &params["id"] == on_ids[0])
        .unwrap();
    assert!(
        first_cancel_pos > eval_pos,
        "page.on must stay open until WebSocket closes (not cancelled before evaluate): {heard:?}"
    );

    // 3. Blocking face also delivers live WebSocket events through `blocking::WebSocket::events`.
    let (block_net, block_incoming) = scripted();
    let one = std::num::NonZeroUsize::MIN;
    let block_runtime = goodfetch_runtime::named(goodfetch_runtime::Threads {
        workers: Some(one),
        blocking: one,
    })
    .unwrap();
    let peer_handle = block_runtime.handle().clone();
    let peer_tracker = TaskTracker::new();
    let peer_task = peer_tracker.spawn_on(
        async move {
            let (mut lines, mut writer) = block_incoming.accept().await;
            let mut on_id: Option<Value> = None;
            while let Some(line) = lines.next_line().await.unwrap() {
                let message: Value = serde_json::from_str(&line).unwrap();
                let rpc_method = message["method"].as_str().unwrap().to_owned();
                match rpc_method.as_str() {
                    "page.on" => {
                        on_id = Some(message["id"].clone());
                    }
                    "$/credit" => {
                        let id = on_id.as_ref().unwrap();
                        writer
                            .write_all(&events_batch(
                                id,
                                1,
                                &[
                                    (
                                        "page.web_socket",
                                        json!({
                                            "page_id": "page-1",
                                            "web_socket_id": "ws-block",
                                            "url": "wss://app.example.test/blocking",
                                        }),
                                    ),
                                    (
                                        "web_socket.frame_received",
                                        json!({
                                            "page_id": "page-1",
                                            "web_socket_id": "ws-block",
                                            "payload": "blocking-frame",
                                            "binary": false,
                                        }),
                                    ),
                                    (
                                        "web_socket.close",
                                        json!({
                                            "page_id": "page-1",
                                            "web_socket_id": "ws-block",
                                        }),
                                    ),
                                ],
                            ))
                            .await
                            .unwrap();
                    }
                    "$/cancel" => {
                        let id = message["params"]["id"].clone();
                        let mut ended = serde_json::to_vec(&json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {},
                        }))
                        .unwrap();
                        ended.push(b'\n');
                        writer.write_all(&ended).await.unwrap();
                    }
                    _ => {
                        if message.get("id").is_some() {
                            writer
                                .write_all(&reply(&line, &answered(&rpc_method)))
                                .await
                                .unwrap();
                        }
                    }
                }
            }
            writer.shutdown().await.unwrap();
        },
        &peer_handle,
    );
    peer_tracker.close();

    let (opened_block, _) = block_runtime
        .block_on(ClientConnection::open(
            ConnectionRuntime::driven(peer_handle.clone()),
            &block_net,
            &Endpoint::InMemory,
            hello(),
        ))
        .unwrap();
    let block_conn = blocking::ClientConnection::from(opened_block);
    let block_run = block_conn.start().send().unwrap();
    let block_page = block_run.new_page().send().unwrap();
    let block_ws = block_page
        .wait_for_event(events::WebSocket)
        .timeout(Duration::from_secs(5))
        .send()
        .unwrap();
    assert_eq!(block_ws.url, "wss://app.example.test/blocking");
    let block_events: Vec<WebSocketEvent> = block_ws.events().map(Result::unwrap).collect();
    assert_eq!(block_events.len(), 2);
    assert!(matches!(
        &block_events[0],
        WebSocketEvent::FrameReceived(frame) if frame.payload == "blocking-frame"
    ));
    assert!(matches!(&block_events[1], WebSocketEvent::Close(_)));
    block_run.finish().send().unwrap();
    block_conn.close().unwrap();
    block_runtime.block_on(peer_task).unwrap();
}

/// `Page::wait_for_event` and `Waiter::matching` honor `hello.timeouts`
/// (`timeout.wait`), including custom durations with layer metadata, `null`
/// for no timeout, and a single shared deadline across rejected matches
/// (ADRs 0080 and 0083).
/// Covers: story:11-44, story:11-46
#[test]
fn waiters_honor_hello_timeouts_for_events_and_matching_single_deadline() {
    // Part 1: `hello.timeouts` sets `timeout.wait = 400 ms` at Project layer.
    let (network, incoming) = scripted();
    let runtime = goodfetch_test_support::runtime();
    let ((event_err, matching_err), heard) = runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let mut heard = Vec::new();
            let mut response_calls = 0_usize;

            while let Some(line) = lines.next_line().await.unwrap() {
                let message: Value = serde_json::from_str(&line).unwrap();
                let rpc_method = message["method"].as_str().unwrap().to_owned();
                heard.push((rpc_method.clone(), message["params"].clone()));

                match rpc_method.as_str() {
                    "hello" => {
                        writer
                            .write_all(&reply(
                                &line,
                                &json!({
                                    "protocol_version": "0.1",
                                    "product": "collie",
                                    "product_version": "0.0.0",
                                    "engine_instance": "01J0000000000000000000000",
                                    "timeouts": [{
                                        "key": "timeout.wait",
                                        "value": 400,
                                        "layer": "project_configuration",
                                    }],
                                }),
                            ))
                            .await
                            .unwrap();
                    }
                    "page.on" => {}
                    "$/cancel" => {
                        let id = message["params"]["id"].clone();
                        let mut ended = serde_json::to_vec(&json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {},
                        }))
                        .unwrap();
                        ended.push(b'\n');
                        writer.write_all(&ended).await.unwrap();
                    }
                    "page.wait_for_response" => {
                        response_calls += 1;
                        let delay = if response_calls == 1 { 150 } else { 250 };
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                        writer
                            .write_all(&reply(
                                &line,
                                &sample_exchange("https://app.example.test/items", 202, "GET"),
                            ))
                            .await
                            .unwrap();
                    }
                    _ => {
                        if message.get("id").is_some() {
                            writer
                                .write_all(&reply(&line, &answered(&rpc_method)))
                                .await
                                .unwrap();
                        }
                    }
                }
            }
            writer.shutdown().await.unwrap();
            heard
        };

        let client = async {
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &Endpoint::InMemory,
                hello(),
            )
            .await
            .unwrap();
            let run = connection.start().await.unwrap();
            let page = run.new_page().await.unwrap();

            // Default timeout on wait_for_event honors 400 ms from `hello.timeouts`.
            let event_err = page.wait_for_event(events::Console).await.unwrap_err();

            // Default timeout on Waiter::matching shares one 400 ms deadline across retries.
            let matching_err = page
                .wait_for_response("**/items")
                .matching(|ex| ex.response().status() == 200)
                .await
                .unwrap_err();

            run.finish().await.unwrap();
            connection.close().await.unwrap();
            (event_err, matching_err)
        };

        tokio::join!(client, peer)
    });

    let expected_limit = SettingLimit {
        key: "timeout.wait".to_owned(),
        value: json!(400),
        layer: SettingsLayer::ProjectConfiguration,
        origin: None,
    };

    assert_eq!(
        code_group_retryable(&event_err),
        (
            ErrorCode::DEADLINE_EXCEEDED,
            ErrorGroup::DeadlineExceeded,
            true
        )
    );
    let event_details: DeadlineExceededDetails = event_err.details().unwrap();
    assert_eq!(event_details.elapsed, 400);
    assert_eq!(event_details.waited_for, WaitedFor::named("page.console"));
    assert_eq!(event_details.limit, expected_limit);

    assert_eq!(
        code_group_retryable(&matching_err),
        (
            ErrorCode::DEADLINE_EXCEEDED,
            ErrorGroup::DeadlineExceeded,
            true
        )
    );
    let matching_details: DeadlineExceededDetails = matching_err.details().unwrap();
    assert_eq!(matching_details.elapsed, 400);
    assert_eq!(matching_details.limit, expected_limit);

    let response_timeouts: Vec<Option<&Value>> = heard
        .iter()
        .filter(|(m, _)| m == "page.wait_for_response")
        .map(|(_, p)| p.get("timeout"))
        .collect();
    assert_eq!(
        response_timeouts,
        vec![None, Some(&json!(250))],
        "first attempt omits wire timeout; second attempt carries remaining 250 ms"
    );

    // Part 2: `hello.timeouts` with `timeout.wait = null` disables the 30 s default.
    let (null_net, null_incoming) = scripted();
    let null_runtime = goodfetch_test_support::runtime();
    let late_text = null_runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = null_incoming.accept().await;
            while let Some(line) = lines.next_line().await.unwrap() {
                let message: Value = serde_json::from_str(&line).unwrap();
                let rpc_method = message["method"].as_str().unwrap().to_owned();
                match rpc_method.as_str() {
                    "hello" => {
                        writer
                            .write_all(&reply(
                                &line,
                                &json!({
                                    "protocol_version": "0.1",
                                    "product": "collie",
                                    "product_version": "0.0.0",
                                    "engine_instance": "01J0000000000000000000000",
                                    "timeouts": [{
                                        "key": "timeout.wait",
                                        "value": null,
                                        "layer": "project_configuration",
                                    }],
                                }),
                            ))
                            .await
                            .unwrap();
                    }
                    "page.on" => {}
                    "$/credit" => {
                        let id = message["params"]["id"].clone();
                        // Advance paused clock past the built-in 30 s default.
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        writer
                            .write_all(&events_batch(
                                &id,
                                1,
                                &[("page.console", console_event("after-60s"))],
                            ))
                            .await
                            .unwrap();
                    }
                    "$/cancel" => {
                        let id = message["params"]["id"].clone();
                        let mut ended = serde_json::to_vec(&json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {},
                        }))
                        .unwrap();
                        ended.push(b'\n');
                        writer.write_all(&ended).await.unwrap();
                    }
                    _ => {
                        if message.get("id").is_some() {
                            writer
                                .write_all(&reply(&line, &answered(&rpc_method)))
                                .await
                                .unwrap();
                        }
                    }
                }
            }
            writer.shutdown().await.unwrap();
        };

        let client = async {
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &null_net,
                &Endpoint::InMemory,
                hello(),
            )
            .await
            .unwrap();
            let run = connection.start().await.unwrap();
            let page = run.new_page().await.unwrap();
            let msg = page.wait_for_event(events::Console).await.unwrap();
            run.finish().await.unwrap();
            connection.close().await.unwrap();
            msg.text
        };

        let (text, ()) = tokio::join!(client, peer);
        text
    });
    assert_eq!(late_text, "after-60s");
}

/// `Waiter::during` never polls `action` when the waiter fails before arming
/// (closed page, zero timeout, or connection dropped while queued before
/// `on_sent` fires).
/// Covers: story:11-44, story:11-46
#[test]
fn waiter_during_never_starts_action_when_pre_arm_fails() {
    let (network, incoming) = scripted();
    let runtime = goodfetch_test_support::runtime();
    let (drop_link_tx, drop_link_rx) = tokio::sync::oneshot::channel::<()>();
    runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let mut drop_link_rx = Some(drop_link_rx);
            while let Some(line) = lines.next_line().await.unwrap() {
                let message: Value = serde_json::from_str(&line).unwrap();
                let rpc_method = message["method"].as_str().unwrap().to_owned();
                match rpc_method.as_str() {
                    "hello" => {
                        writer
                            .write_all(&reply(
                                &line,
                                &json!({
                                    "protocol_version": "0.1",
                                    "product": "collie",
                                    "product_version": "0.0.0",
                                    "engine_instance": "01J0000000000000000000000",
                                    "max_calls_in_flight": 1,
                                }),
                            ))
                            .await
                            .unwrap();
                    }
                    "page.evaluate" => {
                        // Hold the sole in-flight slot until the client has
                        // queued its waiter behind us, then sever the link so
                        // the queued waiter's `armed_tx` drops unsent.
                        if let Some(rx) = drop_link_rx.take() {
                            let _ = rx.await;
                        }
                        break;
                    }
                    _ => {
                        if message.get("id").is_some() {
                            writer
                                .write_all(&reply(&line, &answered(&rpc_method)))
                                .await
                                .unwrap();
                        }
                    }
                }
            }
            let _ = writer.shutdown().await;
        };

        let client = async {
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &Endpoint::InMemory,
                hello(),
            )
            .await
            .unwrap();
            let run = connection.start().await.unwrap();
            let closed_page = run.new_page().await.unwrap();
            closed_page.close().await.unwrap();

            let action_ran = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&action_ran);
            let err = closed_page
                .wait_for_response("**/submit")
                .during(async move {
                    flag.store(true, Ordering::SeqCst);
                    Ok(())
                })
                .await
                .unwrap_err();
            assert_eq!(err.code(), ErrorCode::CLOSED);
            assert!(!action_ran.load(Ordering::SeqCst));

            let open_page = run.new_page().await.unwrap();
            let flag = Arc::clone(&action_ran);
            let zero_err = open_page
                .wait_for_event(events::Console)
                .timeout(Duration::ZERO)
                .during(async move {
                    flag.store(true, Ordering::SeqCst);
                    Ok(())
                })
                .await
                .unwrap_err();
            assert_eq!(zero_err.code(), ErrorCode::SETTING_INVALID);
            assert!(!action_ran.load(Ordering::SeqCst));

            // Occupy the single in-flight slot, queue a waiter behind it so
            // `armed_tx` drops unsent when the link drops, and verify
            // `action` is never polled.
            let tasks = TaskTracker::new();
            let blocker = tasks.spawn({
                let page = open_page.clone();
                async move { page.evaluate("() => 1").await }
            });
            tokio::task::yield_now().await;
            let queued_waiter = tasks.spawn({
                let page = open_page.clone();
                let flag = Arc::clone(&action_ran);
                async move {
                    page.wait_for_response("**/queued")
                        .during(async move {
                            flag.store(true, Ordering::SeqCst);
                            Ok(())
                        })
                        .await
                }
            });
            tasks.close();
            tokio::task::yield_now().await;
            let _ = drop_link_tx.send(());

            let queued_err = queued_waiter.await.unwrap().unwrap_err();
            assert!(
                matches!(
                    queued_err.code(),
                    ErrorCode::CONNECTION_LOST | ErrorCode::CALL_CANCELLED | ErrorCode::CLOSED
                ),
                "unexpected queued error: {queued_err:?}"
            );
            assert!(
                !action_ran.load(Ordering::SeqCst),
                "action must not start when armed_tx dropped without sending"
            );
            let _ = blocker.await;
            tasks.wait().await;
            let _ = connection.close().await;
        };

        tokio::join!(client, peer);
    });
}

fn recorded_client_methods(contents: &str) -> Vec<String> {
    contents
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry["from"] == "client")
        .filter_map(|entry| entry["message"]["method"].as_str().map(str::to_owned))
        .collect()
}

#[expect(
    clippy::disallowed_methods,
    reason = "reads the Scripted engine's flushed JSONL record on local tmpfs in a test"
)]
fn read_recorded_methods(record: &Path) -> std::io::Result<Vec<String>> {
    let contents = std::fs::read_to_string(record)?;
    Ok(recorded_client_methods(&contents))
}

async fn wait_for_engine_read(record: &Path, method: &str, count: usize) {
    let mut poll = tokio::time::interval(Duration::from_millis(10));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut seen = 0;
    for _ in 0..1_000 {
        poll.tick().await;
        seen = read_recorded_methods(record).ok().map_or(0, |methods| {
            methods
                .into_iter()
                .filter(|seen_method| seen_method == method)
                .count()
        });
        if seen >= count {
            return;
        }
    }
    panic!("the Scripted engine never read {count} calls of {method} (saw {seen})");
}

/// Removes the 3-step async future-drop cancellation sequence
/// (`page.wait_for_url` -> `$/cancel` -> `call_cancelled`) for `blocking`:
/// `blocking::Waiter::send` blocks its thread without a droppable future.
fn strip_cancelled_wait_steps(script: &mut Value) {
    let steps = script["steps"].as_array_mut().unwrap();
    let idx = steps
        .iter()
        .position(|step| {
            step.pointer("/expect/method") == Some(&json!("page.wait_for_url"))
                && step.pointer("/expect/params/url/pattern") == Some(&json!("**/never"))
        })
        .expect("cancelled wait_for_url step present in script");
    assert_eq!(
        steps[idx + 1].pointer("/expect/method"),
        Some(&json!("$/cancel"))
    );
    steps.drain(idx..idx + 3);
}

struct Played {
    submit_status: u16,
    submit_method: String,
    req_url: String,
    finished_status: u16,
    page_fn_value: Option<Value>,
    exact_count: u64,
    range_count: u64,
    locator_fn_value: Option<Value>,
    console_text: String,
    console_kind: String,
    cancelled_methods: Option<Vec<String>>,
    script_succeeded: bool,
}

fn check_played(case: &mut ClientCaseRun, face: &str, played: &Played) {
    case.check(
        &format!(
            "{face}: wait_for_response armed before click, wait_for_request (regex), and wait_for_request_finished (glob) return typed values"
        ),
        || {
            assert_eq!(played.submit_status, 201);
            assert_eq!(played.submit_method, "POST");
            assert_eq!(played.req_url, "https://app.example.test/api/items-42");
            assert_eq!(played.finished_status, 200);
        },
    );

    case.check(
        &format!(
            "{face}: wait_for_url, wait_for_load_state, wait_for_function, and locator waits resolve with expected counts and values"
        ),
        || {
            assert_eq!(played.page_fn_value, Some(json!(true)));
            assert_eq!(played.exact_count, 1);
            assert_eq!(played.range_count, 4);
            assert_eq!(played.locator_fn_value, Some(json!(true)));
        },
    );

    case.check(
        &format!(
            "{face}: wait_for_event skips non-matching console messages, resolves on match, and cancels page.on"
        ),
        || {
            assert_eq!(played.console_text, "ready");
            assert_eq!(played.console_kind, "info");
        },
    );

    if let Some(methods) = &played.cancelled_methods {
        case.check(
            &format!(
                "{face}: dropping an in-flight wait_for_url sends $/cancel for its call id in exact wire order"
            ),
            || {
                let expected: Vec<String> = ASYNC_CLIENT_METHODS
                    .iter()
                    .map(|method| (*method).to_owned())
                    .collect();
                assert_eq!(methods, &expected);
            },
        );
    }

    case.check(
        &format!("{face}: the Scripted engine played its script whole"),
        || {
            assert!(
                played.script_succeeded,
                "the Scripted engine played its script whole ({face})"
            );
        },
    );
}

fn play_daemon_waiters_async() -> Played {
    let env = TestEnv::new();
    let (process, endpoint, record) = scripted_daemon_recorded(&env, SCRIPT);
    let mut played = goodfetch_test_support::real_time_runtime().block_on(async {
        let (connection, _said) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &Network::Os,
            &Endpoint::Daemon(endpoint),
            daemon_hello(),
        )
        .await
        .unwrap();

        let run = connection.start().await.unwrap();
        let page = run.new_page().await.unwrap();

        let (submit_exchange, _clicked) = page
            .wait_for_response("**/submit")
            .timeout(Duration::from_secs(5))
            .during(page.locator("#submit").click())
            .await
            .unwrap();

        let request = page
            .wait_for_request(UrlMatcher::regex("items-[0-9]+"))
            .await
            .unwrap();
        let finished = page.wait_for_request_finished("**/items-*").await.unwrap();

        page.wait_for_url("**/done")
            .wait_until(LoadState::DomContentLoaded)
            .await
            .unwrap();
        page.wait_for_load_state()
            .state(LoadState::NetworkIdle)
            .no_timeout()
            .await
            .unwrap();
        let page_fn_value = page
            .wait_for_function("() => window.__ready")
            .await
            .unwrap();

        page.locator("#ready")
            .wait_for()
            .state(ElementState::Visible)
            .await
            .unwrap();
        let exact_count = page
            .locator("#row")
            .wait_for_count(Count::exact(1))
            .await
            .unwrap();
        let range_count = page
            .locator("#items li")
            .wait_for_count(Count {
                min: Some(2),
                max: Some(5),
            })
            .await
            .unwrap();
        let locator_fn_value = page
            .locator("#status")
            .wait_for_function("(el) => el.textContent === 'ready'")
            .await
            .unwrap();

        let console_msg = page
            .wait_for_event(events::Console)
            .matching(|msg| msg.text == "ready")
            .await
            .unwrap();

        {
            let mut cancelling = std::pin::pin!(page.wait_for_url("**/never").into_future());
            tokio::select! {
                result = &mut cancelling => panic!("the engine answers only its cancel: {result:?}"),
                () = wait_for_engine_read(&record, "page.wait_for_url", 2) => {}
            }
        }

        run.finish().await.unwrap();
        connection.close().await.unwrap();

        Played {
            submit_status: submit_exchange.response().status(),
            submit_method: submit_exchange.request().method.clone(),
            req_url: request.url.clone(),
            finished_status: finished.response().status(),
            page_fn_value,
            exact_count,
            range_count,
            locator_fn_value,
            console_text: console_msg.text,
            console_kind: console_msg.kind,
            cancelled_methods: None,
            script_succeeded: false,
        }
    });

    played.script_succeeded = process.child().wait().unwrap().success();
    played.cancelled_methods = Some(read_recorded_methods(&record).unwrap());
    played
}

fn play_daemon_waiters_blocking() -> Played {
    let env = TestEnv::new();
    let (process, endpoint) =
        scripted_daemon_hearing_patched(&env, SCRIPT, &daemon_hello(), strip_cancelled_wait_steps);
    let one = std::num::NonZeroUsize::MIN;
    let owned = goodfetch_runtime::named(goodfetch_runtime::Threads {
        workers: Some(one),
        blocking: one,
    })
    .unwrap();
    let (opened, _said) = goodfetch_test_support::real_time_runtime()
        .block_on(ClientConnection::open(
            ConnectionRuntime::owned(owned),
            &Network::Os,
            &Endpoint::Daemon(endpoint),
            daemon_hello(),
        ))
        .unwrap();
    let connection = blocking::ClientConnection::from(opened);

    let run = connection.start().send().unwrap();
    let page = run.new_page().send().unwrap();

    let (submit_exchange, _clicked) = page
        .wait_for_response("**/submit")
        .timeout(Duration::from_secs(5))
        .during(|| page.locator("#submit").click().send())
        .unwrap();

    let request = page
        .wait_for_request(UrlMatcher::regex("items-[0-9]+"))
        .send()
        .unwrap();
    let finished = page.wait_for_request_finished("**/items-*").send().unwrap();

    page.wait_for_url("**/done")
        .wait_until(LoadState::DomContentLoaded)
        .send()
        .unwrap();
    page.wait_for_load_state()
        .state(LoadState::NetworkIdle)
        .no_timeout()
        .send()
        .unwrap();
    let page_fn_value = page
        .wait_for_function("() => window.__ready")
        .send()
        .unwrap();

    page.locator("#ready")
        .wait_for()
        .state(ElementState::Visible)
        .send()
        .unwrap();
    let exact_count = page
        .locator("#row")
        .wait_for_count(Count::exact(1))
        .send()
        .unwrap();
    let range_count = page
        .locator("#items li")
        .wait_for_count(Count {
            min: Some(2),
            max: Some(5),
        })
        .send()
        .unwrap();
    let locator_fn_value = page
        .locator("#status")
        .wait_for_function("(el) => el.textContent === 'ready'")
        .send()
        .unwrap();

    let console_msg = page
        .wait_for_event(events::Console)
        .matching(|msg| msg.text == "ready")
        .send()
        .unwrap();

    run.finish().send().unwrap();
    connection.close().unwrap();

    Played {
        submit_status: submit_exchange.response().status(),
        submit_method: submit_exchange.request().method.clone(),
        req_url: request.url.clone(),
        finished_status: finished.response().status(),
        page_fn_value,
        exact_count,
        range_count,
        locator_fn_value,
        console_text: console_msg.text,
        console_kind: console_msg.kind,
        cancelled_methods: None,
        script_succeeded: process.child().wait().unwrap().success(),
    }
}

/// The `waiters-arm-when-called-and-wait-for-timeout-is-removed` client
/// conformance case in Rust's `daemon` mode, exercised both async and through
/// `blocking` (ADRs 0080 and 0081; issue #1299). `wait_for_timeout` is proved
/// removed at compile time in `tests/ui/waiters/wait_for_timeout.rs` and
/// `ErrorCode::REMOVED` is exported for the protocol tombstone code.
///
/// Covers: `story:11-44`, `story:11-45`, `story:11-46`, `story:11-177`, `error:removed`
#[test]
fn waiters_arm_when_called_and_wait_for_timeout_is_removed_on_daemon() {
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "waiters-arm-when-called-and-wait-for-timeout-is-removed",
        RustMode::Daemon,
    )
    .unwrap();

    case.check(
        "Waiter, Count, UrlMatcher, LoadState, ElementState, and ErrorCode::REMOVED are exported",
        || {
            fn assert_exported<T>() {}
            assert_exported::<Waiter<Value>>();
            assert_eq!(ErrorCode::REMOVED.as_str(), "removed");
            assert_eq!(Count::from(3_u64), Count::exact(3));
            assert_eq!(UrlMatcher::from("**/api"), UrlMatcher::glob("**/api"));
        },
    );

    let async_played = play_daemon_waiters_async();
    check_played(&mut case, "async", &async_played);

    let blocking_played = play_daemon_waiters_blocking();
    check_played(&mut case, "blocking", &blocking_played);
}
