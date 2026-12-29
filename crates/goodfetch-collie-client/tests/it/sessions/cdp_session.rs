//! Raw CDP sessions (`page.new_cdp_session()`, ADRs 0085 and 0099; issue 1304):
//! the `cdp-session-protocol-and-refusals` client conformance case on the
//! Scripted engine as the Daemon, in both async (`CdpSession`, `EventStream`)
//! and blocking (`blocking::CdpSession`, `blocking::EventIter`) APIs.

use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{
    CdpCommandRefusedDetails, CdpSession, ClientConnection, ConnectionRuntime, ErrorCode, blocking,
};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::settings::CapabilityUnavailableDetails;
use goodfetch_test_support::{TestEnv, case_logs};
use serde_json::json;

use crate::scripted_daemon::{daemon_hello, scripted_daemon};
use crate::start::failure;

const SCRIPT: &str = "sdk-rust/page/cdp-session-protocol-and-refusals.json";

/// Compile-time check that async and blocking `CdpSession` handles are cheap
/// clones safe to send and share across threads with no lifetime parameter.
const _: () = {
    const fn assert_handle<T: Clone + Send + Sync + 'static>() {}
    assert_handle::<CdpSession>();
    assert_handle::<blocking::CdpSession>();
};

/// The `cdp-session-protocol-and-refusals` client conformance case on the
/// Scripted engine's Daemon (async API).
/// Covers: `story:11-88`, `event:cdp_session.event`, `error:cdp_command_refused`, `error:capability_unavailable`
#[test]
fn cdp_session_protocol_and_refusals_async() {
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "cdp-session-protocol-and-refusals",
        RustMode::Daemon,
    )
    .unwrap();
    let env = TestEnv::new();
    let (process, endpoint) = scripted_daemon(&env, SCRIPT);
    let runtime = goodfetch_test_support::real_time_runtime();
    let outcome = runtime.block_on(async {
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
        let cdp: CdpSession = page.new_cdp_session().await.unwrap();

        let throttle = cdp
            .send("Emulation.setCPUThrottlingRate")
            .params(json!({ "rate": 4 }))
            .await
            .unwrap();
        let metrics = cdp.send("Page.getLayoutMetrics").await.unwrap();

        let mut frames = cdp.on("Page.frameNavigated");
        let first_event = frames.next().await.unwrap().unwrap();

        let refused = failure(
            cdp.send("Target.closeTarget")
                .params(json!({ "targetId": "TARGET-2" }))
                .await,
        );

        drop(frames);
        cdp.close().await.unwrap();
        // Second close is idempotent and sends nothing on the wire.
        cdp.close().await.unwrap();
        let send_after_close = failure(
            cdp.send("Emulation.setCPUThrottlingRate")
                .params(json!({ "rate": 1 }))
                .await,
        );
        let mut after_close_stream = cdp.on("Page.frameNavigated");
        let on_after_close = failure(after_close_stream.next().await.unwrap());

        let firefox_session = run.new_session().await.unwrap();
        let firefox_page = firefox_session.new_page().await.unwrap();
        let firefox_refused = failure(firefox_page.new_cdp_session().await);

        let webkit_session = run.new_session().await.unwrap();
        let webkit_page = webkit_session.new_page().await.unwrap();
        let webkit_refused = failure(webkit_page.new_cdp_session().await);

        run.finish().await.unwrap();
        connection.close().await.unwrap();
        (
            throttle,
            metrics,
            first_event,
            refused,
            send_after_close,
            on_after_close,
            firefox_refused,
            webkit_refused,
        )
    });
    let status = process.child().wait().unwrap();
    let (
        throttle,
        metrics,
        first_event,
        refused,
        send_after_close,
        on_after_close,
        firefox_refused,
        webkit_refused,
    ) = outcome;

    case.check("the Scripted engine played its script whole", || {
        assert!(status.success(), "scripted daemon exited with {status}");
    });
    case.check(
        "raw CDP commands return JSON values with and without params",
        || {
            assert_eq!(throttle, json!({}));
            assert_eq!(
                metrics,
                json!({ "cssLayoutViewport": { "clientWidth": 1280, "clientHeight": 720 } })
            );
        },
    );
    case.check("on delivers CDP event params as serde_json::Value", || {
        assert_eq!(
            first_event,
            json!({ "frame": { "id": "F1", "url": "https://example.test/one" } })
        );
    });
    case.check("Target.closeTarget raises cdp_command_refused", || {
        assert_eq!(refused.code(), ErrorCode::CDP_COMMAND_REFUSED);
        let details: CdpCommandRefusedDetails = refused.details().unwrap();
        assert_eq!(details.method, "Target.closeTarget");
    });
    case.check("send and on after close raise closed", || {
        assert_eq!(send_after_close.code(), ErrorCode::CLOSED);
        assert_eq!(on_after_close.code(), ErrorCode::CLOSED);
    });
    case.check("Firefox and WebKit raise capability_unavailable", || {
        assert_eq!(firefox_refused.code(), ErrorCode::CAPABILITY_UNAVAILABLE);
        let ff: CapabilityUnavailableDetails = firefox_refused.details().unwrap();
        assert_eq!(ff.kind, "firefox");
        assert_eq!(webkit_refused.code(), ErrorCode::CAPABILITY_UNAVAILABLE);
        let wk: CapabilityUnavailableDetails = webkit_refused.details().unwrap();
        assert_eq!(wk.kind, "webkit");
    });
}

