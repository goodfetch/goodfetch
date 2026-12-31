//! Remote `BodyHandle` streaming via `page.body` (ADR 0024, #5224):
//! strict Connection-locality dispatch (`is_exposed()`), credit-paced streaming
//! under `timeout.wait`, single-hop `run_moved` redirects, incremental chunk
//! bounds with immediate `$/cancel`, final size and SHA-256 verification, and
//! `body_unavailable` normalization versus raw `body_not_found`.
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests set up local fixture files outside async workers"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration test harness outside the engine (ADR 0060)"
)]

use std::collections::VecDeque;
use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use data_encoding::{BASE64, HEXLOWER};
use goodfetch_collie_client::blocking;
use goodfetch_collie_client::transport::{Dial, Endpoint, ExposedDaemon, Link, Network};
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime, Error, ErrorCode};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{DaemonEndpoint, HelloParams, ProductVersion, Surface};
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream, Lines};
use tokio::sync::oneshot;

use crate::scripted_daemon::{daemon_hello, ws_scripted_daemon};

const RUN_ID: &str = "01ke6p4ym0j8x3v5wq2rtbn7hc";

type PeerLines = Lines<BufReader<tokio::io::ReadHalf<DuplexStream>>>;
type PeerWriter = tokio::io::WriteHalf<DuplexStream>;

enum DialStep {
    Accept(oneshot::Sender<(PeerLines, PeerWriter)>),
}

struct MultiDial {
    dials: Arc<AtomicUsize>,
    steps: Arc<Mutex<VecDeque<DialStep>>>,
}

impl MultiDial {
    fn network(steps: Vec<DialStep>) -> (Network, Arc<AtomicUsize>) {
        let dials = Arc::new(AtomicUsize::new(0));
        let dial = Self {
            dials: Arc::clone(&dials),
            steps: Arc::new(Mutex::new(VecDeque::from(steps))),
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
                    let (client_io, peer_io) = tokio::io::duplex(256 * 1024);
                    let (client_r, client_w) = tokio::io::split(client_io);
                    let (peer_r, peer_w) = tokio::io::split(peer_io);
                    let _ = tx.send((BufReader::new(peer_r).lines(), peer_w));
                    Ok(Link::new(client_r, client_w))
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

fn local_daemon_endpoint() -> Endpoint {
    Endpoint::Daemon(DaemonEndpoint::Tcp("127.0.0.1:9000".parse().unwrap()))
}

fn client_hello() -> HelloParams {
    HelloParams {
        needs: Some(Product::Collie),
        token: Some("secret-token".to_owned()),
        ..HelloParams::new(Surface::Rust, ProductVersion::parse("0.0.0").unwrap())
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    HEXLOWER.encode(&Sha256::digest(bytes))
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

fn hello_reply(id: &Value, instance: &str, timeouts: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocol_version": "0.1",
            "product": "collie",
            "product_version": "0.0.0",
            "engine_instance": instance,
            "timeouts": timeouts,
        },
    })
}

fn ok_reply(id: &Value, result: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_reply(id: &Value, rpc_code: i32, code: &str, message: &str, retryable: bool) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": rpc_code,
            "message": message,
            "data": {
                "code": code,
                "retryable": retryable,
            },
        },
    })
}

fn run_moved_reply(id: &Value, advertise_url: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32006,
            "message": "run moved to another member",
            "data": {
                "code": "run_moved",
                "retryable": true,
                "advertise_url": advertise_url,
            },
        },
    })
}

fn chunk_note(id: &Value, offset: u64, bytes: &[u8]) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "$/chunk",
        "params": {
            "id": id,
            "offset": offset,
            "data": BASE64.encode(bytes),
        },
    })
}

fn run_started_reply(id: &Value) -> Value {
    ok_reply(
        id,
        &json!({
            "run_id": RUN_ID,
            "lifecycle": "running",
            "needs": "collie",
            "started_as": "new",
        }),
    )
}

fn page_response_reply(id: &Value, url: &str, request_id: &str) -> Value {
    ok_reply(
        id,
        &json!({
            "url": url,
            "status": 200,
            "status_text": "OK",
            "headers": {},
            "request_id": request_id,
            "from_service_worker": false,
        }),
    )
}

fn run_report() -> Value {
    json!({
        "run_id": RUN_ID,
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
    })
}

fn timeout_limit(key: &str, value: &Value) -> Value {
    json!({
        "key": key,
        "value": value,
        "layer": "run",
        "origin": "argument",
    })
}

/// Waits for `$/credit` matching `id` and streams `bytes` in `chunk_size`-byte
/// chunks, returning once all chunks and the `PageBodyRead` reply are sent.
async fn stream_all_chunks(
    lines: &mut PeerLines,
    writer: &mut PeerWriter,
    id: &Value,
    bytes: &[u8],
    chunk_size: usize,
) {
    let mut credits = 0_u64;
    let mut offset = 0_usize;
    while offset < bytes.len() {
        while credits == 0 {
            let note = read_peer(lines).await.unwrap();
            assert_eq!(note["method"], "$/credit");
            assert_eq!(note["params"]["id"], *id);
            credits += note["params"]["credits"].as_u64().unwrap();
        }
        let end = (offset + chunk_size).min(bytes.len());
        send_peer(writer, &chunk_note(id, offset as u64, &bytes[offset..end])).await;
        credits -= 1;
        offset = end;
    }
    send_peer(writer, &ok_reply(id, &json!({ "size": bytes.len() }))).await;
}

