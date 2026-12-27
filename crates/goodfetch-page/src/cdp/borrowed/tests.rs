//! The Borrowed browser's bridge (finding 563-2): it carries both ways at
//! once, so a large command the engine writes and a large message the
//! browser sends cross without either waiting on the other, and it ends at
//! the Run's stop whatever it was writing.
#![expect(
    clippy::disallowed_types,
    reason = "loopback test binds a local TcpListener"
)]

use std::collections::BTreeMap;
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::egress::CdpUrlOrigin;
use goodfetch_engine::tls::Trust;
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_LAUNCH};
use secrecy::SecretString;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_util::sync::CancellationToken;

use super::{
    CdpUrl, HttpReadError, ProbeDeadline, ProbeOrigin, basic_auth_from_url, bridge,
    build_ws_request, check_discovered_ws_origin, dial, format_http_observed, http_get,
    is_supported_browser_product, parse_endpoint, parse_version_json, read_http_response,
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

/// Covers: story:5-71
#[test]
fn read_http_response_rejects_overflowing_and_incomplete_chunked_bodies() {
    goodfetch_test_support::runtime().block_on(async {
        let cases: &[(&str, &[u8])] = &[
            (
                "usize::MAX chunk size",
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nAAAA",
            ),
            (
                "usize::MAX - 1 chunk size",
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nfffffffffffffffe\r\n",
            ),
            (
                "invalid chunk terminator",
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nabXX0\r\n\r\n",
            ),
            (
                "truncated chunked body",
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nabc",
            ),
        ];
        for (label, raw) in cases {
            let mut slice: &[u8] = raw;
            let err = read_http_response(&mut slice)
                .await
                .expect_err(&format!("{label} must fail"));
            assert!(
                matches!(err, HttpReadError::Malformed(_)),
                "{label}: expected Malformed, got {err:?}"
            );
        }
    });
}

/// Covers: story:5-71
#[test]
fn check_discovered_ws_origin_refuses_tls_downgrade_and_cross_origin_headers() {
    let https_ep = parse_endpoint("https://cloud.test:443/json/version").unwrap();
    let ws_downgrade = parse_endpoint("ws://cloud.test:443/devtools/browser/1").unwrap();
    let wss_same = parse_endpoint("wss://CLOUD.TEST:443/devtools/browser/1").unwrap();
    let wss_other_host = parse_endpoint("wss://evil.test:443/devtools/browser/1").unwrap();
    let wss_other_port = parse_endpoint("wss://cloud.test:9222/devtools/browser/1").unwrap();

    assert!(check_discovered_ws_origin(&https_ep, &ws_downgrade, false).is_err());
    assert!(check_discovered_ws_origin(&https_ep, &ws_downgrade, true).is_err());
    assert!(check_discovered_ws_origin(&https_ep, &wss_same, true).is_ok());
    assert!(check_discovered_ws_origin(&https_ep, &wss_other_host, true).is_err());
    assert!(check_discovered_ws_origin(&https_ep, &wss_other_port, true).is_err());
    assert!(check_discovered_ws_origin(&https_ep, &wss_other_host, false).is_ok());

    let plain_ep = parse_endpoint("http://host1.test:9222/").unwrap();
    let ws_host2 = parse_endpoint("ws://host2.test:9222/devtools/browser/1").unwrap();
    let ws_host1 = parse_endpoint("ws://host1.test:9222/devtools/browser/1").unwrap();
    assert!(check_discovered_ws_origin(&plain_ep, &ws_host2, true).is_err());
    assert!(check_discovered_ws_origin(&plain_ep, &ws_host1, true).is_ok());
}

/// Covers: story:5-71
#[test]
fn url_embedded_basic_auth_adds_authorization_header_unless_overridden() {
    let cdp_url = CdpUrl {
        url: "wss://user:pass@host:9222/connect".to_owned(),
        headers: BTreeMap::new(),
        origin: CdpUrlOrigin {
            layer: SettingsLayer::Run,
            acting_for_model: false,
        },
        exclusive: true,
    };

    // (a) Embedded user:pass sets `Authorization: Basic dXNlcjpwYXNz`.
    let req = build_ws_request("wss://user:pass@host:9222/connect", &[], &cdp_url).unwrap();
    assert_eq!(
        req.headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some("Basic dXNlcjpwYXNz")
    );

    // Percent-encoded credentials decode before base64 encoding.
    let encoded_req =
        build_ws_request("wss://u%40x:p%3Ass@host:9222/connect", &[], &cdp_url).unwrap();
    assert_eq!(
        encoded_req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some("Basic dUB4OnA6c3M=")
    );

    // (b) Explicit `headers` Authorization takes precedence (case-insensitive).
    let explicit = vec![(
        "authorization".to_owned(),
        SecretString::from("Bearer explicit-token"),
    )];
    let req_override =
        build_ws_request("wss://user:pass@host:9222/connect", &explicit, &cdp_url).unwrap();
    assert_eq!(
        req_override
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some("Bearer explicit-token")
    );

    // (d) No credentials when URL has none.
    let req_none = build_ws_request("wss://host:9222/connect", &[], &cdp_url).unwrap();
    assert!(req_none.headers().get("authorization").is_none());

    // (c) `http_get` over duplex sends `Authorization: Basic ...` when URL has credentials.
    goodfetch_test_support::runtime().block_on(async {
        let (client, mut server) = tokio::io::duplex(4096);
        let clock = Clock::system();
        let deadline = Deadline::declared(&TIMEOUT_LAUNCH);
        let started = clock.now();
        let deadline_at = started + Duration::from_secs(5);
        let basic = basic_auth_from_url("http://user:pass@host:9222/json/version");

        let server_task = async {
            let mut buf = vec![0u8; 1024];
            let n = server.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();
            server
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
            req_text
        };
        let (answer, received) = tokio::join!(
            http_get(
                client,
                "host:9222",
                "/json/version",
                &[],
                basic.as_ref(),
                &clock,
                ProbeDeadline {
                    deadline: &deadline,
                    started,
                    deadline_at,
                },
                ProbeOrigin {
                    original_address: "http://host:9222/",
                    layer: SettingsLayer::Run,
                },
            ),
            server_task
        );
        assert_eq!(answer.unwrap().status, 200);
        assert!(
            received.contains("Authorization: Basic dXNlcjpwYXNz\r\n"),
            "expected Basic Auth header in HTTP request: {received}"
        );
    });
}

/// Covers: story:5-71
#[test]
fn dial_tls_against_plain_tcp_listener_returns_tls_failed() {
    goodfetch_test_support::runtime().block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let _ = stream
                    .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\nnot-tls")
                    .await;
                let _ = stream.shutdown().await;
            }
        };
        let clock = Clock::system();
        let deadline = Deadline::declared(&TIMEOUT_LAUNCH);
        let started = clock.now();
        let deadline_at = started + Duration::from_secs(5);
        let trust = Trust::default_roots();
        let addrs = [addr];

        let (result, ()) = tokio::join!(
            dial(
                &addrs,
                "localhost",
                Some(&trust),
                &clock,
                ProbeDeadline {
                    deadline: &deadline,
                    started,
                    deadline_at,
                },
                ProbeOrigin {
                    original_address: "https://localhost/",
                    layer: SettingsLayer::Run,
                },
            ),
            server
        );
        let Err(err) = result else {
            panic!("plain TCP listener must fail TLS handshake");
        };
        assert_eq!(err.code(), "cdp_url_unreachable");
        let details = serde_json::to_value(err.details()).unwrap();
        assert_eq!(details["failure"], serde_json::json!("tls_failed"));
    });
}
