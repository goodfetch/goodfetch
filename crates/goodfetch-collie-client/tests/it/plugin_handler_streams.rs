//! Rust SDK handler streams across all ten Collie Plugin kinds (ADRs 0033,
//! 0081, 0104 and 0109; issue 1354):
//! - each kind's stream has one reader: an undeclared name and a second open
//!   stream fail with `setting_invalid`;
//! - a dropped call or a stream dropped mid-Run fails with the kind's
//!   unreachable code;
//! - `fail(BoxError)` raises `<kind>_handler_failed` with the type and message.

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_collie_client::transport::Endpoint;
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime, ErrorCode};
use goodfetch_protocol::connection::HelloParams;
use goodfetch_protocol::error_code::ErrorDetails;
use goodfetch_protocol::model::ModelUnavailableDetails;
use goodfetch_protocol::page::proxy::ProxyProviderUnavailableDetails;
use goodfetch_protocol::plugin::extractor::{
    ExtractHandlerFailedDetails, ExtractorUnavailableDetails,
};
use goodfetch_protocol::plugin::kinds::{
    BrowserBackendUnavailableDetails, BrowserHandlerFailedDetails, ChallengeHandlerFailedDetails,
    ChallengeSolverUnavailableDetails, CodeHandlerFailedDetails, CodeSourceUnavailableDetails,
    DecisionHandlerFailedDetails, DecisionProviderUnavailableDetails, ModelHandlerFailedDetails,
    ProxyHandlerFailedDetails, SearchHandlerFailedDetails, SearchProviderUnavailableDetails,
};
use goodfetch_protocol::plugin::notification::{
    NotificationChannelUnavailableDetails, NotificationHandlerFailedDetails,
};
use goodfetch_protocol::plugin::secret::SecretHandlerFailedDetails;
use goodfetch_protocol::secrets::SecretUnavailableDetails;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt as _, Lines};

use crate::connection::{hello, reply, scripted};

fn said() -> Value {
    json!({
        "protocol_version": "0.1",
        "product": "collie",
        "product_version": "0.0.0",
        "engine_instance": "01J0000000000000000000000",
    })
}

fn request_line(id: i64, method: &str, params: &Value) -> Vec<u8> {
    let mut line = serde_json::to_vec(
        &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
    )
    .unwrap();
    line.push(b'\n');
    line
}

fn hello_all_collie_kinds() -> HelloParams {
    let mut handlers = BTreeMap::new();
    for kind in [
        "browser",
        "challenge",
        "code",
        "decision",
        "extract",
        "model",
        "notification",
        "proxy",
        "search",
        "secret",
    ] {
        handlers.insert(kind.to_owned(), BTreeSet::from(["h1".to_owned()]));
    }
    HelloParams {
        handlers,
        ..hello()
    }
}

async fn read_error_data<R: tokio::io::AsyncBufRead + Unpin>(
    lines: &mut Lines<R>,
    expected_id: i64,
) -> Value {
    let line = lines
        .next_line()
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("expected reply line for request {expected_id}"));
    let msg: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(msg["id"], json!(expected_id), "reply line: {msg}");
    msg["error"]["data"].clone()
}