/// Exposed Daemon connections MUST always stream via `page.body` under
/// `$/credit`, even when `handle.path` names an existing local file with
/// different content (zero local reads, zero `ENOENT` fallback). Verifies
/// multi-chunk streaming (> 16 chunks), `handle.encoding` in `text()`, UTF-8
/// BOM handling in `json()`, and async + blocking parity.
#[test]
fn exposed_daemon_streams_multi_chunk_body_ignoring_local_file_path_async_and_blocking() {
    // 日本語 in Shift_JIS for Response::text() encoding preservation.
    const SHIFT_JIS: [u8; 6] = [0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA];

    // 18 chunks (more than CHUNKS_AHEAD=16) so credit replenishment is exercised.
    let multi_chunk_body: Vec<u8> = (0_u8..18)
        .flat_map(|chunk| std::iter::repeat_n(b'a' + chunk, 64))
        .collect();
    let multi_digest = sha256_hex(&multi_chunk_body);
    let sjis_digest = sha256_hex(&SHIFT_JIS);

    // UTF-8 BOM + JSON for Response::json() BOM handling.
    let bom_json = [b"\xEF\xBB\xBF".as_slice(), "{\"ok\":\"café\"}".as_bytes()].concat();
    let bom_digest = sha256_hex(&bom_json);

    // Plant a decoy local file at the exact handle.path the remote engine reports.
    let temp = tempfile::tempdir().unwrap();
    let decoy_path = temp.path().join("decoy-local-file.bin");
    std::fs::write(&decoy_path, vec![b'X'; multi_chunk_body.len()]).unwrap();
    let decoy_path_str = decoy_path.to_string_lossy().into_owned();

    let (tx, rx) = oneshot::channel();
    let (network, _dials) = MultiDial::network(vec![DialStep::Accept(tx)]);
    let runtime = goodfetch_test_support::real_time_runtime();

    let peer_body = multi_chunk_body.clone();
    let peer_multi_digest = multi_digest.clone();
    let peer_sjis_digest = sjis_digest.clone();
    let peer_bom_digest = bom_digest.clone();
    let peer_bom_json = bom_json.clone();
    let peer_decoy = decoy_path_str.clone();

    let (async_bytes, async_text, async_json, blocking_bytes, page_body_calls) =
        runtime.block_on(async {
            let peer = async move {
                let (mut lines, mut writer) = rx.await.unwrap();
                let mut page_body_calls = 0_usize;
                while let Some(msg) = read_peer(&mut lines).await {
                    let method = msg["method"].as_str().unwrap_or_default();
                    let id = msg["id"].clone();
                    match method {
                        "hello" => {
                            send_peer(&mut writer, &hello_reply(&id, "eng-remote-1", &json!([])))
                                .await;
                        }
                        "run.start" => send_peer(&mut writer, &run_started_reply(&id)).await,
                        "run.new_page" => {
                            send_peer(
                                &mut writer,
                                &ok_reply(&id, &json!({"page_id": "p1", "session_id": "s1"})),
                            )
                            .await;
                        }
                        "page.request" => {
                            let url = msg["params"]["url"].as_str().unwrap();
                            let req_id = if url.ends_with("/multi") {
                                "req-multi"
                            } else if url.ends_with("/sjis") {
                                "req-sjis"
                            } else {
                                "req-bom"
                            };
                            send_peer(&mut writer, &page_response_reply(&id, url, req_id)).await;
                        }
                        "response.body" => {
                            let req_id = msg["params"]["request_id"].as_str().unwrap();
                            let handle = match req_id {
                                "req-multi" => json!({
                                    "run_id": RUN_ID,
                                    "body": peer_multi_digest,
                                    "path": peer_decoy,
                                    "size": peer_body.len(),
                                    "encoding": "UTF-8",
                                }),
                                "req-sjis" => json!({
                                    "run_id": RUN_ID,
                                    "body": peer_sjis_digest,
                                    "path": "/never/opened/on/client/sjis",
                                    "size": SHIFT_JIS.len(),
                                    "encoding": "Shift_JIS",
                                }),
                                _ => json!({
                                    "run_id": RUN_ID,
                                    "body": peer_bom_digest,
                                    "path": "/never/opened/on/client/bom",
                                    "size": peer_bom_json.len(),
                                    "encoding": "windows-1252",
                                }),
                            };
                            send_peer(&mut writer, &ok_reply(&id, &handle)).await;
                        }
                        "page.body" => {
                            page_body_calls += 1;
                            assert_eq!(msg["params"]["run_id"], RUN_ID);
                            let body_id = msg["params"]["body"].as_str().unwrap();
                            let bytes: &[u8] = if body_id == peer_multi_digest {
                                &peer_body
                            } else if body_id == peer_sjis_digest {
                                &SHIFT_JIS
                            } else {
                                &peer_bom_json
                            };
                            let chunk_size = if body_id == peer_multi_digest {
                                64
                            } else {
                                bytes.len()
                            };
                            stream_all_chunks(&mut lines, &mut writer, &id, bytes, chunk_size)
                                .await;
                        }
                        "$/credit" => {}
                        "page.close" => send_peer(&mut writer, &ok_reply(&id, &json!({}))).await,
                        "run.finish" => send_peer(&mut writer, &ok_reply(&id, &run_report())).await,
                        _ => {
                            if !id.is_null() {
                                send_peer(&mut writer, &ok_reply(&id, &json!({}))).await;
                            }
                        }
                    }
                }
                page_body_calls
            };

            let client = async {
                let one = NonZeroUsize::MIN;
                let owned = goodfetch_runtime::named(goodfetch_runtime::Threads {
                    workers: Some(one),
                    blocking: one,
                })
                .unwrap();
                let (connection, _) = ClientConnection::open(
                    ConnectionRuntime::owned(owned),
                    &network,
                    &exposed_endpoint(),
                    client_hello(),
                )
                .await
                .unwrap();
                let run = connection.start().await.unwrap();
                let page = run.new_page().await.unwrap();

                let resp_multi = page.request("https://shop.test/multi").await.unwrap();
                let async_bytes = resp_multi.body().await.unwrap();

                let resp_sjis = page.request("https://shop.test/sjis").await.unwrap();
                let async_text = resp_sjis.text().await.unwrap();

                let resp_bom = page.request("https://shop.test/bom").await.unwrap();
                let async_json: Value = resp_bom.json().await.unwrap();

                let blocking_resp = blocking::Response::from_async(resp_multi);
                let blocking_bytes =
                    tokio::task::spawn_blocking(move || blocking_resp.body().unwrap())
                        .await
                        .unwrap();

                page.close().await.unwrap();
                run.finish().await.unwrap();
                connection.close().await.unwrap();
                (async_bytes, async_text, async_json, blocking_bytes)
            };

            let ((async_bytes, async_text, async_json, blocking_bytes), page_body_calls) =
                tokio::join!(client, peer);
            (
                async_bytes,
                async_text,
                async_json,
                blocking_bytes,
                page_body_calls,
            )
        });

    assert_eq!(async_bytes, multi_chunk_body);
    assert_eq!(blocking_bytes, multi_chunk_body);
    assert_eq!(async_text, "日本語");
    assert_eq!(async_json, json!({ "ok": "café" }));
    assert_eq!(page_body_calls, 4);
}

