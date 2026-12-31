use std::collections::BTreeMap;

use goodfetch_engine::response_limits::Limits;
use goodfetch_protocol::page::{PageId, PageResponse};
use goodfetch_protocol::response_limits::RESPONSE_LIMIT_EXCEEDED;
use goodfetch_test_support::runtime;
use serde_json::{Value, json};

use crate::cdp::driver::PageDriver;
use crate::cdp::driver::replay::{self, Played};
use crate::interception::tests::{hold_page, session_side};

use super::{
    Body, BodyRead, FinishedBytes, Opened, Request, ResponseBody, classify_cut_response_body,
    classify_finished_response_body, classify_missing_cut_body, classify_missing_finished_body,
    open, send,
};

fn finished_bytes(received_decoded: u64, encoded: f64, header_encoded: u64) -> FinishedBytes {
    FinishedBytes {
        received_decoded,
        encoded,
        header_encoded,
    }
}

fn response(headers: &[(&str, &str)]) -> PageResponse {
    PageResponse {
        url: "http://6.body-limits.test/".to_owned(),
        status: 200,
        status_text: "OK".to_owned(),
        headers: headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect::<BTreeMap<_, _>>(),
        encoding: None,
        request_id: "req-1".to_owned(),
        from_service_worker: false,
        redirect_chain: Vec::new(),
    }
}

#[test]
fn evicted_coded_body_with_zero_data_received_fails_with_response_limit_exceeded() {
    let limits = Limits {
        max_body_size: 1024 * 1024,
        ..Limits::default()
    };
    // Large gzip body evicted from durable buffer on Chromium 156 (received_decoded == 0).
    let err = classify_missing_finished_body(
        &response(&[("content-encoding", "gzip"), ("content-length", "8388608")]),
        &limits,
        finished_bytes(0, 8_388_800.0, 192),
    )
    .expect_err("evicted large coded body must fail");
    assert_eq!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);

    // Smaller compressed payload whose decoded body exceeded durable_cap and was evicted.
    let err = classify_missing_finished_body(
        &response(&[("content-encoding", "gzip")]),
        &limits,
        finished_bytes(0, 65_736.0, 200),
    )
    .expect_err("evicted chunked coded body must fail");
    assert_eq!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);

    // Compressed payload <= 64 MiB default cap that expands past 64 MiB (71 KiB gzip -> 70 MiB).
    let err = classify_missing_finished_body(
        &response(&[("content-encoding", "gzip"), ("content-length", "71372")]),
        &Limits::default(),
        finished_bytes(0, 71_572.0, 200),
    )
    .expect_err("evicted 70 MiB gzip at default 64 MiB cap must fail");
    assert_eq!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);
}

#[test]
fn evicted_uncoded_chunked_body_past_limit_fails_with_response_limit_exceeded() {
    let limits = Limits {
        max_body_size: 1024 * 1024,
        ..Limits::default()
    };
    let err = classify_missing_finished_body(
        &response(&[]),
        &limits,
        finished_bytes(0, 2_097_352.0, 200),
    )
    .expect_err("evicted chunked uncoded body past limit must fail");
    assert_eq!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);
}

#[test]
fn genuinely_empty_uncoded_responses_return_empty_body() {
    let tiny_limits = Limits {
        max_body_size: 64,
        ..Limits::default()
    };
    // Explicit Content-Length: 0 stays empty even when wire headers exceed max_body_size.
    assert_eq!(
        classify_missing_finished_body(
            &response(&[("content-length", "0")]),
            &tiny_limits,
            finished_bytes(0, 200.0, 0),
        )
        .expect("Content-Length: 0 must succeed"),
        Vec::<u8>::new()
    );
    // Empty chunked 200 OK under max_body_size: 64 where wire headers account for encoded bytes.
    assert_eq!(
        classify_missing_finished_body(
            &response(&[]),
            &tiny_limits,
            finished_bytes(0, 200.0, 200),
        )
        .expect("empty chunked 200 with 200 B headers must succeed under 64 B cap"),
        Vec::<u8>::new()
    );
    // Empty HTTP/1.1 chunked 200 OK with 5-byte `0\r\n\r\n` terminator (Chromium 156: 92 B hdr + 5 B).
    assert_eq!(
        classify_missing_finished_body(
            &response(&[("transfer-encoding", "chunked")]),
            &tiny_limits,
            finished_bytes(0, 97.0, 92),
        )
        .expect("empty chunked 200 with 0\\r\\n\\r\\n must succeed under 64 B cap"),
        Vec::<u8>::new()
    );
    // Empty chunked response within normal limits without header count still returns empty.
    let limits = Limits {
        max_body_size: 1024 * 1024,
        ..Limits::default()
    };
    assert_eq!(
        classify_missing_finished_body(&response(&[]), &limits, finished_bytes(0, 128.0, 0))
            .expect("empty chunked 200 must succeed"),
        Vec::<u8>::new()
    );
}

#[test]
fn genuinely_empty_coded_responses_return_empty_body() {
    let tiny_limits = Limits {
        max_body_size: 64,
        ..Limits::default()
    };
    let default_limits = Limits::default();

    // 20-byte `gzip("")` under tiny and normal limits.
    for limits in [tiny_limits, default_limits] {
        assert_eq!(
            classify_missing_finished_body(
                &response(&[("content-encoding", "gzip"), ("content-length", "20")]),
                &limits,
                finished_bytes(0, 220.0, 200),
            )
            .expect("20-byte empty gzip must succeed"),
            Vec::<u8>::new()
        );
        // Empty chunked coded stream (0 wire body bytes after headers + `0\r\n\r\n`).
        assert_eq!(
            classify_missing_finished_body(
                &response(&[
                    ("content-encoding", "gzip"),
                    ("transfer-encoding", "chunked"),
                ]),
                &limits,
                finished_bytes(0, 205.0, 200),
            )
            .expect("empty chunked coded stream must succeed"),
            Vec::<u8>::new()
        );
        // Chunked `gzip("")`: `14\r\n<20B>\r\n0\r\n\r\n` = 31 wire bytes.
        assert_eq!(
            classify_missing_finished_body(
                &response(&[
                    ("content-encoding", "gzip"),
                    ("transfer-encoding", "chunked"),
                ]),
                &limits,
                finished_bytes(0, 231.0, 200),
            )
            .expect("chunked empty gzip stream must succeed"),
            Vec::<u8>::new()
        );
        assert_eq!(
            classify_missing_finished_body(
                &response(&[("content-encoding", "gzip"), ("content-length", "0")]),
                &limits,
                finished_bytes(0, 200.0, 200),
            )
            .expect("Content-Length: 0 coded response must succeed"),
            Vec::<u8>::new()
        );
    }
}

#[test]
fn missing_small_uncoded_or_coded_body_fails_with_network_error_not_limit_exceeded() {
    let limits = Limits {
        max_body_size: 1024 * 1024,
        ..Limits::default()
    };
    let err = classify_missing_finished_body(
        &response(&[("content-length", "512")]),
        &limits,
        finished_bytes(0, 640.0, 128),
    )
    .expect_err("missing non-empty uncoded body must not silently return empty");
    assert_ne!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);

    // 100-byte gzip cannot expand past 1 MiB (max ~84 KiB), so NotFound is not limit exceeded.
    let err = classify_missing_finished_body(
        &response(&[("content-encoding", "gzip"), ("content-length", "100")]),
        &limits,
        finished_bytes(0, 300.0, 200),
    )
    .expect_err("missing small coded body must not be classified as response_limit_exceeded");
    assert_ne!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);
}

#[test]
fn non_eviction_response_body_failure_never_reports_response_limit_exceeded() {
    let limits = Limits {
        max_body_size: 1024 * 1024,
        ..Limits::default()
    };
    let coded_resp = response(&[("content-encoding", "gzip"), ("content-length", "7971252")]);

    // Protocol or Base64 failure after LoadingFinished must report a network error, not limit exceeded.
    let err = classify_finished_response_body(
        ResponseBody::Failed,
        &coded_resp,
        &limits,
        finished_bytes(0, 7_971_452.0, 200),
    )
    .expect_err("non-eviction finished body failure must fail");
    assert_ne!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);

    // Protocol or Base64 failure on an aborted coded response must stay cut, not limit exceeded.
    assert_eq!(
        classify_cut_response_body(ResponseBody::Failed, &coded_resp, &limits, 0, true)
            .expect("non-eviction cut body failure must fall back to cut"),
        (Vec::new(), 0)
    );
}

#[test]
fn aborted_oversized_coded_response_with_missing_body_fails_with_response_limit_exceeded() {
    let one_mib = Limits {
        max_body_size: 1024 * 1024,
        ..Limits::default()
    };
    let default_limits = Limits::default();

    // Non-committable NUL-containing gzip body (6.body-limits.test/) aborted by Chromium.
    let err = classify_missing_cut_body(
        &response(&[("content-encoding", "gzip"), ("content-length", "7971252")]),
        &one_mib,
        0,
        true,
    )
    .expect_err("aborted oversized coded body must fail with response_limit_exceeded");
    assert_eq!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);

    // Compressed Content-Length <= max_body_size (71 KiB gzip -> 70 MiB NULs at 64 MiB default cap).
    let err = classify_missing_cut_body(
        &response(&[("content-encoding", "gzip"), ("content-length", "71372")]),
        &default_limits,
        0,
        true,
    )
    .expect_err("aborted compressed-CL <= cap oversized gzip must fail with limit exceeded");
    assert_eq!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);

    // Chunked oversized NUL-containing gzip (2 MiB NULs at 1 MiB cap, no Content-Length).
    let err = classify_missing_cut_body(
        &response(&[
            ("content-encoding", "gzip"),
            ("transfer-encoding", "chunked"),
        ]),
        &one_mib,
        0,
        true,
    )
    .expect_err("aborted chunked oversized coded body must fail with response_limit_exceeded");
    assert_eq!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);

    // Network truncation (not browser abort) stays a cut body for both CL and chunked coded responses.
    assert_eq!(
        classify_missing_cut_body(
            &response(&[("content-encoding", "gzip"), ("content-length", "7971252")]),
            &one_mib,
            0,
            false,
        )
        .expect("non-aborted CL truncation must stay cut"),
        0
    );
    assert_eq!(
        classify_missing_cut_body(
            &response(&[
                ("content-encoding", "gzip"),
                ("transfer-encoding", "chunked"),
            ]),
            &one_mib,
            0,
            false,
        )
        .expect("non-aborted chunked truncation must stay cut"),
        0
    );

    // Genuinely empty or small coded responses stay cut even if aborted with missing body.
    assert_eq!(
        classify_missing_cut_body(
            &response(&[("content-encoding", "gzip"), ("content-length", "0")]),
            &one_mib,
            0,
            true,
        )
        .expect("aborted Content-Length: 0 coded response must stay cut"),
        0
    );
    assert_eq!(
        classify_missing_cut_body(
            &response(&[("content-encoding", "gzip"), ("content-length", "20")]),
            &one_mib,
            0,
            true,
        )
        .expect("aborted empty 20-byte gzip must stay cut"),
        0
    );
    assert_eq!(
        classify_missing_cut_body(
            &response(&[("content-encoding", "gzip"), ("content-length", "40")]),
            &default_limits,
            0,
            true,
        )
        .expect("aborted small gzip that cannot exceed cap must stay cut"),
        0
    );
}

