//! SDK handlers Client conformance case (ADRs 0033, 0081, 0102, 0104 and 0109;
//! issues 3400 and 3401): played against the Scripted engine as a Daemon.
//! Verifies generated `hello.handlers`, refusal of ambiguous handlers
//! (`setting_invalid`), `detach_unsupported` on a Run using a registered SDK
//! handler, resume refusal when a handler is missing, `EventStream` dispatch
//! across Plugin kinds inside the awaited future without spawning,
//! `GoodfetchError` preservation, `fail(BoxError)` -> `<kind>_handler_failed`,
//! and dropped calls failing with the kind's unreachable code.

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime, Error, ErrorCode};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::connection::{DaemonEndpoint, HelloParams};
use goodfetch_protocol::key_value_store::VALUE_INVALID;
use goodfetch_protocol::plugin::extractor::ExtractContentResult;
use goodfetch_protocol::plugin::kinds::ProxyAcquireResult;
use goodfetch_protocol::plugin::notification::NotificationSendResult;
use goodfetch_protocol::run::{DetachUnsupportedDetails, RunId};
use goodfetch_protocol::settings::SettingInvalidDetails;
use goodfetch_test_support::{TestEnv, case_logs, real_time_runtime};
use serde_json::json;

use crate::scripted_daemon::{daemon_hello, scripted_daemon_hearing};

fn hello_with_handlers(entries: &[(&str, &[&str])]) -> HelloParams {
    let mut handlers = BTreeMap::new();
    for (kind, names) in entries {
        handlers.insert(
            (*kind).to_owned(),
            names
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<BTreeSet<_>>(),
        );
    }
    HelloParams {
        handlers,
        ..daemon_hello()
    }
}

struct Played {
    refused_connect: Error,
    detached_err: Error,
    resume_err: Error,
    handled_urls: Vec<String>,
    delivered: Vec<String>,
    main_success: bool,
    refused_success: bool,
}

async fn play_main(
    endpoint: DaemonEndpoint,
    hello: HelloParams,
) -> (Error, Error, Vec<String>, Vec<String>) {
    let (connection, _said) = ClientConnection::open(
        ConnectionRuntime::driven(tokio::runtime::Handle::current()),
        &Network::Os,
        &Endpoint::Daemon(endpoint),
        hello,
    )
    .await
    .unwrap();

    let detached_err = connection
        .start_recipe("demo")
        .detached()
        .await
        .unwrap_err();
    let resume_id = RunId::parse("resume-missing-handler").unwrap();
    let resume_err = connection.start().run_id(&resume_id).await.unwrap_err();
    let run = connection.start().await.unwrap();

    let mut extract_stream = connection.extract_requests("custom").unwrap();
    let mut proxy_stream = connection.proxy_requests("corp").unwrap();
    let mut notif_stream = connection.notification_requests("ops").unwrap();

    let mut handled_urls = Vec::new();
    let mut delivered = Vec::new();

    let explain = connection.explain_settings();
    let serve = async {
        // 1. extract.content happy path.
        let call = extract_stream.next().await.unwrap().unwrap();
        handled_urls.push(call.request().url.clone());
        let html = call.request().html.clone();
        let mut metadata = BTreeMap::new();
        metadata.insert("source".to_owned(), "sdk".to_owned());
        call.answer(ExtractContentResult {
            title: Some("SDK".to_owned()),
            text: format!("handled:{html}"),
            markdown: format!("# {html}"),
            metadata,
        })
        .unwrap();

        // 2. proxy.acquire.
        let proxy_call = proxy_stream.next().await.unwrap().unwrap();
        assert_eq!(proxy_call.request().session_id, "sess-1");
        assert_eq!(proxy_call.request().domain.as_deref(), Some("example.test"));
        proxy_call
            .answer(ProxyAcquireResult {
                server: "http://proxy.test:8080".to_owned(),
                username: Some("u1".to_owned()),
                password: Some("p1".to_owned()),
            })
            .unwrap();

        // 3. notification.send.
        let notif_call = notif_stream.next().await.unwrap().unwrap();
        delivered.push(format!(
            "{}:{}",
            notif_call.request().event_id,
            notif_call.request().text
        ));
        notif_call
            .answer(NotificationSendResult { delivered: true })
            .unwrap();

        // 4. GoodfetchError keeps its code.
        let gf_call = extract_stream.next().await.unwrap().unwrap();
        handled_urls.push(gf_call.request().url.clone());
        let gf_err = Error::of_sdk(
            &VALUE_INVALID,
            "bad html",
            "fix html",
            &json!({ "value": "html" }),
        );
        gf_call.fail(Box::new(gf_err)).unwrap();

        // 5. Non-Goodfetch BoxError becomes extract_handler_failed.
        let boom_call = extract_stream.next().await.unwrap().unwrap();
        handled_urls.push(boom_call.request().url.clone());
        boom_call.fail("rust extractor boom".into()).unwrap();

        // 6. Dropped unanswered call fails as extractor_unavailable.
        let dropped_call = extract_stream.next().await.unwrap().unwrap();
        handled_urls.push(dropped_call.request().url.clone());
        drop(dropped_call);
    };

    let (explain_res, ()) = tokio::join!(explain, serve);
    explain_res.unwrap();

    run.finish().await.unwrap();
    connection.close().await.unwrap();

    (detached_err, resume_err, handled_urls, delivered)
}