/// Local Daemon Connections (`is_exposed() == false`) MUST read `handle.path`
/// directly on disk with ZERO `page.body` RPCs, and fail with
/// `body_unavailable` when the file is missing (never falling back to
/// `page.body`).
#[test]
fn local_daemon_reads_body_file_directly_with_zero_page_body_rpcs() {
    let temp = tempfile::tempdir().unwrap();
    let local_body = b"{\"local\":\"direct-read\"}";
    let local_path = temp.path().join("body.json");
    std::fs::write(&local_path, local_body).unwrap();
    let local_path_str = local_path.to_string_lossy().into_owned();
    let local_digest = sha256_hex(local_body);
    let missing_path_str = temp
        .path()
        .join("missing.bin")
        .to_string_lossy()
        .into_owned();

    let (tx, rx) = oneshot::channel();
    let (network, _dials) = MultiDial::network(vec![DialStep::Accept(tx)]);
    let runtime = goodfetch_test_support::real_time_runtime();

    let (bytes, parsed, blocking_bytes, missing_code, page_body_calls) = runtime.block_on(async {
        let peer = async move {
            let (mut lines, mut writer) = rx.await.unwrap();
            let mut page_body_calls = 0_usize;
            while let Some(msg) = read_peer(&mut lines).await {
                let method = msg["method"].as_str().unwrap_or_default();
                let id = msg["id"].clone();
                match method {
                    "hello" => {
                        send_peer(&mut writer, &hello_reply(&id, "eng-local-1", &json!([]))).await;
                    }
                    "run.start" => send_peer(&mut writer, &run_started_reply(&id)).await,
                    "run.new_page" => {
                        send_peer(
                            &mut writer,
                            &ok_reply(&id, &json!({"page_id": "p1", "session_id": "s1"})),
                        )
                        .await;
                    }
                    "page.request" => {
                        let url = msg["params"]["url"].as_str().unwrap();
                        let req_id = if url.ends_with("/missing") {
                            "req-missing"
                        } else {
                            "req-local"
                        };
                        send_peer(&mut writer, &page_response_reply(&id, url, req_id)).await;
                    }
                    "response.body" => {
                        let req_id = msg["params"]["request_id"].as_str().unwrap();
                        let handle = if req_id == "req-missing" {
                            json!({
                                "run_id": RUN_ID,
                                "body": sha256_hex(b"gone"),
                                "path": missing_path_str,
                                "size": 4,
                                "encoding": "UTF-8",
                            })
                        } else {
                            json!({
                                "run_id": RUN_ID,
                                "body": local_digest,
                                "path": local_path_str,
                                "size": local_body.len(),
                                "encoding": "UTF-8",
                            })
                        };
                        send_peer(&mut writer, &ok_reply(&id, &handle)).await;
                    }
                    "page.body" => {
                        page_body_calls += 1;
                        send_peer(
                            &mut writer,
                            &error_reply(
                                &id,
                                -32001,
                                "internal",
                                "local daemon connection must never call page.body",
                                false,
                            ),
                        )
                        .await;
                    }
                    "page.close" => send_peer(&mut writer, &ok_reply(&id, &json!({}))).await,
                    "run.finish" => send_peer(&mut writer, &ok_reply(&id, &run_report())).await,
                    _ => {
                        if !id.is_null() {
                            send_peer(&mut writer, &ok_reply(&id, &json!({}))).await;
                        }
                    }
                }
            }
            page_body_calls
        };

        let client = async {
            let one = NonZeroUsize::MIN;
            let owned = goodfetch_runtime::named(goodfetch_runtime::Threads {
                workers: Some(one),
                blocking: one,
            })
            .unwrap();
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::owned(owned),
                &network,
                &local_daemon_endpoint(),
                client_hello(),
            )
            .await
            .unwrap();
            let run = connection.start().await.unwrap();
            let page = run.new_page().await.unwrap();

            let resp = page.request("https://local.test/ok").await.unwrap();
            let bytes = resp.body().await.unwrap();
            let parsed: Value = resp.json().await.unwrap();
            let blocking_resp = blocking::Response::from_async(resp);
            let blocking_bytes = tokio::task::spawn_blocking(move || blocking_resp.body().unwrap())
                .await
                .unwrap();

            let missing_resp = page.request("https://local.test/missing").await.unwrap();
            let missing_err = missing_resp.body().await.unwrap_err();

            page.close().await.unwrap();
            run.finish().await.unwrap();
            connection.close().await.unwrap();
            (bytes, parsed, blocking_bytes, missing_err.code())
        };

        let ((bytes, parsed, blocking_bytes, missing_code), page_body_calls) =
            tokio::join!(client, peer);
        (bytes, parsed, blocking_bytes, missing_code, page_body_calls)
    });

    assert_eq!(bytes, local_body);
    assert_eq!(blocking_bytes, local_body);
    assert_eq!(parsed, json!({ "local": "direct-read" }));
    assert_eq!(missing_code, ErrorCode::BODY_UNAVAILABLE);
    assert_eq!(page_body_calls, 0);
}

/// Empty bodies (`size == 0`) stream cleanly with zero `$/chunk` notifications
/// and verify against the empty SHA-256 digest.
#[test]
fn exposed_daemon_empty_body_succeeds_without_chunks() {
    let empty_digest = sha256_hex(b"");
    let (tx, rx) = oneshot::channel();
    let (network, _dials) = MultiDial::network(vec![DialStep::Accept(tx)]);
    let runtime = goodfetch_test_support::real_time_runtime();

    let (bytes, text) = runtime.block_on(async {
        let peer = async move {
            let (mut lines, mut writer) = rx.await.unwrap();
            while let Some(msg) = read_peer(&mut lines).await {
                let method = msg["method"].as_str().unwrap_or_default();
                let id = msg["id"].clone();
                match method {
                    "hello" => {
                        send_peer(&mut writer, &hello_reply(&id, "eng-empty", &json!([]))).await;
                    }
                    "run.start" => send_peer(&mut writer, &run_started_reply(&id)).await,
                    "run.new_page" => {
                        send_peer(
                            &mut writer,
                            &ok_reply(&id, &json!({"page_id": "p1", "session_id": "s1"})),
                        )
                        .await;
                    }
                    "page.request" => {
                        send_peer(
                            &mut writer,
                            &page_response_reply(&id, "https://shop.test/empty", "req-empty"),
                        )
                        .await;
                    }
                    "response.body" => {
                        send_peer(
                            &mut writer,
                            &ok_reply(
                                &id,
                                &json!({
                                    "run_id": RUN_ID,
                                    "body": empty_digest,
                                    "path": "/remote/empty",
                                    "size": 0,
                                    "encoding": "UTF-8",
                                }),
                            ),
                        )
                        .await;
                    }
                    "page.body" => {
                        send_peer(&mut writer, &ok_reply(&id, &json!({ "size": 0 }))).await;
                    }
                    "page.close" => send_peer(&mut writer, &ok_reply(&id, &json!({}))).await,
                    "run.finish" => send_peer(&mut writer, &ok_reply(&id, &run_report())).await,
                    _ => {}
                }
            }
        };

        let client = async {
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &exposed_endpoint(),
                client_hello(),
            )
            .await
            .unwrap();
            let run = connection.start().await.unwrap();
            let page = run.new_page().await.unwrap();
            let resp = page.request("https://shop.test/empty").await.unwrap();
            let bytes = resp.body().await.unwrap();
            let text = resp.text().await.unwrap();
            page.close().await.unwrap();
            run.finish().await.unwrap();
            connection.close().await.unwrap();
            (bytes, text)
        };

        let (out, ()) = tokio::join!(client, peer);
        out
    });

    assert_eq!(bytes, b"");
    assert_eq!(text, "");
}