enum ExtraInfo {
    Absent,
    NoHeadersText,
    HeadersText(String),
}

struct ScriptedHop {
    url: String,
    status: u16,
    status_text: &'static str,
    response_headers: Vec<(&'static str, String)>,
    extra_info: ExtraInfo,
}

struct ScriptedFetch {
    hops: Vec<ScriptedHop>,
    response_received_encoded: f64,
    loading_finished_encoded: f64,
    loading_failed: Option<&'static str>,
}

fn request_paused_event(pause_id: &str, network_id: &str, url: &str) -> Value {
    replay::event(
        "Fetch.requestPaused",
        json!({
            "requestId": pause_id,
            "networkId": network_id,
            "frameId": replay::FRAME,
            "resourceType": "Document",
            "request": {
                "url": url,
                "method": "GET",
                "headers": {},
                "initialPriority": "VeryHigh",
                "referrerPolicy": "no-referrer"
            }
        }),
    )
}

fn response_extra_info_event(network_id: &str, status: u16, headers_text: Option<&str>) -> Value {
    let mut params = json!({
        "requestId": network_id,
        "blockedCookies": [],
        "headers": {},
        "resourceIPAddressSpace": "Public",
        "statusCode": status,
    });
    if let Some(text) = headers_text {
        params["headersText"] = json!(text);
    }
    replay::event("Network.responseReceivedExtraInfo", params)
}

fn response_paused_event(pause_id: &str, network_id: &str, hop: &ScriptedHop) -> Value {
    let headers: Vec<Value> = hop
        .response_headers
        .iter()
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect();
    replay::event(
        "Fetch.requestPaused",
        json!({
            "requestId": pause_id,
            "networkId": network_id,
            "frameId": replay::FRAME,
            "resourceType": "Document",
            "request": {
                "url": hop.url,
                "method": "GET",
                "headers": {},
                "initialPriority": "VeryHigh",
                "referrerPolicy": "no-referrer"
            },
            "responseStatusCode": hop.status,
            "responseStatusText": hop.status_text,
            "responseHeaders": headers
        }),
    )
}

fn response_received_event(network_id: &str, hop: &ScriptedHop, encoded: f64) -> Value {
    replay::event(
        "Network.responseReceived",
        json!({
            "requestId": network_id,
            "loaderId": "loader-1",
            "timestamp": 1.0,
            "type": "Document",
            "hasExtraInfo": !matches!(hop.extra_info, ExtraInfo::Absent),
            "frameId": replay::FRAME,
            "response": {
                "url": hop.url,
                "status": hop.status,
                "statusText": hop.status_text,
                "headers": {},
                "mimeType": "text/plain",
                "charset": "",
                "connectionReused": false,
                "connectionId": 1.0,
                "encodedDataLength": encoded,
                "securityState": "insecure"
            }
        }),
    )
}

fn loading_finished_event(network_id: &str, encoded: f64) -> Value {
    replay::event(
        "Network.loadingFinished",
        json!({
            "requestId": network_id,
            "timestamp": 2.0,
            "encodedDataLength": encoded
        }),
    )
}

fn loading_failed_event(network_id: &str, error_text: &str) -> Value {
    replay::event(
        "Network.loadingFailed",
        json!({
            "requestId": network_id,
            "timestamp": 2.0,
            "type": "Document",
            "errorText": error_text
        }),
    )
}

fn not_found_error(command: &Value) -> Value {
    json!({
        "id": command["id"],
        "sessionId": replay::SESSION,
        "error": {
            "code": -32000,
            "message": "No resource with given identifier found"
        }
    })
}

async fn play_to_response(
    played: &mut Played,
    network_id: &str,
    hops: &[ScriptedHop],
    before_head: &[Value],
) -> Value {
    let mut hop_index = 0usize;
    loop {
        let command = played.command().await;
        let method = command["method"].as_str().unwrap_or_default();
        match method {
            "Page.navigate" => {
                let first = &hops[0];
                played
                    .send(&[
                        replay::answer(
                            &command,
                            json!({ "frameId": replay::FRAME, "loaderId": "loader-1" }),
                        ),
                        request_paused_event("pause-req-0", network_id, &first.url),
                    ])
                    .await;
            }
            "Fetch.continueRequest" => {
                let pause_id = command["params"]["requestId"].as_str().unwrap_or_default();
                if pause_id.starts_with("pause-req-") {
                    let hop = &hops[hop_index];
                    let mut messages = vec![replay::answer(&command, json!({}))];
                    messages.extend_from_slice(before_head);
                    match &hop.extra_info {
                        ExtraInfo::Absent => {}
                        ExtraInfo::NoHeadersText => {
                            messages.push(response_extra_info_event(network_id, hop.status, None));
                        }
                        ExtraInfo::HeadersText(text) => {
                            messages.push(response_extra_info_event(
                                network_id,
                                hop.status,
                                Some(text.as_str()),
                            ));
                        }
                    }
                    messages.push(response_paused_event(
                        &format!("pause-resp-{hop_index}"),
                        network_id,
                        hop,
                    ));
                    played.send(&messages).await;
                } else {
                    hop_index += 1;
                    let next_hop = &hops[hop_index];
                    played
                        .send(&[
                            replay::answer(&command, json!({})),
                            request_paused_event(
                                &format!("pause-req-{hop_index}"),
                                network_id,
                                &next_hop.url,
                            ),
                        ])
                        .await;
                }
            }
            "Fetch.continueResponse" => {
                assert_eq!(hop_index + 1, hops.len());
                return command;
            }
            "Network.getResponseBody" | "Page.stopLoading" => {
                panic!("unexpected command before the response head: {command}");
            }
            _ => {
                played.send(&[replay::answer(&command, json!({}))]).await;
            }
        }
    }
}

async fn play_scripted_fetch(played: &mut Played, script: &ScriptedFetch) {
    let network_id = "req-1";
    let command = play_to_response(played, network_id, &script.hops, &[]).await;
    let final_hop = script.hops.last().expect("at least one hop");
    let end = match script.loading_failed {
        Some(error_text) => loading_failed_event(network_id, error_text),
        None => loading_finished_event(network_id, script.loading_finished_encoded),
    };
    played
        .send(&[
            replay::answer(&command, json!({})),
            response_received_event(network_id, final_hop, script.response_received_encoded),
            end,
        ])
        .await;
    if script
        .loading_failed
        .is_some_and(|error| goodfetch_engine::net_error::NetError::of(error).fails_to_decode())
    {
        return;
    }
    let command = played.command().await;
    assert_eq!(command["method"], "Network.getResponseBody");
    played.send(&[not_found_error(&command)]).await;
}

#[derive(Clone, Copy)]
enum ScriptedEntry {
    Send,
    OpenAndRead,
}

fn run_played<Play, Fut>(
    entry: ScriptedEntry,
    url: &str,
    limits: Limits,
    max_redirects: u32,
    play: Play,
) -> Result<Body, goodfetch_engine::CallError>
where
    Play: FnOnce(Played) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    runtime().block_on(async {
        let ((connection, conn_driver), played) = replay::connected();
        let driver = PageDriver::played(connection);
        let reading = driver.reading(None);
        let session = session_side();
        let held = hold_page(&PageId("page-1".to_owned()), &session);
        let sender = held
            .engine_requests()
            .expect("held page provides engine requests");
        let request = Request {
            url,
            method: None,
            headers: None,
            post_data: None,
            max_redirects,
            option: "fetch.redirect.max",
            limits,
            read: BodyRead::Whole,
            placeholders: None,
            observer: None,
        };
        let mut document_continued = false;
        let (result, (), ()) = tokio::join!(
            async {
                let body = match entry {
                    ScriptedEntry::Send => {
                        send(&driver, &mut document_continued, &sender, &request)
                            .await
                            .map(|fetched| fetched.body)
                    }
                    ScriptedEntry::OpenAndRead => {
                        let mut isolated = false;
                        match open(
                            &driver,
                            &mut document_continued,
                            &mut isolated,
                            &sender,
                            &request,
                        )
                        .await
                        {
                            Ok(Opened::Ready { fetched, .. }) => Ok(fetched.body),
                            Ok(Opened::Paused { pending, .. }) => {
                                pending.read(&driver, &mut document_continued).await
                            }
                            Err(err) => Err(err),
                        }
                    }
                };
                drop(driver);
                body
            },
            play(played),
            async {
                let _ = tokio::join!(conn_driver.run(), reading);
            },
        );
        result
    })
}

fn run_scripted(
    entry: ScriptedEntry,
    limits: Limits,
    max_redirects: u32,
    script: &ScriptedFetch,
) -> Result<Body, goodfetch_engine::CallError> {
    run_played(
        entry,
        &script.hops[0].url,
        limits,
        max_redirects,
        |mut played| async move {
            play_scripted_fetch(&mut played, script).await;
            played.hold().await;
        },
    )
}

fn data_received_event(network_id: &str, bytes: i32) -> Value {
    replay::event(
        "Network.dataReceived",
        json!({
            "requestId": network_id, "timestamp": 1.5, "dataLength": bytes, "encodedDataLength": bytes
        }),
    )
}

fn read_two_chunks(
    entry: ScriptedEntry,
    last: i32,
    expected_command: &str,
) -> Result<Body, goodfetch_engine::CallError> {
    let url = "http://chunks.test/";
    let limits = Limits {
        max_body_size: 64,
        ..Limits::default()
    };
    run_played(entry, url, limits, 5, |mut played| async move {
        let hop = ScriptedHop {
            url: url.to_owned(),
            status: 200,
            status_text: "OK",
            response_headers: Vec::new(),
            extra_info: ExtraInfo::Absent,
        };
        let id = "document";
        let command = play_to_response(
            &mut played,
            id,
            std::slice::from_ref(&hop),
            &[
                data_received_event(id, 100),
                loading_finished_event(id, 100.0),
            ],
        )
        .await;
        played
            .send(&[
                replay::answer(&command, json!({})),
                response_received_event(id, &hop, 100.0),
                data_received_event("other", 100),
                loading_failed_event("other", "net::ERR_ABORTED"),
                loading_finished_event("other", 100.0),
                data_received_event(id, 32),
                data_received_event(id, last),
                loading_finished_event(id, 164.0),
            ])
            .await;
        let command = played.command().await;
        assert_eq!(command["method"], expected_command);
        let reply = if expected_command == "Network.getResponseBody" {
            assert_eq!(command["params"]["requestId"], id);
            json!({"body": "a".repeat(64), "base64Encoded": false})
        } else {
            json!({})
        };
        played.send(&[replay::answer(&command, reply)]).await;
        played.hold().await;
    })
}

