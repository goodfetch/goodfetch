//! `Response::text()`, `Response::body()`, `Response::encoding()` and
//! `Response::json()` over the JSON-RPC seam (ADR 0119): `text()` performs a
//! single `response.body` RPC and decodes directly with `BodyHandle.encoding`,
//! `encoding()` returns `PageResponse.encoding` synchronously, and `json()`
//! always decodes as UTF-8 ignoring a leading BOM.
//! Covers: `story:11-85`

use std::path::{Path, PathBuf};

use goodfetch_collie_client::transport::Endpoint;
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime, ErrorCode};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;

use crate::connection::{hello, reply, said, scripted};

const RUN_ID: &str = "01ke6p4ym0j8x3v5wq2rtbn7hc";
const BODY_DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[expect(
    clippy::disallowed_methods,
    reason = "writes fixture body bytes to a tempdir before running the async client"
)]
fn write_body_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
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
            "model": {"calls": 0, "tokens": 0, "input_tokens": 0, "cache_read_tokens": 0, "cache_write_tokens": 0, "output_tokens": 0, "reasoning_tokens": 0, "price": null},
            "browser_time": 0,
            "proxy_bytes": 0,
            "requests": 0,
        },
    })
}

/// `Response::text()` executes one `response.body` RPC and decodes directly
/// with `BodyHandle.encoding`, even when `PageResponse.encoding` and the
/// response's `Content-Type` header disagree; `Response::encoding()` keeps
/// returning `PageResponse.encoding` synchronously.
#[test]
fn response_text_uses_body_handle_encoding_in_one_response_body_rpc() {
    // 日本語 in Shift_JIS.
    const SHIFT_JIS: [u8; 6] = [0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA];

    let temp = tempfile::tempdir().unwrap();
    let body_path = write_body_file(temp.path(), "shift-jis.body", &SHIFT_JIS);
    let body_path_str = body_path.to_string_lossy().into_owned();
    let (network, incoming) = scripted();
    let runtime = goodfetch_test_support::runtime();

    let (sync_encoding, decoded_text, body_calls) = runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let mut body_calls = Vec::new();
            while let Some(line) = lines.next_line().await.unwrap() {
                let message: Value = serde_json::from_str(&line).unwrap();
                let method = message["method"].as_str().unwrap_or_default();
                let result = match method {
                    "hello" => said(),
                    "run.start" => json!({
                        "run_id": RUN_ID,
                        "lifecycle": "running",
                        "needs": "collie",
                        "started_as": "new",
                    }),
                    "run.new_page" => json!({"page_id": "page-1", "session_id": "session-1"}),
                    "page.goto" => json!({
                        "response": {
                            "url": "https://shop.test/doc",
                            "status": 200,
                            "status_text": "OK",
                            "headers": {"content-type": "text/plain; charset=windows-1252"},
                            "encoding": "UTF-8",
                            "request_id": "req-1",
                            "from_service_worker": false,
                        }
                    }),
                    "response.body" => {
                        body_calls.push(message["params"].clone());
                        json!({
                            "run_id": RUN_ID,
                            "body": BODY_DIGEST,
                            "path": body_path_str,
                            "size": SHIFT_JIS.len(),
                            "encoding": "Shift_JIS",
                        })
                    }
                    "run.finish" => run_report(),
                    _ => json!({}),
                };
                if message.get("id").is_some() {
                    let _unread = writer.write_all(&reply(&line, &result)).await;
                }
            }
            writer.shutdown().await.unwrap();
            body_calls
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

            let response = page
                .goto("https://shop.test/doc")
                .await
                .unwrap()
                .expect("a document response");
            let sync_encoding = response.encoding().map(str::to_owned);
            let decoded_text = response.text().await.unwrap();

            page.close().await.unwrap();
            run.finish().await.unwrap();
            connection.close().await.unwrap();
            (sync_encoding, decoded_text)
        };
        let ((sync_encoding, decoded_text), body_calls) = tokio::join!(client, peer);
        (sync_encoding, decoded_text, body_calls)
    });

    assert_eq!(sync_encoding.as_deref(), Some("UTF-8"));
    assert_eq!(decoded_text, "日本語");
    assert_eq!(
        body_calls.len(),
        1,
        "text() must send one response.body RPC"
    );
    assert_eq!(
        body_calls[0],
        json!({"page_id": "page-1", "request_id": "req-1"})
    );
}