/// The same `cdp-session-protocol-and-refusals` conformance case through the
/// blocking API (`blocking::CdpSession` and `blocking::EventIter`).
/// Covers: `story:11-88`, `event:cdp_session.event`, `error:cdp_command_refused`, `error:capability_unavailable`
#[test]
fn cdp_session_protocol_and_refusals_blocking() {
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "cdp-session-protocol-and-refusals",
        RustMode::Daemon,
    )
    .unwrap();
    let env = TestEnv::new();
    let (process, endpoint) = scripted_daemon(&env, SCRIPT);
    let one = std::num::NonZeroUsize::MIN;
    let owned = goodfetch_runtime::named(goodfetch_runtime::Threads {
        workers: Some(one),
        blocking: one,
    })
    .unwrap();
    let (connection, _said) = goodfetch_test_support::real_time_runtime()
        .block_on(ClientConnection::open(
            ConnectionRuntime::owned(owned),
            &Network::Os,
            &Endpoint::Daemon(endpoint),
            daemon_hello(),
        ))
        .unwrap();
    let connection = blocking::ClientConnection::from(connection);
    let run = connection.start().send().unwrap();
    let page = run.new_page().send().unwrap();
    let cdp: blocking::CdpSession = page.new_cdp_session().send().unwrap();

    let throttle = cdp
        .send("Emulation.setCPUThrottlingRate")
        .params(json!({ "rate": 4 }))
        .send()
        .unwrap();
    let metrics = cdp.send("Page.getLayoutMetrics").send().unwrap();

    let mut frames = cdp.on("Page.frameNavigated");
    let first_event = frames.next().unwrap().unwrap();

    let refused = failure(
        cdp.send("Target.closeTarget")
            .params(json!({ "targetId": "TARGET-2" }))
            .send(),
    );

    drop(frames);
    cdp.close().send().unwrap();
    cdp.close().send().unwrap();
    let send_after_close = failure(
        cdp.send("Emulation.setCPUThrottlingRate")
            .params(json!({ "rate": 1 }))
            .send(),
    );
    let on_after_close = failure(cdp.on("Page.frameNavigated").next().unwrap());

    let firefox_session = run.new_session().send().unwrap();
    let firefox_page = firefox_session.new_page().send().unwrap();
    let firefox_refused = failure(firefox_page.new_cdp_session().send());

    let webkit_session = run.new_session().send().unwrap();
    let webkit_page = webkit_session.new_page().send().unwrap();
    let webkit_refused = failure(webkit_page.new_cdp_session().send());

    run.finish().send().unwrap();
    connection.close().unwrap();
    let status = process.child().wait().unwrap();

    case.check("the Scripted engine played its script whole", || {
        assert!(status.success(), "scripted daemon exited with {status}");
    });
    case.check("blocking send and on round-trip JSON values", || {
        assert_eq!(throttle, json!({}));
        assert_eq!(
            metrics,
            json!({ "cssLayoutViewport": { "clientWidth": 1280, "clientHeight": 720 } })
        );
        assert_eq!(
            first_event,
            json!({ "frame": { "id": "F1", "url": "https://example.test/one" } })
        );
    });
    case.check(
        "blocking refusals and close-after-close match async",
        || {
            assert_eq!(refused.code(), ErrorCode::CDP_COMMAND_REFUSED);
            assert_eq!(send_after_close.code(), ErrorCode::CLOSED);
            assert_eq!(on_after_close.code(), ErrorCode::CLOSED);
            assert_eq!(firefox_refused.code(), ErrorCode::CAPABILITY_UNAVAILABLE);
            assert_eq!(webkit_refused.code(), ErrorCode::CAPABILITY_UNAVAILABLE);
        },
    );
}