#[rstest::rstest]
#[case::send(ScriptedEntry::Send)]
#[case::open(ScriptedEntry::OpenAndRead)]
fn only_the_active_response_counts_toward_the_decoded_limit(#[case] entry: ScriptedEntry) {
    let result = read_two_chunks(entry, 32, "Network.getResponseBody");
    assert!(matches!(result, Ok(Body::Whole(bytes)) if bytes == [b'a'; 64]));
}

#[rstest::rstest]
#[case::send(ScriptedEntry::Send)]
#[case::open(ScriptedEntry::OpenAndRead)]
fn stops_at_the_first_decoded_byte_over_the_limit(#[case] entry: ScriptedEntry) {
    let result = read_two_chunks(entry, 33, "Page.stopLoading");
    let error = result.err().expect("stop on the first byte over the cap");
    assert_eq!(error.code(), RESPONSE_LIMIT_EXCEEDED.name);
}

#[rstest::rstest]
#[case::send(ScriptedEntry::Send)]
#[case::open(ScriptedEntry::OpenAndRead)]
fn aborted_no_content_is_a_complete_empty_body(#[case] entry: ScriptedEntry) {
    let url = "http://empty.test/";
    let body = run_played(entry, url, Limits::default(), 5, |mut played| async move {
        let hop = ScriptedHop {
            url: url.to_owned(),
            status: 204,
            status_text: "No Content",
            response_headers: Vec::new(),
            extra_info: ExtraInfo::Absent,
        };
        let command = play_to_response(&mut played, "req", &[hop], &[]).await;
        played
            .send(&[
                replay::answer(&command, json!({})),
                loading_failed_event("req", "net::ERR_ABORTED"),
            ])
            .await;
        played.hold().await;
    })
    .expect("204 does not require reading a body");
    assert!(matches!(body, Body::Whole(bytes) if bytes.is_empty()));
}

#[test]
fn extra_info_headers_text_prevents_under_subtraction_on_empty_chunked_response() {
    let disposition = format!("attachment; filename=\"{}.txt\"", "a".repeat(180));
    let wire_headers = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Disposition: {disposition}\r\n\r\n"
    );
    let wire_len = u64::try_from(wire_headers.len()).expect("fits in u64");
    assert!(wire_len > 250);
    let limits = Limits {
        max_body_size: 64,
        ..Limits::default()
    };
    let script = ScriptedFetch {
        hops: vec![ScriptedHop {
            url: "http://empty-chunked.test/".to_owned(),
            status: 200,
            status_text: "OK",
            response_headers: vec![
                ("Transfer-Encoding", "chunked".to_owned()),
                ("Content-Disposition", disposition),
            ],
            extra_info: ExtraInfo::HeadersText(wire_headers),
        }],
        // Post-Fetch.continueResponse rewritten headers (Content-Disposition stripped).
        response_received_encoded: 98.0,
        // Wire headers + 5-byte `0\r\n\r\n` terminator.
        #[expect(
            clippy::cast_precision_loss,
            reason = "small test header byte count is exact in f64"
        )]
        loading_finished_encoded: (wire_len + 5) as f64,
        loading_failed: None,
    };

    for entry in [ScriptedEntry::Send, ScriptedEntry::OpenAndRead] {
        let body = run_scripted(entry, limits, 5, &script)
            .expect("must return empty body rather than response_limit_exceeded");
        assert!(matches!(body, Body::Whole(ref bytes) if bytes.is_empty()));
    }
}

#[test]
fn extra_info_headers_text_prevents_over_subtraction_on_chunked_coded_bomb() {
    // 71-byte wire headers without Content-Type; inline_text_headers injects
    // Content-Type + X-Content-Type-Options so ResponseReceived.encodedDataLength (120)
    // exceeds the true wire headers (71).
    let wire_headers =
        "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nTransfer-Encoding: chunked\r\n\r\n"
            .to_owned();
    assert_eq!(wire_headers.len(), 71);
    let limits = Limits {
        max_body_size: 16 * 1024,
        ..Limits::default()
    };
    let script = ScriptedFetch {
        hops: vec![ScriptedHop {
            url: "http://coded-bomb.test/".to_owned(),
            status: 200,
            status_text: "OK",
            response_headers: vec![
                ("Content-Encoding", "gzip".to_owned()),
                ("Transfer-Encoding", "chunked".to_owned()),
            ],
            extra_info: ExtraInfo::HeadersText(wire_headers),
        }],
        response_received_encoded: 120.0,
        // 71 B wire headers + 46 B chunked gzip bomb + 5 B terminator = 122 B.
        loading_finished_encoded: 122.0,
        loading_failed: None,
    };

    for entry in [ScriptedEntry::Send, ScriptedEntry::OpenAndRead] {
        let err = run_scripted(entry, limits, 5, &script)
            .err()
            .expect("must report response_limit_exceeded for evicted coded bomb");
        assert_eq!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);
    }
}

#[test]
fn falls_back_to_response_received_header_bytes_when_extra_info_lacks_headers_text() {
    let limits = Limits {
        max_body_size: 64,
        ..Limits::default()
    };
    // Covers: (1) no ResponseReceivedExtraInfo, (2) HTTP/2 headersText: None,
    // and (3) empty headersText: Some("").
    for extra_info in [
        ExtraInfo::Absent,
        ExtraInfo::NoHeadersText,
        ExtraInfo::HeadersText(String::new()),
    ] {
        let body = run_scripted(
            ScriptedEntry::Send,
            limits,
            5,
            &ScriptedFetch {
                hops: vec![ScriptedHop {
                    url: "http://h2-empty.test/".to_owned(),
                    status: 200,
                    status_text: "OK",
                    response_headers: vec![("Transfer-Encoding", "chunked".to_owned())],
                    extra_info,
                }],
                response_received_encoded: 200.0,
                loading_finished_encoded: 205.0,
                loading_failed: None,
            },
        )
        .expect("missing/empty extraInfo headersText must fall back to ResponseReceived");
        assert!(matches!(body, Body::Whole(ref bytes) if bytes.is_empty()));
    }
}

#[test]
fn redirect_resets_extra_info_header_bytes_between_hops() {
    let hop1_headers = format!(
        "HTTP/1.1 302 Found\r\nLocation: http://redirect.test/final\r\nX-Pad: {}\r\n\r\n",
        "x".repeat(240)
    );
    assert!(hop1_headers.len() > 280);
    let limits = Limits {
        max_body_size: 16 * 1024,
        ..Limits::default()
    };

    // Case 1: Hop 1 has large HTTP/1.1 headersText, Hop 2 is HTTP/2 (no headersText).
    // If hop 1's header length leaked, `150 - 300 - 5 = 0` would falsely return empty Ok.
    let err = run_scripted(
        ScriptedEntry::Send,
        limits,
        5,
        &ScriptedFetch {
            hops: vec![
                ScriptedHop {
                    url: "http://redirect.test/start".to_owned(),
                    status: 302,
                    status_text: "Found",
                    response_headers: vec![("Location", "http://redirect.test/final".to_owned())],
                    extra_info: ExtraInfo::HeadersText(hop1_headers.clone()),
                },
                ScriptedHop {
                    url: "http://redirect.test/final".to_owned(),
                    status: 200,
                    status_text: "OK",
                    response_headers: vec![
                        ("Content-Encoding", "gzip".to_owned()),
                        ("Transfer-Encoding", "chunked".to_owned()),
                    ],
                    extra_info: ExtraInfo::NoHeadersText,
                },
            ],
            response_received_encoded: 90.0,
            loading_finished_encoded: 150.0,
            loading_failed: None,
        },
    )
    .err()
    .expect("hop 1 headersText must not leak into hop 2 HTTP/2 fallback");
    assert_eq!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);

    // Case 2: Both hops are HTTP/1.1; hop 2's 71 B headersText replaces hop 1's large headersText
    // and overrides rewritten ResponseReceived.encodedDataLength (120 B).
    let hop2_headers =
        "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nTransfer-Encoding: chunked\r\n\r\n"
            .to_owned();
    let err = run_scripted(
        ScriptedEntry::Send,
        limits,
        5,
        &ScriptedFetch {
            hops: vec![
                ScriptedHop {
                    url: "http://redirect.test/start".to_owned(),
                    status: 302,
                    status_text: "Found",
                    response_headers: vec![("Location", "http://redirect.test/final".to_owned())],
                    extra_info: ExtraInfo::HeadersText(hop1_headers),
                },
                ScriptedHop {
                    url: "http://redirect.test/final".to_owned(),
                    status: 200,
                    status_text: "OK",
                    response_headers: vec![
                        ("Content-Encoding", "gzip".to_owned()),
                        ("Transfer-Encoding", "chunked".to_owned()),
                    ],
                    extra_info: ExtraInfo::HeadersText(hop2_headers),
                },
            ],
            response_received_encoded: 120.0,
            loading_finished_encoded: 122.0,
            loading_failed: None,
        },
    )
    .err()
    .expect("hop 2 headersText must override both hop 1 and rewritten ResponseReceived");
    assert_eq!(err.code(), RESPONSE_LIMIT_EXCEEDED.name);
}