/// Remote `page.body` is bounded by `timeout.wait` from `hello.timeouts`
/// (timing out with `deadline_exceeded` and sending `$/cancel`), and honors
/// `timeout.wait: null` as unbounded.
#[test]
fn exposed_daemon_bounds_page_body_by_timeout_wait_and_honors_null_unbounded() {
    let runtime = goodfetch_test_support::real_time_runtime();
    let payload = b"unbounded-ok";
    let digest = sha256_hex(payload);

    // 1. Short `timeout.wait` (80 ms): hung `page.body` times out with `deadline_exceeded` + `$/cancel`.
    let (tx1, rx1) = oneshot::channel();
    let (net1, _) = MultiDial::network(vec![DialStep::Accept(tx1)]);
    let digest1 = digest.clone();
    let (timeout_err, saw_cancel) = runtime.block_on(async {
        let peer = async move {
            let (mut lines, mut writer) = rx1.await.unwrap();
            let mut saw_cancel = false;
            let mut body_id = Value::Null;
            while let Some(msg) = read_peer(&mut lines).await {
                let method = msg["method"].as_str().unwrap_or_default();
                let id = msg["id"].clone();
                match method {
                    "hello" => {
                        send_peer(
                            &mut writer,
                            &hello_reply(
                                &id,
                                "eng-timeout",
                                &json!([timeout_limit("timeout.wait", &json!(80))]),
                            ),
                        )
                        .await;
                    }
                    "run.start" => send_peer(&mut writer, &run_started_reply(&id)).await,
                    "run.new_page" => {
                        send_peer(
                            &mut writer,
                            &ok_reply(&id, &json!({"page_id": "p1", "session_id": "s1"})),
                        )
                        .await;
                    }
                    "page.request" => {
                        send_peer(
                            &mut writer,
                            &page_response_reply(&id, "https://shop.test/slow", "req-slow"),
                        )
                        .await;
                    }
                    "response.body" => {
                        send_peer(
                            &mut writer,
                            &ok_reply(
                                &id,
                                &json!({
                                    "run_id": RUN_ID,
                                    "body": digest1,
                                    "path": "/remote/slow",
                                    "size": payload.len(),
                                    "encoding": "UTF-8",
                                }),
                            ),
                        )
                        .await;
                    }
                    "page.body" => {
                        body_id = id;
                    }
                    "$/cancel" => {
                        if msg["params"]["id"] == body_id {
                            saw_cancel = true;
                        }
                    }
                    "page.close" => send_peer(&mut writer, &ok_reply(&id, &json!({}))).await,
                    "run.finish" => send_peer(&mut writer, &ok_reply(&id, &run_report())).await,
                    _ => {}
                }
            }
            saw_cancel
        };

        let client = async {
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &net1,
                &exposed_endpoint(),
                client_hello(),
            )
            .await
            .unwrap();
            let run = connection.start().await.unwrap();
            let page = run.new_page().await.unwrap();
            let resp = page.request("https://shop.test/slow").await.unwrap();
            let err = resp.body().await.unwrap_err();
            page.close().await.unwrap();
            run.finish().await.unwrap();
            connection.close().await.unwrap();
            err
        };

        tokio::join!(client, peer)
    });
    assert_eq!(timeout_err.code(), ErrorCode::DEADLINE_EXCEEDED);
    assert!(saw_cancel, "timed-out page.body must send $/cancel");

    // 2. `timeout.wait: null` (unbounded): delayed `page.body` succeeds.
    let (tx2, rx2) = oneshot::channel();
    let (net2, _) = MultiDial::network(vec![DialStep::Accept(tx2)]);
    let bytes = runtime.block_on(async {
        let body_requested = Arc::new(tokio::sync::Notify::new());
        let release_body = Arc::new(tokio::sync::Notify::new());
        let body_requested_peer = Arc::clone(&body_requested);
        let release_body_peer = Arc::clone(&release_body);
        let peer = async move {
            let (mut lines, mut writer) = rx2.await.unwrap();
            while let Some(msg) = read_peer(&mut lines).await {
                let method = msg["method"].as_str().unwrap_or_default();
                let id = msg["id"].clone();
                match method {
                    "hello" => {
                        send_peer(
                            &mut writer,
                            &hello_reply(
                                &id,
                                "eng-unbounded",
                                &json!([timeout_limit("timeout.wait", &json!(null))]),
                            ),
                        )
                        .await;
                    }
                    "run.start" => send_peer(&mut writer, &run_started_reply(&id)).await,
                    "run.new_page" => {
                        send_peer(
                            &mut writer,
                            &ok_reply(&id, &json!({"page_id": "p1", "session_id": "s1"})),
                        )
                        .await;
                    }
                    "page.request" => {
                        send_peer(
                            &mut writer,
                            &page_response_reply(&id, "https://shop.test/wait", "req-wait"),
                        )
                        .await;
                    }
                    "response.body" => {
                        send_peer(
                            &mut writer,
                            &ok_reply(
                                &id,
                                &json!({
                                    "run_id": RUN_ID,
                                    "body": digest,
                                    "path": "/remote/wait",
                                    "size": payload.len(),
                                    "encoding": "UTF-8",
                                }),
                            ),
                        )
                        .await;
                    }
                    "page.body" => {
                        body_requested_peer.notify_one();
                        release_body_peer.notified().await;
                        stream_all_chunks(&mut lines, &mut writer, &id, payload, payload.len())
                            .await;
                    }
                    "page.close" => send_peer(&mut writer, &ok_reply(&id, &json!({}))).await,
                    "run.finish" => send_peer(&mut writer, &ok_reply(&id, &run_report())).await,
                    _ => {}
                }
            }
        };

        let release = async move {
            body_requested.notified().await;
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            release_body.notify_one();
        };

        let client = async {
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &net2,
                &exposed_endpoint(),
                client_hello(),
            )
            .await
            .unwrap();
            let run = connection.start().await.unwrap();
            let page = run.new_page().await.unwrap();
            let resp = page.request("https://shop.test/wait").await.unwrap();
            let bytes = resp.body().await.unwrap();
            page.close().await.unwrap();
            run.finish().await.unwrap();
            connection.close().await.unwrap();
            bytes
        };

        let (bytes, (), ()) = tokio::join!(client, peer, release);
        bytes
    });
    assert_eq!(bytes, payload);
}