macro_rules! verify_kind_stream {
    (
        $connection:expr,
        $writer:expr,
        $lines:expr,
        $next_id:expr,
        $stream_method:ident,
        $wire_method:expr,
        $params:expr,
        $failed_code:expr,
        $failed_details:ty,
        $unavailable_code:expr,
        $unavailable_details:ty
    ) => {{
        // 1. Undeclared name fails setting_invalid.
        let undeclared = $connection.$stream_method("not_declared").unwrap_err();
        assert_eq!(
            undeclared.code(),
            ErrorCode::SETTING_INVALID,
            "{undeclared}"
        );

        // 2. First open succeeds; second open while first is live fails setting_invalid.
        let mut stream = $connection.$stream_method("h1").unwrap();
        let second = $connection.$stream_method("h1").unwrap_err();
        assert_eq!(second.code(), ErrorCode::SETTING_INVALID, "{second}");

        // 3. fail(BoxError) raises <kind>_handler_failed with type, message and schema-valid details.
        let fail_id = $next_id;
        $next_id += 1;
        $writer
            .write_all(&request_line(fail_id, $wire_method, &$params))
            .await
            .unwrap();
        $writer.flush().await.unwrap();
        let call = stream.next().await.unwrap().unwrap();
        call.fail("boom from box error".into()).unwrap();
        let failed = read_error_data($lines, fail_id).await;
        assert_eq!(failed["code"], json!($failed_code), "{failed}");
        assert_eq!(failed["exception_type"], json!("BoxError"), "{failed}");
        assert_eq!(
            failed["exception_message"],
            json!("boom from box error"),
            "{failed}"
        );
        assert!(
            <$failed_details as ErrorDetails>::CODES
                .iter()
                .any(|code| code.as_str() == $failed_code),
            "expected {} to be registered in ErrorDetails::CODES",
            $failed_code
        );
        let _: $failed_details = serde_json::from_value(failed.clone())
            .unwrap_or_else(|err| panic!("failed details did not match schema for {}: {err} ({failed})", $failed_code));

        // 4. Dropped unanswered call fails as kind's unreachable code with schema-valid details.
        let drop_id = $next_id;
        $next_id += 1;
        $writer
            .write_all(&request_line(drop_id, $wire_method, &$params))
            .await
            .unwrap();
        $writer.flush().await.unwrap();
        let dropped_call = stream.next().await.unwrap().unwrap();
        drop(dropped_call);
        let dropped = read_error_data($lines, drop_id).await;
        assert_eq!(dropped["code"], json!($unavailable_code), "{dropped}");
        assert!(
            <$unavailable_details as ErrorDetails>::CODES
                .iter()
                .any(|code| code.as_str() == $unavailable_code),
            "expected {} to be registered in ErrorDetails::CODES",
            $unavailable_code
        );
        let _: $unavailable_details = serde_json::from_value(dropped.clone())
            .unwrap_or_else(|err| panic!("dropped details did not match schema for {}: {err} ({dropped})", $unavailable_code));

        // 5. Stream dropped mid-Run fails subsequent calls with kind's unreachable code.
        drop(stream);
        let after_drop_id = $next_id;
        $next_id += 1;
        $writer
            .write_all(&request_line(after_drop_id, $wire_method, &$params))
            .await
            .unwrap();
        $writer.flush().await.unwrap();
        let after_drop = read_error_data($lines, after_drop_id).await;
        assert_eq!(after_drop["code"], json!($unavailable_code), "{after_drop}");
        let _: $unavailable_details = serde_json::from_value(after_drop.clone())
            .unwrap_or_else(|err| panic!("after-drop details did not match schema for {}: {err} ({after_drop})", $unavailable_code));
    }};
}

async fn verify_first_five_kinds<
    R: tokio::io::AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
>(
    connection: &ClientConnection,
    writer: &mut W,
    lines: &mut Lines<R>,
    next_id: &mut i64,
) {
    verify_kind_stream!(
        connection,
        writer,
        lines,
        *next_id,
        browser_requests,
        "browser.launch",
        json!({ "session_id": "s1", "handler": "h1" }),
        "browser_handler_failed",
        BrowserHandlerFailedDetails,
        "browser_backend_unavailable",
        BrowserBackendUnavailableDetails
    );
    verify_kind_stream!(
        connection,
        writer,
        lines,
        *next_id,
        challenge_requests,
        "challenge.solve",
        json!({ "url": "https://example.test", "kind": "turnstile", "handler": "h1" }),
        "challenge_handler_failed",
        ChallengeHandlerFailedDetails,
        "challenge_solver_unavailable",
        ChallengeSolverUnavailableDetails
    );
    verify_kind_stream!(
        connection,
        writer,
        lines,
        *next_id,
        code_requests,
        "code.read",
        json!({ "source": "sms", "handler": "h1" }),
        "code_handler_failed",
        CodeHandlerFailedDetails,
        "code_source_unavailable",
        CodeSourceUnavailableDetails
    );
    verify_kind_stream!(
        connection,
        writer,
        lines,
        *next_id,
        decision_requests,
        "decision.decide",
        json!({ "prompt": "pick", "options": ["a", "b"], "handler": "h1" }),
        "decision_handler_failed",
        DecisionHandlerFailedDetails,
        "decision_provider_unavailable",
        DecisionProviderUnavailableDetails
    );
    verify_kind_stream!(
        connection,
        writer,
        lines,
        *next_id,
        extract_requests,
        "extract.content",
        json!({ "url": "https://example.test", "html": "<p>x</p>", "handler": "h1" }),
        "extract_handler_failed",
        ExtractHandlerFailedDetails,
        "extractor_unavailable",
        ExtractorUnavailableDetails
    );
}