/// Both early refusal (`Send`) and already-returned status followed by a
/// failed body read (`OpenAndRead`) distinguish coding diagnostics
/// (`ERR_ZSTD_WINDOW_SIZE_TOO_BIG`, `ERR_CONTENT_DECODING_FAILED`) from
/// an interrupted stream (`Body::Cut` -> `response_truncated`) (#4913).
#[rstest::rstest]
#[case::send_zstd_window(ScriptedEntry::Send, "net::ERR_ZSTD_WINDOW_SIZE_TOO_BIG")]
#[case::send_content_decoding(ScriptedEntry::Send, "net::ERR_CONTENT_DECODING_FAILED")]
#[case::open_zstd_window(ScriptedEntry::OpenAndRead, "net::ERR_ZSTD_WINDOW_SIZE_TOO_BIG")]
#[case::open_content_decoding(ScriptedEntry::OpenAndRead, "net::ERR_CONTENT_DECODING_FAILED")]
fn browser_fetch_distinguishes_coding_diagnostics_from_cut_on_early_and_late_reads(
    #[case] entry: ScriptedEntry,
    #[case] net_error: &'static str,
) {
    let err = run_scripted(
        entry,
        Limits::default(),
        5,
        &ScriptedFetch {
            hops: vec![ScriptedHop {
                url: "http://coding.test/page".to_owned(),
                status: 200,
                status_text: "OK",
                response_headers: vec![("Content-Encoding", "zstd".to_owned())],
                extra_info: ExtraInfo::Absent,
            }],
            response_received_encoded: 120.0,
            loading_finished_encoded: 0.0,
            loading_failed: Some(net_error),
        },
    )
    .err()
    .expect("coding failure must fail with navigation_failed, never Body::Cut");
    assert_eq!(err.code(), goodfetch_protocol::page::NAVIGATION_FAILED.name);
    assert_eq!(
        err.details()
            .and_then(|details| details.get("error"))
            .and_then(Value::as_str),
        Some(net_error)
    );

    let cut = run_scripted(
        entry,
        Limits::default(),
        5,
        &ScriptedFetch {
            hops: vec![ScriptedHop {
                url: "http://coding.test/cut".to_owned(),
                status: 200,
                status_text: "OK",
                response_headers: vec![("Transfer-Encoding", "chunked".to_owned())],
                extra_info: ExtraInfo::Absent,
            }],
            response_received_encoded: 120.0,
            loading_finished_encoded: 0.0,
            loading_failed: Some("net::ERR_INCOMPLETE_CHUNKED_ENCODING"),
        },
    )
    .expect("interrupted stream must surface Body::Cut");
    assert!(
        matches!(cut, Body::Cut { .. }),
        "expected Body::Cut for interrupted stream"
    );
}

/// When the egress relay rejects a malformed bare-CR response head before
/// any byte reaches Chromium, `browser_fetch` (`Send` and `OpenAndRead`)
/// fails with `navigation_failed` carrying `net::ERR_INVALID_HTTP_RESPONSE`,
/// delivers zero response-stage headers/cookies/redirects to the handler,
/// and a subsequent control fetch succeeds cleanly (ADRs 0067 and 0118,
/// #4911 spec-B4/disp-B7).
#[rstest::rstest]
#[case::send(ScriptedEntry::Send)]
#[case::open_and_read(ScriptedEntry::OpenAndRead)]
fn browser_fetch_rejects_bare_cr_before_response_delivery_and_keeps_control_clean(
    #[case] entry: ScriptedEntry,
) {
    let run_early_fail = |url: &str| {
        run_played(entry, url, Limits::default(), 5, |mut played| async move {
            // Drive Navigate -> requestPaused -> continueRequest -> immediate
            // loadingFailed(ERR_INVALID_HTTP_RESPONSE) with ZERO responsePaused
            // or responseReceived delivery.
            let mut saw_navigate = false;
            loop {
                let command = played.command().await;
                match command["method"].as_str().unwrap_or_default() {
                    "Page.navigate" => {
                        saw_navigate = true;
                        played
                            .send(&[
                                replay::answer(
                                    &command,
                                    json!({
                                        "frameId": replay::FRAME,
                                        "loaderId": "loader-1"
                                    }),
                                ),
                                request_paused_event("pause-req-0", "req-bare-cr", url),
                            ])
                            .await;
                    }
                    "Fetch.continueRequest" => {
                        played
                            .send(&[
                                replay::answer(&command, json!({})),
                                loading_failed_event(
                                    "req-bare-cr",
                                    "net::ERR_INVALID_HTTP_RESPONSE",
                                ),
                            ])
                            .await;
                        break;
                    }
                    "Fetch.continueResponse" | "Network.getResponseBody" => {
                        panic!("unexpected response-stage CDP command: {command}");
                    }
                    _ => {
                        played.send(&[replay::answer(&command, json!({}))]).await;
                    }
                }
            }
            assert!(saw_navigate, "expected Page.navigate");
            played.hold().await;
        })
    };

    for hostile_url in [
        "http://barecr.test/bare-cr-cookie",
        "http://barecr.test/bare-cr-redirect",
    ] {
        let err = run_early_fail(hostile_url)
            .err()
            .expect("bare-CR refusal must fail browser_fetch before response delivery");
        assert_eq!(err.code(), goodfetch_protocol::page::NAVIGATION_FAILED.name);
        assert_eq!(
            err.details()
                .and_then(|d| d.get("error"))
                .and_then(Value::as_str),
            Some("net::ERR_INVALID_HTTP_RESPONSE")
        );
    }

    // Control request succeeds cleanly with zero side effects.
    let control = run_scripted(
        entry,
        Limits::default(),
        5,
        &ScriptedFetch {
            hops: vec![ScriptedHop {
                url: "http://barecr.test/control".to_owned(),
                status: 200,
                status_text: "OK",
                response_headers: vec![("Content-Length", "0".to_owned())],
                extra_info: ExtraInfo::Absent,
            }],
            response_received_encoded: 40.0,
            loading_finished_encoded: 40.0,
            loading_failed: None,
        },
    )
    .expect("control browser_fetch must succeed cleanly");
    assert!(matches!(control, Body::Whole(_)));
}

async fn open_test_proxy(
    env: &goodfetch_test_support::TestEnv,
    live: &crate::live_run::LiveRun,
    politeness_path: std::path::PathBuf,
    store_owner: &std::sync::Arc<goodfetch_engine::tasks::TaskOwner>,
    vfs: Option<String>,
    run_settings: Value,
) -> std::sync::Arc<crate::proxy::SessionProxy> {
    use std::sync::Arc;

    use goodfetch_engine::politeness::{
        PolitenessOptions, RunPoliteness, RunPolitenessParts, SharedPoliteness,
        SharedPolitenessParts,
    };
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::settings::SettingsLayer;

    use crate::proxy::{Opening, RunPowers, SessionProxy, TABLES};

    let home = goodfetch_engine::home::Home::new(env.home().to_path_buf());
    let secrets = goodfetch_engine::secrets::Secrets::new(
        goodfetch_engine::secrets::Carried {
            environment: std::collections::BTreeMap::new(),
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: home.clone(),
            entropy: live.run.entropy.fork().await,
        },
        Arc::new(goodfetch_engine::audit::AuditLog::of(
            &home,
            None,
            Arc::clone(store_owner),
        )),
        Arc::clone(store_owner),
        live.run.identity.clock(),
    );
    let shared = Arc::new(SharedPoliteness::new(SharedPolitenessParts {
        path: politeness_path,
        options: PolitenessOptions {
            vfs,
            ..PolitenessOptions::default()
        },
        tables: vec![TABLES],
        holder_gone: |_, _| false,
        engine: "test-browser-fetch".to_owned(),
        clock: live.run.identity.clock(),
        secrets,
        owner: store_owner.part("Politeness store"),
    }));
    let politeness = RunPoliteness::new(RunPolitenessParts {
        shared,
        run_id: live.run.identity.id().to_string(),
        epoch: 1,
        folder: live.run.identity.folder().to_owned(),
        admits: false,
        on_storage_failures: Box::new(|_, _| {}),
        on_store_degraded: None,
        owner: live.run.identity.owner().state_owner(),
    });
    let powers = RunPowers {
        identity: live.run.identity.clone(),
        secrets: live.run.keys.secrets().clone(),
        politeness,
        charging: live.run.charging.clone(),
        refusals: live.run.engine.refusals(),
        plugins: Arc::clone(&live.run.plugins),
    };
    let Value::Object(map) = run_settings else {
        unreachable!("settings object");
    };
    let layers = Layers {
        run: Values::read(SettingsLayer::Run, &map, Product::Collie).unwrap(),
        ..Layers::default()
    };
    let settings = resolve(&layers, Product::Collie, Product::Collie).unwrap();
    Arc::new(
        SessionProxy::open(
            &settings,
            &powers,
            &Opening {
                session: &SessionId("s-browser-fetch".to_owned()),
                ordinal: 1,
                currencies: &[],
                proxy_kind: None,
            },
        )
        .await
        .unwrap()
        .expect("SessionProxy opens"),
    )
}