/// `Response::body()` returns the raw bytes and `Response::json()` decodes as
/// UTF-8 ignoring a leading BOM regardless of `BodyHandle.encoding`, raising
/// `response_not_json` naming the URL when the body is not JSON.
#[test]
fn response_body_returns_raw_bytes_and_json_always_decodes_utf8_ignoring_bom() {
    let json_bytes = [b"\xEF\xBB\xBF".as_slice(), "{\"name\":\"café\"}".as_bytes()].concat();
    let bad_bytes = b"<html>not json</html>";

    let temp = tempfile::tempdir().unwrap();
    let json_path = write_body_file(temp.path(), "bom.json", &json_bytes);
    let bad_path = write_body_file(temp.path(), "bad.html", bad_bytes);
    let json_path_str = json_path.to_string_lossy().into_owned();
    let bad_path_str = bad_path.to_string_lossy().into_owned();
    let (network, incoming) = scripted();
    let runtime = goodfetch_test_support::runtime();

    let (raw, parsed, not_json, body_calls) = runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let mut body_calls = Vec::new();
            while let Some(line) = lines.next_line().await.unwrap() {
                let message: Value = serde_json::from_str(&line).unwrap();
                let method = message["method"].as_str().unwrap_or_default();
                let result = match method {
                    "hello" => said(),
                    "run.start" => json!({
                        "run_id": RUN_ID,
                        "lifecycle": "running",
                        "needs": "collie",
                        "started_as": "new",
                    }),
                    "run.new_page" => json!({"page_id": "page-1", "session_id": "session-1"}),
                    "page.request" => {
                        let url = message["params"]["url"].as_str().unwrap_or_default();
                        let request_id = if url.ends_with("/bom") {
                            "req-bom"
                        } else {
                            "req-bad"
                        };
                        json!({
                            "url": url,
                            "status": 200,
                            "status_text": "OK",
                            "headers": {"content-type": "application/json; charset=windows-1252"},
                            "request_id": request_id,
                            "from_service_worker": false,
                        })
                    }
                    "response.body" => {
                        let request_id = message["params"]["request_id"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned();
                        body_calls.push(request_id.clone());
                        if request_id == "req-bom" {
                            json!({
                                "run_id": RUN_ID,
                                "body": BODY_DIGEST,
                                "path": json_path_str,
                                "size": json_bytes.len(),
                                "encoding": "windows-1252",
                            })
                        } else {
                            json!({
                                "run_id": RUN_ID,
                                "body": BODY_DIGEST,
                                "path": bad_path_str,
                                "size": bad_bytes.len(),
                                "encoding": "UTF-8",
                            })
                        }
                    }
                    "run.finish" => run_report(),
                    _ => json!({}),
                };
                if message.get("id").is_some() {
                    let _unread = writer.write_all(&reply(&line, &result)).await;
                }
            }
            writer.shutdown().await.unwrap();
            body_calls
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

            let bom_response = page.request("https://shop.test/bom").await.unwrap();
            let raw = bom_response.body().await.unwrap();
            let parsed: Value = bom_response.json().await.unwrap();

            let bad_response = page.request("https://shop.test/bad").await.unwrap();
            let not_json = bad_response.json::<Value>().await;

            page.close().await.unwrap();
            run.finish().await.unwrap();
            connection.close().await.unwrap();
            (raw, parsed, not_json)
        };
        let ((raw, parsed, not_json), body_calls) = tokio::join!(client, peer);
        (raw, parsed, not_json, body_calls)
    });

    assert_eq!(raw, json_bytes);
    assert_eq!(parsed, json!({"name": "café"}));
    let refused = not_json.unwrap_err();
    assert_eq!(
        (refused.code(), refused.url()),
        (ErrorCode::RESPONSE_NOT_JSON, Some("https://shop.test/bad"))
    );
    assert_eq!(body_calls, ["req-bom", "req-bom", "req-bad"]);
}
