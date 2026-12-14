//! Exposed Daemon one-time setup (ADR 0049; ticket #668): before setup
//! completes, every request other than `daemon.setup` is refused with
//! `setup_required` (including with a valid token), the setup code completes
//! setup once and records `exposed_daemon_set_up` in the Audit log, a second
//! use is refused, and a setup code older than 24 hours is refused on a paused
//! `Clock`.

use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_test_support::TestEnv;
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, BufReader};

use super::consent_walls::audit_entries;
use super::daemon::{TOKEN, daemon as served, hello_with};
use super::websocket::exposed;
use super::{Client, engine};
use crate::daemon::setup::{SETUP_EXPIRY, SetupConfig};
use crate::transport::InMemoryDialer;

/// Visibly fake test setup code (TESTING.md: single named constant).
const TEST_SETUP_CODE: &str = "fake-setup-code-for-tests-0001";

async fn open_lines(dialer: &InMemoryDialer, token: &str) -> (Client, Option<Value>) {
    let (reader, writer) = dialer.connect().await.unwrap().split();
    let mut client = Client {
        lines: BufReader::new(reader).lines(),
        writer,
    };
    client
        .send(&[hello_with("collie", "0.1", "sdk_typescript", Some(token))])
        .await;
    let reply = client.next().await;
    (client, reply)
}

async fn call(client: &mut Client, id: i64, method: &str, params: Value) -> Value {
    client
        .send(&[json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        })])
        .await;
    loop {
        let message = client
            .next()
            .await
            .expect("the engine closed before replying");
        if message["id"] == json!(id) {
            return message;
        }
    }
}

fn assert_setup_refused(reply: &Value, reason: Option<&str>) {
    assert_eq!(
        reply["error"]["data"]["code"],
        json!("setup_required"),
        "{reply}"
    );
    if let Some(reason) = reason {
        assert_eq!(reply["error"]["data"]["reason"], json!(reason), "{reply}");
    }
}

/// Before setup, every request other than `daemon.setup` is refused with
/// `setup_required` even with a valid Daemon token; a wrong code is refused
/// without completing setup; submitting the valid code completes setup once
/// and writes `exposed_daemon_set_up` to the Audit log; a second use is
/// refused; and a setup-only Connection opened with the setup code alone
/// cannot call other operations.
///
/// Covers: `story:4-27`, `error:setup_required`, `operation:daemon.setup`
#[test]
fn exposed_daemon_refuses_requests_with_setup_required_until_one_time_code_is_used() {
    let env = TestEnv::new();
    let engine = engine(Product::Collie).with_exposed_setup(SetupConfig::configured(
        SecretString::from(TEST_SETUP_CODE.to_owned()),
        None,
    ));

    let (_, results) = served(&engine, &env, exposed(), |dialer| async move {
        let (mut program, hello_reply) = open_lines(&dialer, TOKEN).await;
        assert!(hello_reply.is_some_and(|r| r.get("result").is_some()));

        let status_before = call(&mut program, 1, "daemon.status", json!({})).await;
        let run_before = call(&mut program, 2, "run.start", json!({ "run_id": "pre" })).await;
        let wrong_code = call(
            &mut program,
            3,
            "daemon.setup",
            json!({ "code": "wrong-setup-code" }),
        )
        .await;

        let (mut setup_client, setup_hello) = open_lines(&dialer, TEST_SETUP_CODE).await;
        assert!(setup_hello.is_some_and(|r| r.get("result").is_some()));
        let setup_client_status = call(&mut setup_client, 1, "daemon.status", json!({})).await;
        let completed = call(
            &mut setup_client,
            2,
            "daemon.setup",
            json!({ "code": TEST_SETUP_CODE }),
        )
        .await;
        let setup_client_after = call(&mut setup_client, 3, "daemon.status", json!({})).await;

        let second_use = call(
            &mut program,
            4,
            "daemon.setup",
            json!({ "code": TEST_SETUP_CODE }),
        )
        .await;
        let status_after = call(&mut program, 5, "daemon.status", json!({})).await;
        let (_, consumed_hello) = open_lines(&dialer, TEST_SETUP_CODE).await;

        (
            [
                status_before,
                run_before,
                wrong_code,
                setup_client_status,
                completed,
                setup_client_after,
                second_use,
                status_after,
            ],
            consumed_hello,
        )
    });

    let ([sb, rb, wc, scs, completed, sca, su, sa], consumed_hello) = results;
    assert_setup_refused(&sb, Some("pending"));
    assert_setup_refused(&rb, None);
    assert_setup_refused(&wc, Some("code_wrong"));
    assert_setup_refused(&scs, Some("pending"));
    assert!(
        completed["result"]["completed_at"].is_string(),
        "{completed}"
    );
    assert_setup_refused(&sca, Some("already_completed"));
    assert_setup_refused(&su, Some("already_completed"));
    assert_eq!(sa["result"]["product"], json!("collie"));
    assert_eq!(consumed_hello, None);

    let entries = audit_entries(&env);
    assert!(
        entries
            .iter()
            .any(|e| e["kind"] == json!("exposed_daemon_set_up")),
        "{entries:#?}"
    );
    assert!(
        entries.iter().any(|e| {
            e["kind"] == json!("endpoint_authentication_failed")
                && e["details"]["reason"] == json!("setup_required")
        }),
        "{entries:#?}"
    );
}