async fn play_redirect_to_withheld_hop(
    mut played: Played,
    net_id: &str,
    loader_id: &str,
    hop1: &ScriptedHop,
    hop2_url: &str,
    before_hop2: impl FnOnce(),
) -> Vec<String> {
    let mut ids = Vec::new();
    let mut before_hop2 = Some(before_hop2);
    loop {
        let cmd = played.command().await;
        match cmd["method"].as_str().unwrap_or_default() {
            "Page.navigate" => {
                played
                    .send(&[
                        replay::answer(
                            &cmd,
                            json!({ "frameId": replay::FRAME, "loaderId": loader_id }),
                        ),
                        request_paused_event("pause-req-0", net_id, &hop1.url),
                    ])
                    .await;
            }
            "Fetch.continueRequest" => {
                let id = cmd["params"]["requestId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                ids.push(id.clone());
                if id == "pause-req-0" {
                    played
                        .send(&[
                            replay::answer(&cmd, json!({})),
                            response_paused_event("pause-resp-0", net_id, hop1),
                        ])
                        .await;
                } else {
                    if let Some(hook) = before_hop2.take() {
                        hook();
                    }
                    played
                        .send(&[
                            replay::answer(&cmd, json!({})),
                            request_paused_event("pause-req-1", net_id, hop2_url),
                        ])
                        .await;
                }
            }
            "Fetch.failRequest" => {
                assert_eq!(cmd["params"]["requestId"], "pause-req-1", "{cmd}");
                assert_eq!(cmd["params"]["errorReason"], "Failed", "{cmd}");
                played.send(&[replay::answer(&cmd, json!({}))]).await;
                break;
            }
            _ => {
                played.send(&[replay::answer(&cmd, json!({}))]).await;
            }
        }
    }
    played.hold().await;
    ids
}

/// `browser_fetch::send` withholds proxied hops unsent on Politeness
/// store-open failure — both on an initial proxied hop and on a redirect
/// from a `proxy.bypass` direct hop — while continuing the bypassed direct
/// hop and sending zero `Fetch.continueRequest` commands for withheld hops
/// (#4904).
#[test]
fn browser_fetch_withholds_proxied_hops_on_store_open_failure_and_allows_bypass() {
    use std::sync::Arc;

    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;
    use goodfetch_test_support::TestEnv;

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = crate::live_run::LiveRun::start(&env).await;
        let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let proxy = open_test_proxy(
            &env,
            &live,
            env.home().to_path_buf(),
            &store_owner,
            None,
            json!({
                "proxy": { "server": "http://127.0.0.1:3128", "bypass": "direct.test" },
                "politeness": { "proxy": { "concurrency": 1 } },
            }),
        )
        .await;

        let run_case = async {
            // 1. Initial proxied hop -> withheld unsent with Fetch.failRequest(Failed).
            let ((connection, conn_driver), mut played) = replay::connected();
            let driver = PageDriver::played(connection).with_proxy(Arc::clone(&proxy));
            let reading = driver.reading(None);
            let session = session_side();
            let held = hold_page(&PageId("page-bf-1".to_owned()), &session);
            let sender = held.engine_requests().expect("engine requests");
            let request = Request {
                url: "http://proxied.test/start",
                method: None,
                headers: None,
                post_data: None,
                max_redirects: 5,
                option: "fetch.redirect.max",
                limits: Limits::default(),
                read: BodyRead::Whole,
                placeholders: None,
                observer: None,
            };
            let mut document_continued = false;
            let (initial_res, initial_continues, ()) = tokio::join!(
                async {
                    let res = send(&driver, &mut document_continued, &sender, &request).await;
                    drop(driver);
                    res
                },
                async {
                    let mut continues = 0usize;
                    loop {
                        let cmd = played.command().await;
                        match cmd["method"].as_str().unwrap_or_default() {
                            "Page.navigate" => {
                                played
                                    .send(&[
                                        replay::answer(
                                            &cmd,
                                            json!({ "frameId": replay::FRAME, "loaderId": "l1" }),
                                        ),
                                        request_paused_event(
                                            "pause-init",
                                            "net-init",
                                            "http://proxied.test/start",
                                        ),
                                    ])
                                    .await;
                            }
                            "Fetch.continueRequest" => {
                                continues += 1;
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                            }
                            "Fetch.failRequest" => {
                                assert_eq!(cmd["params"]["errorReason"], "Failed", "{cmd}");
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                                break;
                            }
                            _ => {
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                            }
                        }
                    }
                    played.hold().await;
                    continues
                },
                async {
                    let _ = tokio::join!(conn_driver.run(), reading);
                },
            );
            let err = initial_res
                .err()
                .expect("initial proxied hop must be withheld");
            assert_eq!(err.code(), RUN_STATE_UNAVAILABLE.name);
            assert!(!err.retryable());
            assert_eq!(initial_continues, 0);

            // 2. Bypassed direct hop -> continued, redirects 302 to proxied host ->
            //    redirect hop is withheld unsent with Fetch.failRequest(Failed).
            let ((connection, conn_driver), played) = replay::connected();
            let driver = PageDriver::played(connection).with_proxy(Arc::clone(&proxy));
            let reading = driver.reading(None);
            let session = session_side();
            let held = hold_page(&PageId("page-bf-2".to_owned()), &session);
            let sender = held.engine_requests().expect("engine requests");
            let request = Request {
                url: "http://direct.test/start",
                method: None,
                headers: None,
                post_data: None,
                max_redirects: 5,
                option: "fetch.redirect.max",
                limits: Limits::default(),
                read: BodyRead::Whole,
                placeholders: None,
                observer: None,
            };
            let mut document_continued = false;
            let hop1 = ScriptedHop {
                url: "http://direct.test/start".to_owned(),
                status: 302,
                status_text: "Found",
                response_headers: vec![("Location", "http://proxied.test/after".to_owned())],
                extra_info: ExtraInfo::Absent,
            };
            let (redir_res, continued_ids, ()) = tokio::join!(
                async {
                    let res = send(&driver, &mut document_continued, &sender, &request).await;
                    drop(driver);
                    res
                },
                async {
                    play_redirect_to_withheld_hop(
                        played,
                        "net-redir",
                        "l2",
                        &hop1,
                        "http://proxied.test/after",
                        || {},
                    )
                    .await
                },
                async {
                    let _ = tokio::join!(conn_driver.run(), reading);
                },
            );
            let err = redir_res
                .err()
                .expect("proxied redirect hop must be withheld");
            assert_eq!(err.code(), RUN_STATE_UNAVAILABLE.name);
            assert!(!err.retryable());
            assert_eq!(continued_ids, vec!["pause-req-0", "pause-resp-0"]);
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test"),
        }
        store_owner.stop().await;
        drop(live);
        engine.await;
    });
}

/// `browser_fetch` releases a held proxy Permit on `PendingBody::abort` and
/// withholds a redirected proxied hop unsent when Politeness permit-take
/// fails mid-load (`IoFault::Full`) (#4904).
#[test]
fn browser_fetch_releases_permit_on_abort_and_withholds_on_take_failure() {
    use std::sync::Arc;

    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;
    use goodfetch_test_support::{CrashVfs, IoFault, TestEnv};

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = crate::live_run::LiveRun::start(&env).await;
        let vfs = CrashVfs::register(&env.unique_name("bf-take-fail"), env.seed()).unwrap();
        let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let proxy = open_test_proxy(
            &env,
            &live,
            env.home().join("politeness-bf-take.sqlite"),
            &store_owner,
            Some(vfs.name().to_owned()),
            json!({
                "proxy": { "server": "http://127.0.0.1:3128", "username": "bf-acct" },
                "politeness": { "delegation": false, "proxy": { "concurrency": 1 } },
            }),
        )
        .await;

        let run_case = async {
            // 1. `open()` holds proxy_permit into `PendingBody`; `abort()` releases the
            //    `concurrency: 1` slot immediately.
            let ((connection, conn_driver), mut played) = replay::connected();
            let driver = PageDriver::played(connection).with_proxy(Arc::clone(&proxy));
            let reading = driver.reading(None);
            let session = session_side();
            let held = hold_page(&PageId("page-bf-open".to_owned()), &session);
            let sender = held.engine_requests().expect("engine requests");
            let request = Request {
                url: "http://proxied.test/head",
                method: None,
                headers: None,
                post_data: None,
                max_redirects: 5,
                option: "fetch.redirect.max",
                limits: Limits::default(),
                read: BodyRead::Whole,
                placeholders: None,
                observer: None,
            };
            let ok_hop = ScriptedHop {
                url: "http://proxied.test/head".to_owned(),
                status: 200,
                status_text: "OK",
                response_headers: vec![("Content-Type", "text/html".to_owned())],
                extra_info: ExtraInfo::Absent,
            };
            let mut document_continued = false;
            let mut isolated = false;
            let ((), (), ()) = tokio::join!(
                async {
                    let opened = open(
                        &driver,
                        &mut document_continued,
                        &mut isolated,
                        &sender,
                        &request,
                    )
                    .await
                    .expect("open must pause at head");
                    let Opened::Paused { pending, .. } = opened else {
                        panic!("expected Opened::Paused");
                    };
                    pending.abort(&driver).await;
                    drop(driver);
                },
                async {
                    loop {
                        let cmd = played.command().await;
                        match cmd["method"].as_str().unwrap_or_default() {
                            "Page.navigate" => {
                                played
                                    .send(&[
                                        replay::answer(
                                            &cmd,
                                            json!({ "frameId": replay::FRAME, "loaderId": "l3" }),
                                        ),
                                        request_paused_event(
                                            "pause-head-req",
                                            "net-head",
                                            "http://proxied.test/head",
                                        ),
                                    ])
                                    .await;
                            }
                            "Fetch.continueRequest" => {
                                played
                                    .send(&[
                                        replay::answer(&cmd, json!({})),
                                        response_paused_event(
                                            "pause-head-resp",
                                            "net-head",
                                            &ok_hop,
                                        ),
                                    ])
                                    .await;
                            }
                            "Fetch.failRequest" => {
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                                break;
                            }
                            _ => {
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                            }
                        }
                    }
                    played.hold().await;
                },
                async {
                    let _ = tokio::join!(conn_driver.run(), reading);
                },
            );
            let slot = tokio::time::timeout(std::time::Duration::from_secs(2), proxy.permit())
                .await
                .expect("PendingBody::abort must release concurrency: 1 proxy slot")
                .expect("proxy permit must succeed");
            drop(slot);

            // 2. Ordinary grant on hop 1 -> 302 redirect -> inject IoFault::Full before
            //    hop 2 -> hop 2 withheld unsent with `run_state_unavailable`.
            let ((connection, conn_driver), played) = replay::connected();
            let driver = PageDriver::played(connection).with_proxy(Arc::clone(&proxy));
            let reading = driver.reading(None);
            let session = session_side();
            let held = hold_page(&PageId("page-bf-take".to_owned()), &session);
            let sender = held.engine_requests().expect("engine requests");
            let request = Request {
                url: "http://proxied.test/hop1",
                method: None,
                headers: None,
                post_data: None,
                max_redirects: 5,
                option: "fetch.redirect.max",
                limits: Limits::default(),
                read: BodyRead::Whole,
                placeholders: None,
                observer: None,
            };
            let hop1 = ScriptedHop {
                url: "http://proxied.test/hop1".to_owned(),
                status: 302,
                status_text: "Found",
                response_headers: vec![("Location", "http://proxied.test/hop2".to_owned())],
                extra_info: ExtraInfo::Absent,
            };
            let mut document_continued = false;
            let (take_res, (), ()) = tokio::join!(
                async {
                    let res = send(&driver, &mut document_continued, &sender, &request).await;
                    drop(driver);
                    res
                },
                async {
                    let _ = play_redirect_to_withheld_hop(
                        played,
                        "net-take",
                        "l4",
                        &hop1,
                        "http://proxied.test/hop2",
                        || vfs.fail_at(vfs.operations(), IoFault::Full),
                    )
                    .await;
                },
                async {
                    let _ = tokio::join!(conn_driver.run(), reading);
                },
            );
            let err = take_res
                .err()
                .expect("hop 2 must be withheld on permit-take failure");
            assert_eq!(err.code(), RUN_STATE_UNAVAILABLE.name);
            assert!(!err.retryable());
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test"),
        }
        store_owner.stop().await;
        drop(live);
        engine.await;
    });
}