/// Remote `page.body` follows a single-hop `run_moved` redirect carrying
/// `advertise_url` before the first `$/chunk`, refuses a second hop (no extra
/// dial), refuses redirect after a chunk has already arrived, and normalizes
/// `body_not_found` returned by the redirected member.
#[test]
fn exposed_daemon_follows_single_hop_run_moved_before_first_chunk_and_rejects_after_or_second() {
    let payload = b"redirected-body-bytes";
    let digest = sha256_hex(payload);

    let (tx_a, rx_a) = oneshot::channel();
    let (tx_b1, rx_b1) = oneshot::channel();
    let (tx_b2, rx_b2) = oneshot::channel();
    let (tx_b3, rx_b3) = oneshot::channel();
    let (network, dials) = MultiDial::network(vec![
        DialStep::Accept(tx_a),
        DialStep::Accept(tx_b1),
        DialStep::Accept(tx_b2),
        DialStep::Accept(tx_b3),
    ]);
    let runtime = goodfetch_test_support::real_time_runtime();

    let (ok_bytes, second_hop_err, after_chunk_err, redirected_missing_err) =
        runtime.block_on(async {
            let digest_a = digest.clone();
            let peer_a = async move {
                let (mut lines, mut writer) = rx_a.await.unwrap();
                let mut body_calls = 0_usize;
                while let Some(msg) = read_peer(&mut lines).await {
                    let method = msg["method"].as_str().unwrap_or_default();
                    let id = msg["id"].clone();
                    match method {
                        "hello" => {
                            send_peer(&mut writer, &hello_reply(&id, "member-a", &json!([]))).await;
                        }
                        "run.start" => send_peer(&mut writer, &run_started_reply(&id)).await,
                        "run.new_page" => {
                            send_peer(
                                &mut writer,
                                &ok_reply(&id, &json!({"page_id": "p1", "session_id": "s1"})),
                            )
                            .await;
                        }
                        "page.request" => {
                            let url = msg["params"]["url"].as_str().unwrap();
                            send_peer(&mut writer, &page_response_reply(&id, url, "req-1")).await;
                        }
                        "response.body" => {
                            send_peer(
                                &mut writer,
                                &ok_reply(
                                    &id,
                                    &json!({
                                        "run_id": RUN_ID,
                                        "body": digest_a,
                                        "path": "/remote/body",
                                        "size": payload.len(),
                                        "encoding": "UTF-8",
                                    }),
                                ),
                            )
                            .await;
                        }
                        "page.body" => {
                            body_calls += 1;
                            match body_calls {
                                1 => {
                                    send_peer(
                                        &mut writer,
                                        &run_moved_reply(&id, "ws://127.0.0.1:9001"),
                                    )
                                    .await;
                                }
                                2 => {
                                    send_peer(
                                        &mut writer,
                                        &run_moved_reply(&id, "ws://127.0.0.1:9002"),
                                    )
                                    .await;
                                }
                                3 => {
                                    // Send one valid chunk BEFORE `run_moved` so redirect MUST be refused.
                                    let note = read_peer(&mut lines).await.unwrap();
                                    assert_eq!(note["method"], "$/credit");
                                    send_peer(&mut writer, &chunk_note(&id, 0, &payload[..5]))
                                        .await;
                                    send_peer(
                                        &mut writer,
                                        &run_moved_reply(&id, "ws://127.0.0.1:9003"),
                                    )
                                    .await;
                                }
                                _ => {
                                    send_peer(
                                        &mut writer,
                                        &run_moved_reply(&id, "ws://127.0.0.1:9004"),
                                    )
                                    .await;
                                }
                            }
                        }
                        "page.close" => send_peer(&mut writer, &ok_reply(&id, &json!({}))).await,
                        "run.finish" => send_peer(&mut writer, &ok_reply(&id, &run_report())).await,
                        _ => {}
                    }
                }
            };

            let peer_b1 = async move {
                let (mut lines, mut writer) = rx_b1.await.unwrap();
                while let Some(msg) = read_peer(&mut lines).await {
                    let method = msg["method"].as_str().unwrap_or_default();
                    let id = msg["id"].clone();
                    match method {
                        "hello" => {
                            send_peer(&mut writer, &hello_reply(&id, "member-b1", &json!([])))
                                .await;
                        }
                        "page.body" => {
                            stream_all_chunks(&mut lines, &mut writer, &id, payload, 7).await;
                        }
                        _ => {}
                    }
                }
            };

            let peer_b2 = async move {
                let (mut lines, mut writer) = rx_b2.await.unwrap();
                while let Some(msg) = read_peer(&mut lines).await {
                    let method = msg["method"].as_str().unwrap_or_default();
                    let id = msg["id"].clone();
                    match method {
                        "hello" => {
                            send_peer(&mut writer, &hello_reply(&id, "member-b2", &json!([])))
                                .await;
                        }
                        "page.body" => {
                            send_peer(&mut writer, &run_moved_reply(&id, "ws://127.0.0.1:9099"))
                                .await;
                        }
                        _ => {}
                    }
                }
            };

            let peer_b3 = async move {
                let (mut lines, mut writer) = rx_b3.await.unwrap();
                while let Some(msg) = read_peer(&mut lines).await {
                    let method = msg["method"].as_str().unwrap_or_default();
                    let id = msg["id"].clone();
                    match method {
                        "hello" => {
                            send_peer(&mut writer, &hello_reply(&id, "member-b3", &json!([])))
                                .await;
                        }
                        "page.body" => {
                            send_peer(
                                &mut writer,
                                &error_reply(
                                    &id,
                                    -32001,
                                    "body_not_found",
                                    "redirected member evicted body",
                                    false,
                                ),
                            )
                            .await;
                        }
                        _ => {}
                    }
                }
            };

            let client = async {
                let (connection, _) = ClientConnection::open(
                    ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                    &network,
                    &exposed_endpoint(),
                    client_hello(),
                )
                .await
                .unwrap();
                let run = connection.start().await.unwrap();
                let page = run.new_page().await.unwrap();
                let resp = page.request("https://shop.test/moved").await.unwrap();

                let ok_bytes = resp.body().await.unwrap();
                let second_hop_err = resp.body().await.unwrap_err();
                let after_chunk_err = resp.body().await.unwrap_err();
                let redirected_missing_err = resp.body().await.unwrap_err();

                page.close().await.unwrap();
                run.finish().await.unwrap();
                connection.close().await.unwrap();
                (
                    ok_bytes,
                    second_hop_err,
                    after_chunk_err,
                    redirected_missing_err,
                )
            };

            let (out, (), (), (), ()) = tokio::join!(client, peer_a, peer_b1, peer_b2, peer_b3);
            out
        });

    assert_eq!(ok_bytes, payload);
    assert_eq!(second_hop_err.code(), ErrorCode::RUN_MOVED);
    assert_eq!(after_chunk_err.code(), ErrorCode::RUN_MOVED);
    assert_eq!(redirected_missing_err.code(), ErrorCode::BODY_UNAVAILABLE);
    assert!(
        redirected_missing_err
            .message()
            .contains("redirected member evicted body")
    );
    let source = std::error::Error::source(&redirected_missing_err)
        .unwrap()
        .downcast_ref::<Error>()
        .unwrap();
    assert_eq!(source.code(), ErrorCode::BODY_NOT_FOUND);
    // 1 initial dial + 3 single-hop redirects (b1, b2, b3); neither 2nd hop nor post-chunk dialed.
    assert_eq!(dials.load(Ordering::Acquire), 4);
}