/// The `sdk-handlers-registration-dispatch-and-detach` client conformance case,
/// played by the Scripted engine's Daemon.
///
/// Covers: story:11-57, story:11-131
#[test]
fn sdk_handlers_registration_dispatch_and_detach_on_scripted_daemon() {
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "sdk-handlers-registration-dispatch-and-detach",
        RustMode::Daemon,
    )
    .unwrap();
    let runtime = real_time_runtime();

    let refused_env = TestEnv::new();
    let refused_hello = hello_with_handlers(&[("extract", &["alpha", "beta"])]);
    let (refused_proc, refused_endpoint) = scripted_daemon_hearing(
        &refused_env,
        "sdk-rust/run/sdk-handlers-hello-refused.json",
        &refused_hello,
    );
    let refused_connect = runtime.block_on(async {
        ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &Network::Os,
            &Endpoint::Daemon(refused_endpoint),
            refused_hello,
        )
        .await
        .unwrap_err()
    });
    let refused_success = refused_proc.child().wait().unwrap().success();

    let main_env = TestEnv::new();
    let main_hello = hello_with_handlers(&[
        ("extract", &["custom"]),
        ("notification", &["ops"]),
        ("proxy", &["corp"]),
    ]);
    let (main_proc, main_endpoint) =
        scripted_daemon_hearing(&main_env, "sdk-rust/run/sdk-handlers.json", &main_hello);
    let (detached_err, resume_err, handled_urls, delivered) =
        runtime.block_on(play_main(main_endpoint, main_hello));
    let main_success = main_proc.child().wait().unwrap().success();

    let played = Played {
        refused_connect,
        detached_err,
        resume_err,
        handled_urls,
        delivered,
        main_success,
        refused_success,
    };

    case.check(
        "connect() refuses ambiguous SDK handlers with setting_invalid naming content.extractor",
        || {
            assert_eq!(played.refused_connect.code(), ErrorCode::SETTING_INVALID);
            let details: SettingInvalidDetails = played.refused_connect.details().unwrap();
            assert_eq!(details.key, "content.extractor");
            assert!(played.refused_success, "refused hello script played whole");
        },
    );
    case.check(
        "detached start on a Run using a registered SDK handler fails with detach_unsupported naming content.extractor",
        || {
            assert_eq!(played.detached_err.code(), ErrorCode::DETACH_UNSUPPORTED);
            let details: DetachUnsupportedDetails = played.detached_err.details().unwrap();
            assert_eq!(details.key, "content.extractor");
            assert!(details.fix.contains("content.extractor"), "{details:?}");
        },
    );
    case.check(
        "resuming a Run whose SDK handler is no longer registered fails with setting_invalid before work",
        || {
            assert_eq!(played.resume_err.code(), ErrorCode::SETTING_INVALID);
        },
    );
    case.check(
        "EventStreams dispatch calls inside the awaited future across kinds, preserve GoodfetchError, wrap BoxError, and fail dropped calls as unavailable",
        || {
            assert_eq!(
                played.handled_urls,
                vec![
                    "https://example.test/ok",
                    "https://example.test/gf-err",
                    "https://example.test/boom",
                    "https://example.test/dropped",
                ]
            );
            assert_eq!(played.delivered, vec!["evt-1:Run failed"]);
            assert!(played.main_success, "main sdk-handlers script played whole");
        },
    );
}