/// Regression for #4900 (R4 B1): `browser_fetch::open` during WARC replay
/// preserves `recorded_at` as `FetchObservation::At(recorded_at)` on dated
/// entries (both 200 and `max_redirects: 0` 302 responses) and
/// `FetchObservation::Unknown` on undated entries, never falling back to
/// `FetchObservation::Live`.
#[test]
fn replay_open_preserves_dated_and_undated_warc_observation() {
    use std::sync::Arc;

    use bytes::Bytes;
    use goodfetch_engine::mask::Masks;
    use goodfetch_engine::response_cache::{Caching, ResponseSource};
    use goodfetch_engine::response_recording::{Replayed, http_date_from_headers};
    use goodfetch_test_support::{TestEnv, runtime};
    use serde_json::json;

    use crate::interception::tests::engine_requests_with_caching;
    use crate::live_run::LiveRun;
    use crate::page_value::FetchObservation;

    let dated_header = "Sat, 10 Jan 2026 08:30:00 GMT";
    let expected_dated =
        http_date_from_headers(&[("Date".to_owned(), dated_header.to_owned())]).unwrap();

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = LiveRun::start(&env).await;
        let replayed = Arc::new(
            Replayed::empty(Masks::new())
                .with_saved_document(
                    &url::Url::parse("https://replay.test/dated").unwrap(),
                    200,
                    vec![
                        ("content-type".to_owned(), "text/html".to_owned()),
                        ("date".to_owned(), dated_header.to_owned()),
                    ],
                    Bytes::from_static(b"<p>dated</p>"),
                )
                .with_saved_document(
                    &url::Url::parse("https://replay.test/undated").unwrap(),
                    200,
                    vec![("content-type".to_owned(), "text/html".to_owned())],
                    Bytes::from_static(b"<p>undated</p>"),
                )
                .with_saved_document(
                    &url::Url::parse("https://replay.test/redir").unwrap(),
                    302,
                    vec![
                        ("location".to_owned(), "/dated".to_owned()),
                        ("date".to_owned(), dated_header.to_owned()),
                    ],
                    Bytes::new(),
                ),
        );
        let caching = Caching::of(
            ResponseSource::default().recording(replayed),
            "test",
            live.run.identity.id().clone(),
            live.run.identity.clock(),
        );
        let sender = engine_requests_with_caching(caching);

        let open_replayed = |url: &'static str, max_redirects: u32| {
            let sender = sender.clone();
            async move {
                let ((connection, conn_driver), mut played) = replay::connected();
                let driver = PageDriver::played(connection);
                let reading = driver.reading(None);
                let request = Request {
                    url,
                    method: None,
                    headers: None,
                    post_data: None,
                    max_redirects,
                    option: "fetch.redirect.max",
                    limits: Limits::default(),
                    read: BodyRead::Whole,
                    placeholders: None,
                    observer: None,
                };
                let mut document_continued = false;
                let mut isolated = false;
                let (opened, (), ()) = tokio::join!(
                    async {
                        let res = open(
                            &driver,
                            &mut document_continued,
                            &mut isolated,
                            &sender,
                            &request,
                        )
                        .await
                        .expect("replayed browser_fetch::open must succeed");
                        drop(driver);
                        res
                    },
                    async {
                        loop {
                            let cmd = played.command().await;
                            let method = cmd["method"].as_str().unwrap_or_default();
                            if method == "Page.navigate" {
                                played
                                    .send(&[
                                        replay::answer(
                                            &cmd,
                                            json!({ "frameId": replay::FRAME, "loaderId": "l-rec" }),
                                        ),
                                        request_paused_event("pause-rec", "net-rec", url),
                                    ])
                                    .await;
                                continue;
                            }
                            played.send(&[replay::answer(&cmd, json!({}))]).await;
                            if method == "Fetch.failRequest" {
                                break;
                            }
                        }
                        played.hold().await;
                    },
                    async {
                        let _ = tokio::join!(conn_driver.run(), reading);
                    },
                );
                opened
            }
        };

        let run_case = async {
            let Opened::Ready { fetched: dated, .. } =
                open_replayed("https://replay.test/dated", 5).await
            else {
                panic!("dated WARC replay must return Opened::Ready");
            };
            assert_eq!(dated.observation, FetchObservation::At(expected_dated));

            let Opened::Ready {
                fetched: undated, ..
            } = open_replayed("https://replay.test/undated", 5).await
            else {
                panic!("undated WARC replay must return Opened::Ready");
            };
            assert_eq!(undated.observation, FetchObservation::Unknown);

            let Opened::Ready { fetched: redir, .. } =
                open_replayed("https://replay.test/redir", 0).await
            else {
                panic!("dated 302 WARC replay with max_redirects=0 must return Opened::Ready");
            };
            assert_eq!(redir.response.status, 302);
            assert_eq!(redir.observation, FetchObservation::At(expected_dated));
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test"),
        }
        drop(live);
        engine.await;
    });
}

/// `send_tracking` keeps `sent_any_hop == false` when a `NavigationGate`
/// denies admission or when the mandatory proxy store fails to open, and
/// refuses a non-HTTP(S) redirect (`file://`) unsent with `egress_refused`
/// (#4914).
#[test]
fn send_tracking_leaves_unsent_on_refusal_and_blocks_non_http_redirect() {
    use goodfetch_sync::{AtomicBool, Ordering};
    use std::sync::Arc;

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::egress::EGRESS_REFUSED;
    use goodfetch_protocol::page::{SITE_PREFERENCES_REFUSED, SitePreference};
    use goodfetch_protocol::run::RUN_STATE_UNAVAILABLE;
    use goodfetch_test_support::TestEnv;

    use super::send_tracking;
    use crate::page_value::{
        Admission, DocumentJudgment, DocumentResponse, Navigation, NavigationGate, PageValue,
        Refusal, Sending,
    };

    #[derive(Debug)]
    struct DenyGate;

    impl NavigationGate for DenyGate {
        fn admit<'a>(&'a self, _navigation: &'a Navigation) -> Admission<'a> {
            Box::pin(async {
                Err(Refusal::Preference {
                    reason: SitePreference::RobotsTxt,
                    message: "disallowed by robots.txt".to_owned(),
                })
            })
        }

        fn sending<'a>(&'a self, _url: &'a str) -> Sending<'a> {
            Box::pin(async {})
        }

        fn judge_document<'a>(
            &'a self,
            _response: &'a DocumentResponse<'a>,
        ) -> DocumentJudgment<'a> {
            Box::pin(std::future::ready(Ok(())))
        }

        fn reads_document_body(&self) -> bool {
            false
        }
    }

    async fn run_tracked_refusal(
        driver: PageDriver,
        run_conn: impl Future<Output = ()>,
        mut played: replay::Played,
        sender: &super::EngineRequests,
        request: &Request<'_>,
        tag: &str,
        redirect_hop: Option<&ScriptedHop>,
    ) -> (Result<super::Fetched, goodfetch_engine::CallError>, bool) {
        let reading = driver.reading(None);
        let sent_any_hop = AtomicBool::new(false);
        let mut document_continued = false;
        let (res, (), ()) = tokio::join!(
            async {
                let out = send_tracking(
                    &driver,
                    &mut document_continued,
                    sender,
                    request,
                    &sent_any_hop,
                    Some(driver.default_navigation_deadline()),
                )
                .await;
                drop(driver);
                out
            },
            async {
                loop {
                    let cmd = played.command().await;
                    match cmd["method"].as_str().unwrap_or_default() {
                        "Page.navigate" => {
                            played
                                .send(&[
                                    replay::answer(
                                        &cmd,
                                        json!({ "frameId": replay::FRAME, "loaderId": format!("l-{tag}") }),
                                    ),
                                    request_paused_event(
                                        &format!("p-{tag}"),
                                        &format!("n-{tag}"),
                                        request.url,
                                    ),
                                ])
                                .await;
                        }
                        "Fetch.continueRequest" => {
                            let hop = redirect_hop.unwrap_or_else(|| {
                                panic!("{tag}: refused case must never continueRequest")
                            });
                            played
                                .send(&[
                                    replay::answer(&cmd, json!({})),
                                    response_paused_event(
                                        &format!("p-{tag}-resp"),
                                        &format!("n-{tag}"),
                                        hop,
                                    ),
                                ])
                                .await;
                        }
                        "Fetch.continueResponse" => {
                            panic!("{tag}: refused redirect must never continueResponse");
                        }
                        method => {
                            played.send(&[replay::answer(&cmd, json!({}))]).await;
                            if method == "Fetch.failRequest" {
                                break;
                            }
                        }
                    }
                }
                played.hold().await;
            },
            async {
                let _ = tokio::join!(run_conn, reading);
            },
        );
        (res, sent_any_hop.load(Ordering::Acquire))
    }

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = crate::live_run::LiveRun::start(&env).await;
        let store_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let broken_proxy = open_test_proxy(
            &env,
            &live,
            env.home().to_path_buf(),
            &store_owner,
            None,
            json!({
                "proxy": { "server": "http://127.0.0.1:3128", "username": "bf-broken" },
                "politeness": { "delegation": false, "proxy": { "concurrency": 1 } },
            }),
        )
        .await;

        let run_case = async {
            let request = Request {
                url: "https://site.test/denied",
                method: None,
                headers: None,
                post_data: None,
                max_redirects: 5,
                option: "fetch.redirect.max",
                limits: Limits::default(),
                read: BodyRead::Whole,
                placeholders: None,
                observer: None,
            };
            let session = session_side();

            // 1. Denied NavigationGate permit -> 0 sends (`sent_any_hop == false`).
            let ((connection, conn_driver), played) = replay::connected();
            let driver = PageDriver::played(connection)
                .with_value(PageValue::gate_only(DenyGate), Clock::system());
            let held = hold_page(&PageId("page-deny-gate".to_owned()), &session);
            let sender = held.engine_requests().expect("engine requests");
            let (res, sent) = run_tracked_refusal(
                driver,
                async move {
                    let _ = conn_driver.run().await;
                },
                played,
                &sender,
                &request,
                "deny",
                None,
            )
            .await;
            assert_eq!(
                res.err().expect("denied permit must error").code(),
                SITE_PREFERENCES_REFUSED.name
            );
            assert!(!sent, "denied permit must record sent_any_hop = false");

            // 2. Broken proxy store -> 0 sends (`sent_any_hop == false`, `run_state_unavailable`).
            let ((connection, conn_driver), played) = replay::connected();
            let driver = PageDriver::played(connection).with_proxy(Arc::clone(&broken_proxy));
            let held = hold_page(&PageId("page-broken-proxy".to_owned()), &session);
            let sender = held.engine_requests().expect("engine requests");
            let (res, sent) = run_tracked_refusal(
                driver,
                async move {
                    let _ = conn_driver.run().await;
                },
                played,
                &sender,
                &request,
                "proxy",
                None,
            )
            .await;
            assert_eq!(
                res.err().expect("broken proxy store must error").code(),
                RUN_STATE_UNAVAILABLE.name
            );
            assert!(
                !sent,
                "proxy store failure must record sent_any_hop = false"
            );

            // 3. Permitted hop 1 returning 302 to `file:///etc/passwd` -> fails unsent with `egress_refused`.
            let ((connection, conn_driver), played) = replay::connected();
            let driver = PageDriver::played(connection);
            let held = hold_page(&PageId("page-scheme-redirect".to_owned()), &session);
            let sender = held.engine_requests().expect("engine requests");
            let file_redirect = ScriptedHop {
                url: "https://site.test/denied".to_owned(),
                status: 302,
                status_text: "Found",
                response_headers: vec![("Location", "file:///etc/passwd".to_owned())],
                extra_info: ExtraInfo::Absent,
            };
            let (res, sent) = run_tracked_refusal(
                driver,
                async move {
                    let _ = conn_driver.run().await;
                },
                played,
                &sender,
                &request,
                "file",
                Some(&file_redirect),
            )
            .await;
            assert_eq!(
                res.err().expect("file:// redirect must error").code(),
                EGRESS_REFUSED.name
            );
            assert!(sent, "hop 1 was sent before 302 file:// refusal");
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test"),
        }
        store_owner.stop().await;
        drop(live);
        engine.await;
    });
}