#[derive(Clone, Copy)]
enum ChunkFault {
    OffsetMismatch,
    OverflowPastSize,
    InvalidBase64,
    InvalidChunkShape,
}

/// Every invalid `$/chunk` (offset gap, overflow past `handle.size`, invalid
/// Base64, or invalid JSON shape) immediately sends `$/cancel` and fails with
/// `body_unavailable` without waiting for a reply or buffering past `handle.size`.
#[rstest]
#[case::offset_mismatch(ChunkFault::OffsetMismatch, false)]
#[case::overflow_past_size(ChunkFault::OverflowPastSize, false)]
#[case::invalid_base64(ChunkFault::InvalidBase64, true)]
#[case::invalid_chunk_shape(ChunkFault::InvalidChunkShape, true)]
fn exposed_daemon_cancels_immediately_on_invalid_chunk(
    #[case] fault: ChunkFault,
    #[case] expects_source: bool,
) {
    let payload = b"0123456789";
    let digest = sha256_hex(payload);
    let (tx, rx) = oneshot::channel();
    let (network, _) = MultiDial::network(vec![DialStep::Accept(tx)]);
    let runtime = goodfetch_test_support::real_time_runtime();

    let (err, saw_cancel) = runtime.block_on(async {
        let peer = async move {
            let (mut lines, mut writer) = rx.await.unwrap();
            let mut saw_cancel = false;
            let mut body_id = Value::Null;
            while let Some(msg) = read_peer(&mut lines).await {
                let method = msg["method"].as_str().unwrap_or_default();
                let id = msg["id"].clone();
                match method {
                    "hello" => {
                        send_peer(&mut writer, &hello_reply(&id, "eng-fault", &json!([]))).await;
                    }
                    "run.start" => send_peer(&mut writer, &run_started_reply(&id)).await,
                    "run.new_page" => {
                        send_peer(
                            &mut writer,
                            &ok_reply(&id, &json!({"page_id": "p1", "session_id": "s1"})),
                        )
                        .await;
                    }
                    "page.request" => {
                        send_peer(
                            &mut writer,
                            &page_response_reply(&id, "https://shop.test/fault", "req-fault"),
                        )
                        .await;
                    }
                    "response.body" => {
                        send_peer(
                            &mut writer,
                            &ok_reply(
                                &id,
                                &json!({
                                    "run_id": RUN_ID,
                                    "body": digest,
                                    "path": "/remote/fault",
                                    "size": payload.len(),
                                    "encoding": "UTF-8",
                                }),
                            ),
                        )
                        .await;
                    }
                    "page.body" => {
                        body_id = id.clone();
                        let note = read_peer(&mut lines).await.unwrap();
                        assert_eq!(note["method"], "$/credit");
                        match fault {
                            ChunkFault::OffsetMismatch => {
                                send_peer(&mut writer, &chunk_note(&id, 3, b"abc")).await;
                            }
                            ChunkFault::OverflowPastSize => {
                                send_peer(&mut writer, &chunk_note(&id, 0, b"012345")).await;
                                send_peer(&mut writer, &chunk_note(&id, 6, b"6789EXTRA")).await;
                            }
                            ChunkFault::InvalidBase64 => {
                                send_peer(
                                    &mut writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "method": "$/chunk",
                                        "params": {
                                            "id": id,
                                            "offset": 0,
                                            "data": "!!!not-valid-base64!!!",
                                        },
                                    }),
                                )
                                .await;
                            }
                            ChunkFault::InvalidChunkShape => {
                                send_peer(
                                    &mut writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "method": "$/chunk",
                                        "params": {
                                            "id": id,
                                            "offset": "not-a-u64",
                                            "data": 123,
                                        },
                                    }),
                                )
                                .await;
                            }
                        }
                    }
                    "$/cancel" => {
                        if msg["params"]["id"] == body_id {
                            saw_cancel = true;
                        }
                    }
                    "page.close" => send_peer(&mut writer, &ok_reply(&id, &json!({}))).await,
                    "run.finish" => send_peer(&mut writer, &ok_reply(&id, &run_report())).await,
                    _ => {}
                }
            }
            saw_cancel
        };

        let client = async {
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &exposed_endpoint(),
                client_hello(),
            )
            .await
            .unwrap();
            let run = connection.start().await.unwrap();
            let page = run.new_page().await.unwrap();
            let resp = page.request("https://shop.test/fault").await.unwrap();
            let err = resp.body().await.unwrap_err();
            page.close().await.unwrap();
            run.finish().await.unwrap();
            connection.close().await.unwrap();
            err
        };

        tokio::join!(client, peer)
    });

    assert_eq!(err.code(), ErrorCode::BODY_UNAVAILABLE);
    assert_eq!(std::error::Error::source(&err).is_some(), expects_source);
    assert!(
        saw_cancel,
        "chunk violation must send $/cancel immediately without waiting for reply"
    );
}