async fn verify_last_five_kinds<
    R: tokio::io::AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
>(
    connection: &ClientConnection,
    writer: &mut W,
    lines: &mut Lines<R>,
    next_id: &mut i64,
) {
    verify_kind_stream!(
        connection,
        writer,
        lines,
        *next_id,
        model_requests,
        "model.complete",
        json!({ "model": "fast", "prompt": "hi", "handler": "h1" }),
        "model_handler_failed",
        ModelHandlerFailedDetails,
        "model_unavailable",
        ModelUnavailableDetails
    );
    verify_kind_stream!(
        connection,
        writer,
        lines,
        *next_id,
        notification_requests,
        "notification.send",
        json!({ "event_id": "e1", "event": "run_failed", "text": "stopped", "handler": "h1" }),
        "notification_handler_failed",
        NotificationHandlerFailedDetails,
        "notification_channel_unavailable",
        NotificationChannelUnavailableDetails
    );
    verify_kind_stream!(
        connection,
        writer,
        lines,
        *next_id,
        proxy_requests,
        "proxy.acquire",
        json!({ "session_id": "s1", "handler": "h1" }),
        "proxy_handler_failed",
        ProxyHandlerFailedDetails,
        "proxy_provider_unavailable",
        ProxyProviderUnavailableDetails
    );
    verify_kind_stream!(
        connection,
        writer,
        lines,
        *next_id,
        search_requests,
        "search.query",
        json!({ "query": "goodfetch", "handler": "h1" }),
        "search_handler_failed",
        SearchHandlerFailedDetails,
        "search_provider_unavailable",
        SearchProviderUnavailableDetails
    );
    verify_kind_stream!(
        connection,
        writer,
        lines,
        *next_id,
        secret_provider_requests,
        "secret.resolve",
        json!({ "reference": "plugin:h1:key", "handler": "h1" }),
        "secret_handler_failed",
        SecretHandlerFailedDetails,
        "secret_unavailable",
        SecretUnavailableDetails
    );
}

/// Every Collie Plugin kind's Rust `EventStream` enforces one reader
/// (`setting_invalid` on undeclared name or second reader), fails dropped
/// calls and dropped streams as the kind's unreachable code, and turns
/// `fail(BoxError)` into `<kind>_handler_failed` with exception type and
/// message.
///
/// Covers: `plugin-kind:browser`, `plugin-kind:challenge`, `plugin-kind:code`,
/// `plugin-kind:decision`, `plugin-kind:extract`, `plugin-kind:model`,
/// `plugin-kind:notification`, `plugin-kind:proxy`, `plugin-kind:search`,
/// `plugin-kind:secret`, `error:browser_backend_unavailable`,
/// `error:browser_handler_failed`, `error:challenge_handler_failed`,
/// `error:challenge_solver_unavailable`, `error:code_handler_failed`,
/// `error:code_source_unavailable`, `error:decision_handler_failed`,
/// `error:decision_provider_unavailable`, `error:model_handler_failed`,
/// `error:search_handler_failed`, `error:search_provider_unavailable`,
/// `error:secret_handler_failed`
#[test]
fn every_collie_plugin_kind_stream_enforces_single_reader_drop_unavailable_and_fail_box_error() {
    let (network, incoming) = scripted();
    goodfetch_test_support::runtime().block_on(async {
        let open_conn = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &network,
            &Endpoint::InMemory,
            hello_all_collie_kinds(),
        );
        let greet = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let hello_line = lines.next_line().await.unwrap().unwrap();
            writer
                .write_all(&reply(&hello_line, &said()))
                .await
                .unwrap();
            writer.flush().await.unwrap();
            (lines, writer)
        };
        let (opened, (mut lines, mut writer)) = tokio::join!(open_conn, greet);
        let (connection, _said) = opened.unwrap();
        let mut next_id = 1_i64;

        verify_first_five_kinds(&connection, &mut writer, &mut lines, &mut next_id).await;
        verify_last_five_kinds(&connection, &mut writer, &mut lines, &mut next_id).await;

        assert!(next_id > 30);
        drop(writer);
        drop(lines);
        connection.close().await.unwrap();
    });
}