/// A setup code older than 24 hours on a paused `Clock` is refused both at
/// `daemon.setup` (`code_expired`) and as a `hello` token.
///
/// Covers: `story:4-27`, `error:setup_required`, `operation:daemon.setup`
#[test]
fn setup_code_older_than_24_hours_is_refused_on_paused_clock() {
    let env = TestEnv::new();
    let engine = engine(Product::Collie).with_exposed_setup(SetupConfig::configured(
        SecretString::from(TEST_SETUP_CODE.to_owned()),
        None,
    ));

    let (_, (expired_call, expired_hello, still_pending)) =
        served(&engine, &env, exposed(), |dialer| async move {
            let (mut program, _) = open_lines(&dialer, TOKEN).await;
            tokio::time::advance(SETUP_EXPIRY + Duration::from_secs(1)).await;
            let expired_call = call(
                &mut program,
                1,
                "daemon.setup",
                json!({ "code": TEST_SETUP_CODE }),
            )
            .await;
            let (_, expired_hello) = open_lines(&dialer, TEST_SETUP_CODE).await;
            let still_pending = call(&mut program, 2, "daemon.status", json!({})).await;
            (expired_call, expired_hello, still_pending)
        });

    assert_eq!(
        expired_call["error"]["data"]["code"],
        json!("setup_required")
    );
    assert_eq!(
        expired_call["error"]["data"]["reason"],
        json!("code_expired")
    );
    assert_eq!(expired_hello, None);
    assert_eq!(
        still_pending["error"]["data"]["code"],
        json!("setup_required")
    );
    assert_eq!(still_pending["error"]["data"]["reason"], json!("pending"));
}

/// While an Exposed Daemon requires one-time setup, opening `/live-view` is
/// refused and audited with `listener = "live_view"` and
/// `reason = "setup_required"`, and `/live-view` serves normally once
/// `daemon.setup` completes (ADRs 0031 and 0049).
///
/// Covers: `story:4-27`, `error:setup_required`, `operation:daemon.setup`
#[test]
fn exposed_daemon_refuses_live_view_until_one_time_setup_completes() {
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::handshake::client::generate_key;
    use tokio_tungstenite::tungstenite::http::Request;

    async fn open_live_view(
        dialer: &InMemoryDialer,
    ) -> tokio_tungstenite::WebSocketStream<
        tokio::io::Join<crate::transport::ConnectionReader, crate::transport::ConnectionWriter>,
    > {
        let host = "127.0.0.1:7900";
        let request = Request::builder()
            .uri(format!("ws://{host}/live-view"))
            .header("Host", host)
            .header("Origin", format!("http://{host}"))
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", generate_key())
            .body(())
            .unwrap();
        let (reader, writer) = dialer.connect().await.unwrap().split();
        let (socket, _) = tokio_tungstenite::client_async(request, tokio::io::join(reader, writer))
            .await
            .expect("live-view WebSocket handshake succeeds");
        socket
    }

    let env = TestEnv::new();
    env.user_configuration("live_view.enabled = true\n");
    let engine = engine(Product::Collie).with_exposed_setup(SetupConfig::configured(
        SecretString::from(TEST_SETUP_CODE.to_owned()),
        None,
    ));

    let (_, (before_setup_message, after_setup_reply)) =
        served(&engine, &env, exposed(), |dialer| async move {
            // Before setup completes, `/live-view` closes immediately with no message.
            let mut before_ws = open_live_view(&dialer).await;
            let before_setup_message = loop {
                match before_ws.next().await {
                    Some(Ok(Message::Text(text))) => break Some(text.to_string()),
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break None,
                    Some(Ok(_)) => {}
                }
            };

            // Complete one-time setup.
            let (mut setup_client, _) = open_lines(&dialer, TEST_SETUP_CODE).await;
            let completed = call(
                &mut setup_client,
                1,
                "daemon.setup",
                json!({ "code": TEST_SETUP_CODE }),
            )
            .await;
            assert!(
                completed["result"]["completed_at"].is_string(),
                "{completed}"
            );

            // After setup completes, `/live-view` enters `live_view::serve` and
            // answers an `open` message instead of refusing at the setup gate.
            let mut after_ws = open_live_view(&dialer).await;
            after_ws
                .send(Message::text(
                    json!({
                        "kind": "open",
                        "token": TOKEN,
                        "session": "missing-session",
                        "screen": { "width": 800, "height": 600, "device_pixel_ratio": 1.0 },
                    })
                    .to_string(),
                ))
                .await
                .unwrap();
            let after_setup_reply = loop {
                match after_ws.next().await {
                    Some(Ok(Message::Text(text))) => {
                        break Some(serde_json::from_str::<Value>(&text).unwrap());
                    }
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break None,
                    Some(Ok(_)) => {}
                }
            };
            (before_setup_message, after_setup_reply)
        });

    assert_eq!(before_setup_message, None);
    assert!(
        after_setup_reply.is_some(),
        "live-view channel should respond after setup completes"
    );

    let entries = audit_entries(&env);
    let live_view_setup_refusals = entries
        .iter()
        .filter(|e| {
            e["kind"] == json!("endpoint_authentication_failed")
                && e["details"]["listener"] == json!("live_view")
                && e["details"]["reason"] == json!("setup_required")
        })
        .count();
    assert_eq!(
        live_view_setup_refusals, 1,
        "expected exactly one live_view setup_required refusal before setup: {entries:#?}"
    );
}
