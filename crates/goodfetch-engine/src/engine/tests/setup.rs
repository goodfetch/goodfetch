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

/// Before setup, every request other than `daemon.setup` is refused with
/// `setup_required` even with a valid Daemon token; a wrong code is refused
/// without completing setup; submitting the valid code completes setup once
/// and writes `exposed_daemon_set_up` to the Audit log; a second use is
/// refused; and a setup-only Connection opened with the setup code alone
/// cannot call other operations.
///
/// Covers: story:4-27, error:setup_required, operation:daemon.setup
#[test]
fn exposed_daemon_refuses_requests_with_setup_required_until_one_time_code_is_used() {
    let env = TestEnv::new();
    let engine = engine(Product::Collie).with_exposed_setup(SetupConfig::configured(
        SecretString::from(TEST_SETUP_CODE.to_owned()),
        None,
    ));

    let (_, results) = served(&engine, &env, exposed(), |dialer| async move {
        let (mut program, hello_reply) = open_lines(&dialer, TOKEN).await;
        assert!(
            hello_reply
                .as_ref()
                .is_some_and(|r| r.get("result").is_some())
        );

        let status_before = call(&mut program, 1, "daemon.status", json!({})).await;
        let run_before = call(&mut program, 2, "run.start", json!({ "run_id": "pre" })).await;
        let wrong_code = call(
            &mut program,
            3,
            "daemon.setup",
            json!({ "code": "wrong-setup-code" }),
        )
        .await;

        // A Connection opened with the setup code itself can run `daemon.setup`
        // but nothing else.
        let (mut setup_client, setup_hello) = open_lines(&dialer, TEST_SETUP_CODE).await;
        assert!(
            setup_hello
                .as_ref()
                .is_some_and(|r| r.get("result").is_some())
        );
        let setup_client_status = call(&mut setup_client, 1, "daemon.status", json!({})).await;
        let completed = call(
            &mut setup_client,
            2,
            "daemon.setup",
            json!({ "code": TEST_SETUP_CODE }),
        )
        .await;
        // Setup-only Connection still cannot escalate after setup completes.
        let setup_client_after = call(&mut setup_client, 3, "daemon.status", json!({})).await;

        // Second use of the setup code is refused.
        let second_use = call(
            &mut program,
            4,
            "daemon.setup",
            json!({ "code": TEST_SETUP_CODE }),
        )
        .await;
        // Program Connection now succeeds.
        let status_after = call(&mut program, 5, "daemon.status", json!({})).await;

        // Opening a new Connection with the consumed setup code is rejected.
        let (_, consumed_hello) = open_lines(&dialer, TEST_SETUP_CODE).await;

        (
            status_before,
            run_before,
            wrong_code,
            setup_client_status,
            completed,
            setup_client_after,
            second_use,
            status_after,
            consumed_hello,
        )
    });

    let (
        status_before,
        run_before,
        wrong_code,
        setup_client_status,
        completed,
        setup_client_after,
        second_use,
        status_after,
        consumed_hello,
    ) = results;

    assert_eq!(
        status_before["error"]["data"]["code"],
        json!("setup_required")
    );
    assert_eq!(status_before["error"]["data"]["reason"], json!("pending"));
    assert_eq!(run_before["error"]["data"]["code"], json!("setup_required"));
    assert_eq!(wrong_code["error"]["data"]["code"], json!("setup_required"));
    assert_eq!(wrong_code["error"]["data"]["reason"], json!("code_wrong"));
    assert_eq!(
        setup_client_status["error"]["data"]["code"],
        json!("setup_required")
    );
    assert!(
        completed["result"]["completed_at"].is_string(),
        "{completed}"
    );
    assert_eq!(
        setup_client_after["error"]["data"]["code"],
        json!("setup_required")
    );
    assert_eq!(second_use["error"]["data"]["code"], json!("setup_required"));
    assert_eq!(
        second_use["error"]["data"]["reason"],
        json!("already_completed")
    );
    assert_eq!(status_after["result"]["product"], json!("collie"));
    assert_eq!(consumed_hello, None);

    // Setup wrote an `exposed_daemon_set_up` entry to the Audit log.
    let entries = audit_entries(&env);
    assert!(
        entries
            .iter()
            .any(|entry| entry["kind"] == json!("exposed_daemon_set_up")),
        "expected exposed_daemon_set_up in Audit log: {entries:#?}"
    );
    assert!(
        entries.iter().any(|entry| {
            entry["kind"] == json!("endpoint_authentication_failed")
                && entry["details"]["reason"] == json!("setup_required")
        }),
        "expected setup_required refusal in Audit log: {entries:#?}"
    );
}

/// A setup code older than 24 hours on a paused `Clock` is refused both at
/// `daemon.setup` (`code_expired`) and as a `hello` token.
///
/// Covers: story:4-27, error:setup_required, operation:daemon.setup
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