#[derive(Clone, Copy)]
enum CompletionFault {
    TruncatedStream,
    ReplySizeDisagreement,
    Sha256Mismatch,
    InvalidReplyShape,
}

/// Stream completion verifies `received.len() == handle.size`,
/// `PageBodyRead.size == handle.size`, and `sha256(received) == handle.body`,
/// failing with `body_unavailable` on any discrepancy.
#[rstest]
#[case::truncated(CompletionFault::TruncatedStream, false)]
#[case::reply_size_disagreement(CompletionFault::ReplySizeDisagreement, false)]
#[case::sha256_mismatch(CompletionFault::Sha256Mismatch, false)]
#[case::invalid_reply_shape(CompletionFault::InvalidReplyShape, true)]
fn exposed_daemon_rejects_truncation_size_or_digest_mismatch(
    #[case] fault: CompletionFault,
    #[case] expects_source: bool,
) {
    let expected = b"abcdefghij";
    let digest = sha256_hex(expected);
    let (tx, rx) = oneshot::channel();
    let (network, _) = MultiDial::network(vec![DialStep::Accept(tx)]);
    let runtime = goodfetch_test_support::real_time_runtime();

    let err = runtime.block_on(async {
        let peer = async move {
            let (mut lines, mut writer) = rx.await.unwrap();
            while let Some(msg) = read_peer(&mut lines).await {
                let method = msg["method"].as_str().unwrap_or_default();
                let id = msg["id"].clone();
                match method {
                    "hello" => {
                        send_peer(&mut writer, &hello_reply(&id, "eng-verify", &json!([]))).await;
                    }
                    "run.start" => send_peer(&mut writer, &run_started_reply(&id)).await,
                    "run.new_page" => {
                        send_peer(
                            &mut writer,
                            &ok_reply(&id, &json!({"page_id": "p1", "session_id": "s1"})),
                        )
                        .await;
                    }
                    "page.request" => {
                        send_peer(
                            &mut writer,
                            &page_response_reply(&id, "https://shop.test/verify", "req-verify"),
                        )
                        .await;
                    }
                    "response.body" => {
                        send_peer(
                            &mut writer,
                            &ok_reply(
                                &id,
                                &json!({
                                    "run_id": RUN_ID,
                                    "body": digest,
                                    "path": "/remote/verify",
                                    "size": expected.len(),
                                    "encoding": "UTF-8",
                                }),
                            ),
                        )
                        .await;
                    }
                    "page.body" => {
                        let note = read_peer(&mut lines).await.unwrap();
                        assert_eq!(note["method"], "$/credit");
                        match fault {
                            CompletionFault::TruncatedStream => {
                                send_peer(&mut writer, &chunk_note(&id, 0, &expected[..4])).await;
                                send_peer(
                                    &mut writer,
                                    &ok_reply(&id, &json!({ "size": expected.len() })),
                                )
                                .await;
                            }
                            CompletionFault::ReplySizeDisagreement => {
                                send_peer(&mut writer, &chunk_note(&id, 0, expected)).await;
                                send_peer(&mut writer, &ok_reply(&id, &json!({ "size": 9 }))).await;
                            }
                            CompletionFault::Sha256Mismatch => {
                                send_peer(&mut writer, &chunk_note(&id, 0, b"ZZZZZZZZZZ")).await;
                                send_peer(
                                    &mut writer,
                                    &ok_reply(&id, &json!({ "size": expected.len() })),
                                )
                                .await;
                            }
                            CompletionFault::InvalidReplyShape => {
                                send_peer(&mut writer, &chunk_note(&id, 0, expected)).await;
                                send_peer(&mut writer, &ok_reply(&id, &json!({ "wrong": true })))
                                    .await;
                            }
                        }
                    }
                    "page.close" => send_peer(&mut writer, &ok_reply(&id, &json!({}))).await,
                    "run.finish" => send_peer(&mut writer, &ok_reply(&id, &run_report())).await,
                    _ => {}
                }
            }
        };

        let client = async {
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &exposed_endpoint(),
                client_hello(),
            )
            .await
            .unwrap();
            let run = connection.start().await.unwrap();
            let page = run.new_page().await.unwrap();
            let resp = page.request("https://shop.test/verify").await.unwrap();
            let err = resp.body().await.unwrap_err();
            page.close().await.unwrap();
            run.finish().await.unwrap();
            connection.close().await.unwrap();
            err
        };

        let (err, ()) = tokio::join!(client, peer);
        err
    });

    assert_eq!(err.code(), ErrorCode::BODY_UNAVAILABLE);
    assert_eq!(std::error::Error::source(&err).is_some(), expects_source);
}

