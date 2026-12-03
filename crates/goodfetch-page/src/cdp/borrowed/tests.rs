//! The Borrowed browser's bridge (finding 563-2): it carries both ways at
//! once, so a large command the engine writes and a large message the
//! browser sends cross without either waiting on the other, and it ends at
//! the Run's stop whatever it was writing.

use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_util::sync::CancellationToken;

use super::{
    bridge, format_http_observed, is_supported_browser_product, parse_endpoint, parse_version_json,
    read_http_response,
};

/// Each side's message: past what either in-memory pipe buffers.
const MESSAGE: usize = 2 * 1024 * 1024;

/// What the pipe between the engine's end and the bridge buffers, as the
/// bridge's own pipe does, far less than [`MESSAGE`].
const BUFFER: usize = 64 * 1024;

/// What the browser's socket buffers: a loopback TCP connection takes
/// several MiB before a writer waits.
const SOCKET_BUFFER: usize = 32 * 1024 * 1024;

/// How long the crossing may take.
const DEADLINE: Duration = Duration::from_secs(10);

/// A CDP command of about [`MESSAGE`] bytes, as the driver frames it: its
/// JSON, then a NUL.
fn large_command() -> Vec<u8> {
    let mut command = br#"{"id":1,"method":"Runtime.evaluate","params":{"expression":""#.to_vec();
    command.extend(std::iter::repeat_n(b'a', MESSAGE));
    command.extend_from_slice(br#""}}"#);
    command.push(0);
    command
}

#[test]
fn a_large_command_and_a_large_incoming_message_cross_and_the_bridge_ends_at_the_stop() {
    goodfetch_test_support::runtime().block_on(async {
        let (bridge_socket, browser_socket) = tokio::io::duplex(SOCKET_BUFFER);
        let socket = WebSocketStream::from_raw_socket(bridge_socket, Role::Client, None).await;
        let (mut to_bridge, mut from_bridge) =
            WebSocketStream::from_raw_socket(browser_socket, Role::Server, None)
                .await
                .split();
        let (mut engine, bridge_end) = tokio::io::duplex(BUFFER);
        let stopping = CancellationToken::new();
        let command = large_command();
        let sent = command.len() - 1;

        let crossing = async {
            let engine_side = async {
                // The driver writes a command whole before it reads again.
                engine.write_all(&command).await.expect("the bridge reads");
                let mut incoming = vec![0; MESSAGE + 1];
                engine
                    .read_exact(&mut incoming)
                    .await
                    .expect("the bridge writes");
                incoming.len()
            };
            // The browser reads and writes apart, as Chromium does.
            let browser_side = async {
                let ((), received) = tokio::join!(
                    async {
                        to_bridge
                            .send(Message::text("b".repeat(MESSAGE)))
                            .await
                            .expect("the bridge reads");
                    },
                    from_bridge.next()
                );
                match received {
                    Some(Ok(Message::Text(text))) => text.len(),
                    other => panic!("expected the command, got {other:?}"),
                }
            };
            let crossed =
                tokio::time::timeout(DEADLINE, async { tokio::join!(engine_side, browser_side) })
                    .await;
            stopping.cancel();
            crossed
        };
        let ended = tokio::time::timeout(2 * DEADLINE, async {
            tokio::join!(bridge(socket, bridge_end, stopping.clone()), crossing)
        })
        .await;

        let stopped = ended.is_ok();
        let crossed = ended.ok().and_then(|((), crossed)| crossed.ok());
        assert_eq!(
            (crossed, stopped),
            (Some((MESSAGE + 1, sent)), true),
            "both messages crossed, and the bridge ended at the stop"
        );
    });
}

/// Covers: story:5-71
#[test]
fn parse_endpoint_supports_http_https_ws_wss_and_rejects_other_schemes() {
    let http = parse_endpoint("http://127.0.0.1:9222/").unwrap();
    assert_eq!((!http.tls, http.is_http, http.port), (true, true, 9222));

    let https = parse_endpoint("https://cloud.test/json/version?token=abc").unwrap();
    assert_eq!((https.tls, https.is_http, https.port), (true, true, 443));
    assert_eq!(https.host_header, "cloud.test");
    assert_eq!(https.path_and_query, "/json/version?token=abc");

    let wss = parse_endpoint("wss://[::1]:9443/devtools/browser/1").unwrap();
    assert_eq!((wss.tls, !wss.is_http, wss.port), (true, true, 9443));
    assert_eq!(wss.host, "::1");
    assert_eq!(wss.host_header, "[::1]:9443");

    assert!(parse_endpoint("ftp://example.test/browser").is_none());
    assert!(parse_endpoint("not-a-url").is_none());
}

/// Covers: story:5-71
#[test]
fn parse_version_json_and_product_filter_accept_chromium_and_reject_non_browsers() {
    let valid = br#"{"Browser":"HeadlessChrome/136.0.0.0","webSocketDebuggerUrl":"ws://127.0.0.1:9222/devtools/browser/abc"}"#;
    let parsed = parse_version_json(valid).unwrap();
    assert_eq!(parsed.browser, "HeadlessChrome/136.0.0.0");
    assert!(is_supported_browser_product(&parsed.browser));

    assert!(is_supported_browser_product("Chrome/136.0.0.0"));
    assert!(is_supported_browser_product("Lightpanda/0.1"));
    assert!(!is_supported_browser_product("node.js/v22.0.0"));
    assert!(!is_supported_browser_product("Deno/2.0.0"));
    assert!(!is_supported_browser_product("Firefox/135.0"));

    assert!(parse_version_json(b"<html>not json</html>").is_err());
    assert!(parse_version_json(br#"{"Browser":"Chrome/136"}"#).is_err());
    assert!(
        parse_version_json(br#"{"webSocketDebuggerUrl":"ws://127.0.0.1:9222/devtools/browser/1"}"#)
            .is_err()
    );
    assert!(
        parse_version_json(
            br#"{"Browser":"Chrome/136","webSocketDebuggerUrl":"http://127.0.0.1:9222/"}"#
        )
        .is_err()
    );
}

/// Covers: story:5-71
#[test]
fn read_http_response_decodes_content_length_and_chunked_bodies() {
    goodfetch_test_support::runtime().block_on(async {
        let mut plain: &[u8] =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 5\r\n\r\nhello";
        let answer = read_http_response(&mut plain).await.unwrap();
        assert_eq!(answer.status, 200);
        assert_eq!(
            format_http_observed(answer.status, answer.content_type.as_deref()),
            "HTTP 200 (text/html)"
        );
        assert_eq!(answer.body, b"hello");

        let mut chunked: &[u8] =
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n";
        let answer = read_http_response(&mut chunked).await.unwrap();
        assert_eq!(answer.body, b"{}");
    });
}