/// `EngineRequests::without_cache_and_capture()` strips `mode: "record"`
/// capture while preserving `mode: "replay"` restrictions so a
/// loopback-mapped verification GET that redirects to a non-loopback host
/// fails unsent with `response_not_recorded` instead of touching the live
/// network (#4914).
#[test]
fn send_tracking_preserves_replay_restrictions_on_redirect_hops() {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;

    use bytes::Bytes;
    use goodfetch_engine::dns::HostMapping;
    use goodfetch_engine::mask::Masks;
    use goodfetch_engine::response_cache::{
        CacheRequest, Caching, Capture, Capturing, ResponseHead, ResponseSource,
    };
    use goodfetch_engine::response_recording::Replayed;
    use goodfetch_protocol::run::RESPONSE_NOT_RECORDED;
    use goodfetch_sync::{AtomicBool, Ordering};
    use goodfetch_test_support::TestEnv;

    use super::send_tracking;

    #[derive(Debug)]
    struct NoopCapture;

    impl Capture for NoopCapture {
        fn capture(
            &self,
            _request: CacheRequest,
            _head: ResponseHead,
            _body: Bytes,
            _truncated: bool,
            _recorded_at: std::time::SystemTime,
        ) -> Capturing<'_> {
            Box::pin(async { 1_u64 })
        }

        fn mark_truncated(&self, _sequence: u64) {}
    }

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine) = crate::live_run::LiveRun::start(&env).await;
        let run_case = async {
            let resolve = Arc::new(
                HostMapping::default()
                    .with("live.test", vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]),
            );
            let replay_caching = Caching::of(
                ResponseSource::default()
                    .recording(Arc::new(Replayed::empty(Masks::new())))
                    .resolve(resolve),
                "test",
                live.run.identity.id().clone(),
                live.run.identity.clock(),
            );
            let record_caching = Caching::of(
                ResponseSource::default().capturing(Arc::new(NoopCapture)),
                "test",
                live.run.identity.id().clone(),
                live.run.identity.clock(),
            );

            // `mode: "record"` is detached so verification never double-records.
            let record_session = session_side().with_caching(record_caching);
            let record_held = hold_page(&PageId("page-rec".to_owned()), &record_session);
            let record_sender = record_held
                .engine_requests()
                .expect("engine requests")
                .without_cache_and_capture();
            assert!(
                record_sender.caching().is_none(),
                "mode: record capture must be detached on verification"
            );

            // `mode: "replay"` is retained so non-loopback redirect hops stay replay-restricted.
            let replay_session = session_side().with_caching(replay_caching);
            let replay_held = hold_page(&PageId("page-replay".to_owned()), &replay_session);
            let replay_sender = replay_held
                .engine_requests()
                .expect("engine requests")
                .without_cache_and_capture();
            assert!(!replay_sender.replays_url("http://live.test/doc"));
            assert!(replay_sender.replays_url("https://unrecorded.example/x"));

            // 1. Hop 1 loopback-mapped -> 302 to non-loopback unrecorded host -> fails unsent with `response_not_recorded`.
            let ((connection, conn_driver), mut played) = replay::connected();
            let driver = PageDriver::played(connection);
            let reading = driver.reading(None);
            let sent_any_hop = AtomicBool::new(false);
            let mut document_continued = false;
            let request = Request {
                url: "http://live.test/doc",
                method: None,
                headers: None,
                post_data: None,
                max_redirects: 5,
                option: "fetch.redirect.max",
                limits: Limits::default(),
                read: BodyRead::Whole,
                placeholders: None,
                observer: None,
            };
            let (res, (), ()) = tokio::join!(
                async {
                    let out = send_tracking(
                        &driver,
                        &mut document_continued,
                        &replay_sender,
                        &request,
                        &sent_any_hop,
                        Some(driver.default_navigation_deadline()),
                    )
                    .await;
                    drop(driver);
                    out
                },
                async {
                    loop {
                        let cmd = played.command().await;
                        match cmd["method"].as_str().unwrap_or_default() {
                            "Page.navigate" => {
                                played
                                    .send(&[
                                        replay::answer(
                                            &cmd,
                                            json!({ "frameId": replay::FRAME, "loaderId": "l-replay-hop" }),
                                        ),
                                        request_paused_event(
                                            "p-hop1",
                                            "n-replay-hop",
                                            "http://live.test/doc",
                                        ),
                                    ])
                                    .await;
                            }
                            "Fetch.continueRequest" => {
                                match cmd["params"]["requestId"].as_str() {
                                    Some("p-hop1") => {
                                        let hop1 = ScriptedHop {
                                            url: "http://live.test/doc".to_owned(),
                                            status: 302,
                                            status_text: "Found",
                                            response_headers: vec![(
                                                "Location",
                                                "https://unrecorded.example/x".to_owned(),
                                            )],
                                            extra_info: ExtraInfo::Absent,
                                        };
                                        played
                                            .send(&[
                                                replay::answer(&cmd, json!({})),
                                                response_paused_event(
                                                    "p-hop1-resp",
                                                    "n-replay-hop",
                                                    &hop1,
                                                ),
                                            ])
                                            .await;
                                    }
                                    Some("p-hop1-resp") => {
                                        played
                                            .send(&[
                                                replay::answer(&cmd, json!({})),
                                                request_paused_event(
                                                    "p-hop2",
                                                    "n-replay-hop",
                                                    "https://unrecorded.example/x",
                                                ),
                                            ])
                                            .await;
                                    }
                                    Some("p-hop2") => {
                                        panic!(
                                            "non-loopback redirect hop must never be continued live"
                                        );
                                    }
                                    other => {
                                        panic!("unexpected Fetch.continueRequest id: {other:?}")
                                    }
                                }
                            }
                            method => {
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                                if method == "Fetch.failRequest" {
                                    break;
                                }
                            }
                        }
                    }
                    played.hold().await;
                },
                async {
                    let _ = tokio::join!(
                        async move {
                            let _ = conn_driver.run().await;
                        },
                        reading
                    );
                },
            );
            assert_eq!(
                res.err()
                    .expect("unrecorded redirect hop must fail")
                    .code(),
                RESPONSE_NOT_RECORDED.name
            );
            assert!(
                sent_any_hop.load(Ordering::Acquire),
                "loopback hop 1 was sent before unrecorded hop 2 failed unsent"
            );

            // 2. Direct replay-restricted hop 1 fails unsent with `sent_any_hop == false`.
            let ((connection, conn_driver), mut played) = replay::connected();
            let driver = PageDriver::played(connection);
            let reading = driver.reading(None);
            let sent_any_hop = AtomicBool::new(false);
            let mut document_continued = false;
            let direct_req = Request {
                url: "https://unrecorded.example/x",
                ..request
            };
            let (res, (), ()) = tokio::join!(
                async {
                    let out = send_tracking(
                        &driver,
                        &mut document_continued,
                        &replay_sender,
                        &direct_req,
                        &sent_any_hop,
                        Some(driver.default_navigation_deadline()),
                    )
                    .await;
                    drop(driver);
                    out
                },
                async {
                    loop {
                        let cmd = played.command().await;
                        match cmd["method"].as_str().unwrap_or_default() {
                            "Page.navigate" => {
                                played
                                    .send(&[
                                        replay::answer(
                                            &cmd,
                                            json!({ "frameId": replay::FRAME, "loaderId": "l-direct-replay" }),
                                        ),
                                        request_paused_event(
                                            "p-direct",
                                            "n-direct-replay",
                                            "https://unrecorded.example/x",
                                        ),
                                    ])
                                    .await;
                            }
                            "Fetch.continueRequest" => {
                                panic!("replay-restricted hop 1 must never continueRequest");
                            }
                            method => {
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                                if method == "Fetch.failRequest" {
                                    break;
                                }
                            }
                        }
                    }
                    played.hold().await;
                },
                async {
                    let _ = tokio::join!(
                        async move {
                            let _ = conn_driver.run().await;
                        },
                        reading
                    );
                },
            );
            assert_eq!(
                res.err()
                    .expect("replay-restricted hop 1 must fail")
                    .code(),
                RESPONSE_NOT_RECORDED.name
            );
            assert!(
                !sent_any_hop.load(Ordering::Acquire),
                "replay-restricted hop 1 must keep sent_any_hop == false"
            );
        };

        tokio::select! {
            biased;
            () = run_case => {}
            () = &mut engine => panic!("engine ended before test"),
        }
        drop(live);
        engine.await;
    });
}
/// `Load::admit_hop` rechecks `LeaseCheck` after awaiting a site Permit
/// (both on hop 1 and on redirect hops) so an expired attempt never sends,
/// and `send_tracking` honors the passed remaining navigation `Deadline`
/// (#4914).
#[test]
fn send_tracking_rechecks_lease_mid_wait_and_honors_remaining_deadline() {
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_engine::CallError;
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::deadline::Deadline;
    use goodfetch_engine::lease::{LeaseCheck, LeaseEnded};
    use goodfetch_protocol::connection::{CancelledBy, ClosedValue, DEADLINE_EXCEEDED};
    use goodfetch_protocol::settings::TIMEOUT_NAVIGATION;
    use goodfetch_sync::{AtomicBool, AtomicUsize, Ordering};

    use super::send_tracking;
    use crate::page_value::{
        Admission, DocumentJudgment, DocumentResponse, Navigation, NavigationGate, PageValue,
        Permit, Sending,
    };

    #[derive(Debug)]
    struct ToggleLease(Arc<AtomicBool>);

    impl LeaseCheck for ToggleLease {
        fn check(&self) -> Result<(), LeaseEnded> {
            if self.0.load(Ordering::Acquire) {
                Ok(())
            } else {
                Err(LeaseEnded::Released)
            }
        }

        fn withheld(&self, _ended: LeaseEnded, _method: &str) -> CallError {
            crate::errors::cancelled(CancelledBy::Client, ClosedValue::Page)
        }
    }

    #[derive(Debug)]
    struct EndLeaseOnAdmit {
        held: Arc<AtomicBool>,
        fail_on_call: usize,
        calls: AtomicUsize,
    }

    impl NavigationGate for EndLeaseOnAdmit {
        fn admit<'a>(&'a self, _navigation: &'a Navigation) -> Admission<'a> {
            let n = self.calls.fetch_add(1, Ordering::AcqRel) + 1;
            let held = Arc::clone(&self.held);
            let fail_on = self.fail_on_call;
            Box::pin(async move {
                if n == fail_on {
                    held.store(false, Ordering::Release);
                }
                Ok(Permit::unlimited())
            })
        }

        fn sending<'a>(&'a self, _url: &'a str) -> Sending<'a> {
            Box::pin(async {})
        }

        fn judge_document<'a>(
            &'a self,
            _response: &'a DocumentResponse<'a>,
        ) -> DocumentJudgment<'a> {
            Box::pin(std::future::ready(Ok(())))
        }

        fn reads_document_body(&self) -> bool {
            false
        }
    }

    runtime().block_on(async {
        async fn run_lease_case(
            session: &crate::interception::SessionInterception,
            request: &Request<'_>,
            fail_on_call: usize,
            page_name: &str,
            redirect_hop1: bool,
        ) -> (Result<super::Fetched, CallError>, bool) {
            let held_flag = Arc::new(AtomicBool::new(true));
            let value = PageValue::new(
                EndLeaseOnAdmit {
                    held: Arc::clone(&held_flag),
                    fail_on_call,
                    calls: AtomicUsize::new(0),
                },
                ToggleLease(held_flag),
            );
            let ((connection, conn_driver), mut played) = replay::connected();
            let driver = PageDriver::played(connection).with_value(value, Clock::system());
            let held = hold_page(&PageId(page_name.to_owned()), session);
            let sender = held.engine_requests().expect("engine requests");
            let reading = driver.reading(None);
            let sent_any_hop = AtomicBool::new(false);
            let mut document_continued = false;
            let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();
            let (res, (), ()) = tokio::join!(
                async {
                    let out = send_tracking(
                        &driver,
                        &mut document_continued,
                        &sender,
                        request,
                        &sent_any_hop,
                        Some(driver.default_navigation_deadline()),
                    )
                    .await;
                    drop(driver);
                    let _ = done_tx.send(());
                    out
                },
                async {
                    loop {
                        let cmd = tokio::select! {
                            biased;
                            _ = &mut done_rx => break,
                            cmd = played.command() => cmd,
                        };
                        match cmd["method"].as_str().unwrap_or_default() {
                            "Page.navigate" => {
                                played
                                    .send(&[
                                        replay::answer(
                                            &cmd,
                                            json!({ "frameId": replay::FRAME, "loaderId": "l-lease" }),
                                        ),
                                        request_paused_event(
                                            "p-lease-1",
                                            "n-lease",
                                            "https://site.test/leased",
                                        ),
                                    ])
                                    .await;
                            }
                            "Fetch.continueRequest" => {
                                match (redirect_hop1, cmd["params"]["requestId"].as_str()) {
                                    (true, Some("p-lease-1")) => {
                                        let hop1 = ScriptedHop {
                                            url: "https://site.test/leased".to_owned(),
                                            status: 302,
                                            status_text: "Found",
                                            response_headers: vec![(
                                                "Location",
                                                "https://site.test/hop2".to_owned(),
                                            )],
                                            extra_info: ExtraInfo::Absent,
                                        };
                                        played
                                            .send(&[
                                                replay::answer(&cmd, json!({})),
                                                response_paused_event(
                                                    "p-lease-1r",
                                                    "n-lease",
                                                    &hop1,
                                                ),
                                            ])
                                            .await;
                                    }
                                    (true, Some("p-lease-1r")) => {
                                        played
                                            .send(&[
                                                replay::answer(&cmd, json!({})),
                                                request_paused_event(
                                                    "p-lease-2",
                                                    "n-lease",
                                                    "https://site.test/hop2",
                                                ),
                                            ])
                                            .await;
                                    }
                                    _ => {
                                        panic!(
                                            "expired lease must never continueRequest: {cmd}"
                                        );
                                    }
                                }
                            }
                            _ => {
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                            }
                        }
                    }
                    played.hold().await;
                },
                async {
                    let _ = tokio::join!(
                        async move {
                            let _ = conn_driver.run().await;
                        },
                        reading
                    );
                },
            );
            (res, sent_any_hop.load(Ordering::Acquire))
        }

        let session = session_side();
        let request = Request {
            url: "https://site.test/leased",
            method: None,
            headers: None,
            post_data: None,
            max_redirects: 5,
            option: "fetch.redirect.max",
            limits: Limits::default(),
            read: BodyRead::Whole,
            placeholders: None,
            observer: None,
        };

        // 1. Lease expires while awaiting hop 1 permit -> `call_cancelled`, 0 sends (`sent_any_hop == false`).
        let (res, sent) = run_lease_case(&session, &request, 1, "page-lease-hop1", false).await;
        assert_eq!(
            res.err().expect("expired lease must fail").code(),
            goodfetch_protocol::connection::CALL_CANCELLED.name
        );
        assert!(
            !sent,
            "mid-wait lease expiry on hop 1 must leave sent_any_hop == false"
        );

        // 2. Lease expires while awaiting redirect hop 2 permit -> hop 2 never continues.
        let (res, sent) = run_lease_case(&session, &request, 2, "page-lease-hop2", true).await;
        assert_eq!(
            res.err().expect("expired lease on hop 2 must fail").code(),
            goodfetch_protocol::connection::CALL_CANCELLED.name
        );
        assert!(sent);

        // 3. Exhausted remaining navigation deadline fails BEFORE sending (`sent_any_hop == false`).
        let ((connection, conn_driver), played) = replay::connected();
        let driver = PageDriver::played(connection);
        let held = hold_page(&PageId("page-expired-dl".to_owned()), &session);
        let sender = held.engine_requests().expect("engine requests");
        let reading = driver.reading(None);
        let sent_any_hop = AtomicBool::new(false);
        let mut document_continued = false;
        let short_deadline =
            Deadline::argument(&TIMEOUT_NAVIGATION, 50).expect("valid 50ms deadline");
        let (res, (), ()) = tokio::join!(
            async {
                let spent_driver = driver.having_spent(Duration::from_millis(50));
                let out = send_tracking(
                    &spent_driver,
                    &mut document_continued,
                    &sender,
                    &request,
                    &sent_any_hop,
                    Some(&short_deadline),
                )
                .await;
                drop(spent_driver);
                drop(driver);
                out
            },
            async {
                played.hold().await;
            },
            async {
                let _ = tokio::join!(
                    async move {
                        let _ = conn_driver.run().await;
                    },
                    reading
                );
            },
        );
        let err = res.err().expect("exhausted deadline must fail immediately");
        assert_eq!(err.code(), DEADLINE_EXCEEDED.name);
        assert!(
            !sent_any_hop.load(Ordering::Acquire),
            "exhausted deadline must fail before sending"
        );
        assert_eq!(
            err.details()
                .and_then(|d| d.get("limit"))
                .and_then(|l| l.get("value"))
                .and_then(Value::as_u64),
            Some(50)
        );

        // 4. Lease ends in the synchronous window between `admit_hop`'s final
        //    `check_lease` and `continue_request`: `NotTaken(Failure::Withheld)`
        //    must surface `call_cancelled` immediately instead of hanging until deadline.
        {
            #[derive(Debug)]
            struct CountdownLease {
            armed: Arc<AtomicBool>,
            remaining_after_admit: AtomicUsize,
        }

        impl LeaseCheck for CountdownLease {
            fn check(&self) -> Result<(), LeaseEnded> {
                if !self.armed.load(Ordering::Acquire) {
                    return Ok(());
                }
                if self
                    .remaining_after_admit
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                    .is_ok()
                {
                    Ok(())
                } else {
                    Err(LeaseEnded::Released)
                }
            }

            fn withheld(&self, _ended: LeaseEnded, _method: &str) -> CallError {
                crate::errors::cancelled(CancelledBy::Client, ClosedValue::Page)
            }
        }

        #[derive(Debug)]
        struct ArmCountdownOnAdmit(Arc<AtomicBool>);

        impl NavigationGate for ArmCountdownOnAdmit {
            fn admit<'a>(&'a self, _navigation: &'a Navigation) -> Admission<'a> {
                self.0.store(true, Ordering::Release);
                Box::pin(async { Ok(Permit::unlimited()) })
            }

            fn sending<'a>(&'a self, _url: &'a str) -> Sending<'a> {
                Box::pin(async {})
            }

            fn judge_document<'a>(
                &'a self,
                _response: &'a DocumentResponse<'a>,
            ) -> DocumentJudgment<'a> {
                Box::pin(std::future::ready(Ok(())))
            }

            fn reads_document_body(&self) -> bool {
                false
            }
        }

        // After `admit` arms the countdown, the 2 remaining `admit_hop` `check_lease`
        // calls pass; the next check inside `Fetch.continueRequest` withholds the
        // CDP command unsent (`NotTaken(Failure::Withheld)`).
        let armed = Arc::new(AtomicBool::new(false));
        let ((connection, conn_driver), mut played) = replay::connected();
        let driver = PageDriver::played(connection).with_value(
            PageValue::new(
                ArmCountdownOnAdmit(Arc::clone(&armed)),
                CountdownLease {
                    armed,
                    remaining_after_admit: AtomicUsize::new(2),
                },
            ),
            Clock::system(),
        );
        let held = hold_page(&PageId("page-withheld-continue".to_owned()), &session);
        let sender = held.engine_requests().expect("engine requests");
        let reading = driver.reading(None);
        let sent_any_hop = AtomicBool::new(false);
        let mut document_continued = false;
        let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();
        let (res, (), ()) = tokio::join!(
            async {
                let out = tokio::time::timeout(
                    Duration::from_secs(5),
                    send_tracking(
                        &driver,
                        &mut document_continued,
                        &sender,
                        &request,
                        &sent_any_hop,
                        Some(driver.default_navigation_deadline()),
                    ),
                )
                .await
                .expect("withheld continue_request must not hang until deadline");
                let _ = done_tx.send(());
                drop(driver);
                out
            },
            async {
                loop {
                    let cmd = tokio::select! {
                        biased;
                        _ = &mut done_rx => break,
                        cmd = played.command() => cmd,
                    };
                    match cmd["method"].as_str().unwrap_or_default() {
                        "Page.navigate" => {
                            played
                                .send(&[
                                    replay::answer(
                                        &cmd,
                                        json!({
                                            "frameId": replay::FRAME,
                                            "loaderId": "l-withheld",
                                        }),
                                    ),
                                    request_paused_event("p-withheld", "n-withheld", request.url),
                                ])
                                .await;
                        }
                        "Fetch.continueRequest" => {
                            panic!("withheld continue_request must never leave for CDP: {cmd}");
                        }
                        _ => {
                            played.send(&[replay::answer(&cmd, json!({}))]).await;
                        }
                    }
                }
                played.hold().await;
            },
            async {
                let _ = tokio::join!(
                    async move {
                        let _ = conn_driver.run().await;
                    },
                    reading
                );
            },
        );
        assert_eq!(
            res.err().expect("withheld continue_request must fail").code(),
            goodfetch_protocol::connection::CALL_CANCELLED.name
        );
            assert!(
                !sent_any_hop.load(Ordering::Acquire),
                "withheld continue_request must leave sent_any_hop == false"
            );
        }
    });
}