/// `Response::body()`, `text()`, `json()`, and `blocking::Response::body()`
/// normalize `page.body`'s `body_not_found` into `body_unavailable` (preserving
/// message and attaching the original `body_not_found` as `source()`), while
/// `connection.raw_call("page.body")` preserves `body_not_found` unchanged.
#[test]
fn exposed_daemon_normalizes_body_not_found_while_raw_call_preserves_it() {
    let missing_digest = sha256_hex(b"evicted");
    let (tx, rx) = oneshot::channel();
    let (network, _) = MultiDial::network(vec![DialStep::Accept(tx)]);
    let runtime = goodfetch_test_support::real_time_runtime();

    let (body_err, text_err, json_err, blocking_err, raw_err) = runtime.block_on(async {
        let peer_digest = missing_digest.clone();
        let peer = async move {
            let (mut lines, mut writer) = rx.await.unwrap();
            while let Some(msg) = read_peer(&mut lines).await {
                let method = msg["method"].as_str().unwrap_or_default();
                let id = msg["id"].clone();
                match method {
                    "hello" => {
                        send_peer(&mut writer, &hello_reply(&id, "eng-missing", &json!([]))).await;
                    }
                    "run.start" => send_peer(&mut writer, &run_started_reply(&id)).await,
                    "run.new_page" => {
                        send_peer(
                            &mut writer,
                            &ok_reply(&id, &json!({"page_id": "p1", "session_id": "s1"})),
                        )
                        .await;
                    }
                    "page.request" => {
                        send_peer(
                            &mut writer,
                            &page_response_reply(&id, "https://shop.test/gone", "req-gone"),
                        )
                        .await;
                    }
                    "response.body" => {
                        send_peer(
                            &mut writer,
                            &ok_reply(
                                &id,
                                &json!({
                                    "run_id": RUN_ID,
                                    "body": peer_digest,
                                    "path": "/remote/gone",
                                    "size": 7,
                                    "encoding": "UTF-8",
                                }),
                            ),
                        )
                        .await;
                    }
                    "page.body" => {
                        send_peer(
                            &mut writer,
                            &error_reply(
                                &id,
                                -32001,
                                "body_not_found",
                                "body evicted from remote run folder",
                                false,
                            ),
                        )
                        .await;
                    }
                    "page.close" => send_peer(&mut writer, &ok_reply(&id, &json!({}))).await,
                    "run.finish" => send_peer(&mut writer, &ok_reply(&id, &run_report())).await,
                    _ => {}
                }
            }
        };

        let client = async {
            let one = NonZeroUsize::MIN;
            let owned = goodfetch_runtime::named(goodfetch_runtime::Threads {
                workers: Some(one),
                blocking: one,
            })
            .unwrap();
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::owned(owned),
                &network,
                &exposed_endpoint(),
                client_hello(),
            )
            .await
            .unwrap();
            let run = connection.start().await.unwrap();
            let page = run.new_page().await.unwrap();
            let resp = page.request("https://shop.test/gone").await.unwrap();

            let body_err = resp.body().await.unwrap_err();
            let text_err = resp.text().await.unwrap_err();
            let json_err = resp.json::<Value>().await.unwrap_err();
            let blocking_resp = blocking::Response::from_async(resp);
            let blocking_err =
                tokio::task::spawn_blocking(move || blocking_resp.body().unwrap_err())
                    .await
                    .unwrap();

            let raw_err = connection
                .raw_call("page.body")
                .params(json!({ "run_id": RUN_ID, "body": missing_digest }))
                .await
                .unwrap_err();

            page.close().await.unwrap();
            run.finish().await.unwrap();
            connection.close().await.unwrap();
            (body_err, text_err, json_err, blocking_err, raw_err)
        };

        let (out, ()) = tokio::join!(client, peer);
        out
    });

    for err in [&body_err, &text_err, &json_err, &blocking_err] {
        assert_eq!(err.code(), ErrorCode::BODY_UNAVAILABLE);
        assert!(
            err.message()
                .contains("body evicted from remote run folder")
        );
        let cause = std::error::Error::source(err)
            .expect("normalized body_unavailable must retain original cause")
            .downcast_ref::<Error>()
            .expect("cause is original Error");
        assert_eq!(cause.code(), ErrorCode::BODY_NOT_FOUND);
    }
    assert_eq!(raw_err.code(), ErrorCode::BODY_NOT_FOUND);
    assert!(
        raw_err
            .message()
            .contains("body evicted from remote run folder")
    );
}

/// Real WebSocket Exposed Daemon end-to-end test using `ws_scripted_daemon`
/// over `Network::Os`, verifying the full wire exchange (`response.body` ->
/// `page.body` -> `$/credit` -> `$/chunk` -> `PageBodyRead`).
#[test]
fn real_ws_scripted_exposed_daemon_streams_body_end_to_end() {
    let env = TestEnv::new();
    let runtime = goodfetch_test_support::real_time_runtime();
    let hello = daemon_hello();
    let payload = b"hello over real websocket";
    let digest = sha256_hex(payload);

    let script = json!({
        "description": "Exposed Daemon over real WebSocket streams page.body under $/credit",
        "steps": [
            { "expect": { "method": "hello", "params": serde_json::to_value(&hello).unwrap() } },
            {
                "reply": {
                    "result": {
                        "protocol_version": "0.1",
                        "product": "collie",
                        "product_version": "0.0.0",
                        "engine_instance": "ws-exposed-body",
                    }
                }
            },
            { "expect": { "method": "run.start", "params": {} } },
            {
                "reply": {
                    "result": {
                        "run_id": RUN_ID,
                        "lifecycle": "running",
                        "needs": "collie",
                        "started_as": "new",
                    }
                }
            },
            { "expect": { "method": "run.new_page", "params": { "run_id": RUN_ID } } },
            { "reply": { "result": { "page_id": "p1", "session_id": "s1" } } },
            {
                "expect": {
                    "method": "page.request",
                    "params": { "page_id": "p1", "url": "https://ws.test/doc" }
                }
            },
            {
                "reply": {
                    "result": {
                        "url": "https://ws.test/doc",
                        "status": 200,
                        "status_text": "OK",
                        "headers": {},
                        "request_id": "req-ws",
                        "from_service_worker": false,
                    }
                }
            },
            {
                "expect": {
                    "method": "response.body",
                    "params": { "page_id": "p1", "request_id": "req-ws" }
                }
            },
            {
                "reply": {
                    "result": {
                        "run_id": RUN_ID,
                        "body": digest,
                        "path": "/never/opened/on/ws-client",
                        "size": payload.len(),
                        "encoding": "UTF-8",
                    }
                }
            },
            {
                "expect": {
                    "method": "page.body",
                    "params": { "run_id": RUN_ID, "body": digest }
                }
            },
            { "expect": { "method": "$/credit", "params": { "id": 6, "credits": 16 } } },
            {
                "send": {
                    "notification": {
                        "method": "$/chunk",
                        "params": {
                            "id": 6,
                            "offset": 0,
                            "data": BASE64.encode(&payload[..11]),
                        }
                    }
                }
            },
            { "expect": { "method": "$/credit", "params": { "id": 6, "credits": 1 } } },
            {
                "send": {
                    "notification": {
                        "method": "$/chunk",
                        "params": {
                            "id": 6,
                            "offset": 11,
                            "data": BASE64.encode(&payload[11..]),
                        }
                    }
                }
            },
            { "expect": { "method": "$/credit", "params": { "id": 6, "credits": 1 } } },
            { "reply": { "result": { "size": payload.len() } } },
            { "expect": { "method": "page.close", "params": { "page_id": "p1" } } },
            { "reply": { "result": {} } },
            { "expect": { "method": "run.finish", "params": { "run_id": RUN_ID } } },
            { "reply": { "result": run_report() } },
        ]
    });

    let (process, endpoint, _ws_url) = ws_scripted_daemon(&env, "exposed-body.json", &script);
    let text = runtime.block_on(async {
        let (connection, _) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &Network::Os,
            &endpoint,
            hello,
        )
        .await
        .unwrap();
        let run = connection.start().await.unwrap();
        let page = run.new_page().await.unwrap();
        let resp = page.request("https://ws.test/doc").await.unwrap();
        let text = resp.text().await.unwrap();
        page.close().await.unwrap();
        run.finish().await.unwrap();
        connection.close().await.unwrap();
        text
    });

    assert_eq!(text, "hello over real websocket");
    let status = process.child().wait().unwrap();
    assert!(status.success(), "ws scripted daemon exited with {status}");
}
