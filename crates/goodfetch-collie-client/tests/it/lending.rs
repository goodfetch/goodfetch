//! Page lending (`page.lend()`, `CdpEndpoint`, `blocking::CdpEndpoint`)
//! through the Rust client crate (ADRs 0067, 0078, 0081 and 0089; issue #1323):
//! plays the `page-lend-endpoint` client conformance case against the Scripted
//! engine both as a local Daemon (`socket`) and as an Exposed Daemon
//! (`websocket`), verifying identical behavior, cheap `Clone`, redacted
//! `Debug`, idempotent `close()`, `session_reserved`, `capability_unavailable`
//! on Firefox/WebKit, and every `attach_ended` reason (`closed`, `lease`,
//! `page_closed`, `run_ended`, plus an unknown open reason).

use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{
    AttachEndReason, AttachEndedDetails, ClientConnection, ConnectionRuntime, Error, ErrorCode,
    SessionReservedDetails, blocking,
};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::catalog::ErrorGroup;
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::settings::session_source::{BrowserName, SessionSource};
use goodfetch_protocol::settings::{CapabilityUnavailableDetails, SettingsLayer};
use goodfetch_test_support::{TestEnv, case_logs, engine_script};
use serde_json::Value;

use crate::scripted_daemon::{daemon_hello, scripted_daemon, ws_scripted_daemon};
use crate::start::failure;

const CANARY_TOKEN: &str = "lend-token-canary-9c3a7e1f2b4d";

struct LendPlayOutcome {
    url: String,
    auth_header: String,
    debug_repr: String,
    cloned_debug_repr: String,
    reserved: Error,
    firefox: Error,
    webkit: Error,
    attach_ended: Vec<Error>,
}

async fn play_lend(endpoint: Endpoint) -> LendPlayOutcome {
    let (connection, _said) = ClientConnection::open(
        ConnectionRuntime::driven(tokio::runtime::Handle::current()),
        &Network::Os,
        &endpoint,
        daemon_hello(),
    )
    .await
    .unwrap();

    let run = connection.start().await.unwrap();
    let page = run.new_page().await.unwrap();

    let lent = page.lend().await.unwrap();
    let cloned = lent.clone();
    assert_eq!(lent.id(), cloned.id());
    assert_eq!(lent.url(), cloned.url());
    assert_eq!(lent.headers(), cloned.headers());

    let url = lent.url().to_owned();
    let auth_header = lent
        .headers()
        .get("Authorization")
        .cloned()
        .unwrap_or_default();
    let debug_repr = format!("{lent:?}");
    let cloned_debug_repr = format!("{cloned:?}");

    let reserved = failure(page.lend().await);

    // Closing via one clone and then via the other must send `cdp_endpoint.close` only once.
    lent.close().await.unwrap();
    cloned.close().await.unwrap();

    let ff_session = run
        .new_session()
        .source(Some(SessionSource::InstalledBrowser {
            browser: BrowserName::Firefox,
            chromium_profile: None,
            domains: Vec::new(),
            path: None,
            executable: None,
        }))
        .await
        .unwrap();
    let ff_page = ff_session.new_page().await.unwrap();
    let firefox = failure(ff_page.lend().await);

    let wk_session = run
        .new_session()
        .source(Some(SessionSource::InstalledBrowser {
            browser: BrowserName::Safari,
            chromium_profile: None,
            domains: Vec::new(),
            path: None,
            executable: None,
        }))
        .await
        .unwrap();
    let wk_page = wk_session.new_page().await.unwrap();
    let webkit = failure(wk_page.lend().await);

    let mut attach_ended = Vec::new();
    for _ in 0..5 {
        attach_ended.push(failure(page.lend().await));
    }

    run.finish().await.unwrap();
    connection.close().await.unwrap();
    drop((ff_session, ff_page, wk_session, wk_page, page));

    LendPlayOutcome {
        url,
        auth_header,
        debug_repr,
        cloned_debug_repr,
        reserved,
        firefox,
        webkit,
        attach_ended,
    }
}

fn assert_capability_unavailable(error: &Error, expected_kind: &str) {
    assert_eq!(
        (error.code(), error.group(), error.retryable()),
        (
            ErrorCode::CAPABILITY_UNAVAILABLE,
            ErrorGroup::Unavailable,
            false
        )
    );
    let details: CapabilityUnavailableDetails = error.details().unwrap();
    assert_eq!(details.key, "page.lend");
    assert_eq!(details.layer, SettingsLayer::Run);
    assert_eq!(details.kind, expected_kind);
}

fn assert_outcome(outcome: &LendPlayOutcome) {
    assert_eq!(
        outcome.url,
        "ws://127.0.0.1:49152/devtools/browser/page-1.lend-1"
    );
    assert!(
        !outcome.url.contains(CANARY_TOKEN),
        "token must never appear in the endpoint URL: {}",
        outcome.url
    );
    assert_eq!(outcome.auth_header, format!("Bearer {CANARY_TOKEN}"));
    assert!(
        !outcome.debug_repr.contains(CANARY_TOKEN),
        "Debug output must redact headers: {}",
        outcome.debug_repr
    );
    assert!(
        !outcome.cloned_debug_repr.contains(CANARY_TOKEN),
        "Cloned Debug output must redact headers: {}",
        outcome.cloned_debug_repr
    );

    assert_eq!(
        (
            outcome.reserved.code(),
            outcome.reserved.group(),
            outcome.reserved.retryable(),
        ),
        (ErrorCode::SESSION_RESERVED, ErrorGroup::Refused, false)
    );
    let reserved_details: SessionReservedDetails = outcome.reserved.details().unwrap();
    assert_eq!(
        reserved_details.session_id,
        SessionId("session-1".to_owned())
    );

    assert_capability_unavailable(&outcome.firefox, "firefox");
    assert_capability_unavailable(&outcome.webkit, "webkit");

    assert_eq!(outcome.attach_ended.len(), 5);
    let expected = [
        ("closed", Some(AttachEndReason::Closed), None),
        ("lease", Some(AttachEndReason::Lease), Some("wi-1")),
        ("page_closed", Some(AttachEndReason::PageClosed), None),
        ("run_ended", Some(AttachEndReason::RunEnded), None),
        ("future_reason", None, None),
    ];
    for (error, (wire, known, expected_wid)) in outcome.attach_ended.iter().zip(expected) {
        assert_eq!(
            (error.code(), error.group(), error.retryable()),
            (ErrorCode::ATTACH_ENDED, ErrorGroup::Refused, false),
            "unexpected attach_ended error for {wire}: {error:?}"
        );
        let details: AttachEndedDetails = error.details().unwrap();
        assert_eq!(details.reason.as_str(), wire);
        if let Some(known_reason) = known {
            assert_eq!(details.reason, known_reason);
        }
        assert_eq!(details.work_item_id.as_deref(), expected_wid);
    }
}

/// The `page-lend-endpoint` client conformance case (ADR 0089, #1323), played
/// against the Scripted engine as both a local Daemon (`socket`) and an
/// Exposed Daemon (`websocket`), plus the blocking `blocking::CdpEndpoint`
/// twin.
///
/// Covers: `story:11-138`, `story:11-141`, `story:11-142`, `story:11-143`, `story:11-146`, `operation:page.lend`, `operation:cdp_endpoint.close`, `error:session_reserved`, `error:attach_ended`, `error:capability_unavailable`
#[test]
fn page_lend_behaves_identically_through_daemon_and_exposed_daemon() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "page-lend-endpoint",
        RustMode::Daemon,
    )
    .unwrap();

    // 1. Local Daemon over Unix socket.
    let daemon_env = TestEnv::new();
    let (daemon_proc, daemon_endpoint) = scripted_daemon(&daemon_env, "run/page-lend.json");
    let daemon_outcome = goodfetch_test_support::real_time_runtime()
        .block_on(play_lend(Endpoint::Daemon(daemon_endpoint)));
    assert_outcome(&daemon_outcome);
    assert!(
        daemon_proc.child().wait().unwrap().success(),
        "local Scripted Daemon played its script whole"
    );

    // 2. Exposed Daemon over WebSocket (behaves identically).
    let exposed_env = TestEnv::new();
    #[expect(
        clippy::disallowed_methods,
        reason = "reads fixture script before async runtime starts"
    )]
    let mut script: Value =
        serde_json::from_slice(&std::fs::read(engine_script("run/page-lend.json")).unwrap())
            .unwrap();
    script["steps"][0]["expect"]["params"] = serde_json::to_value(daemon_hello()).unwrap();
    let (exposed_proc, exposed_endpoint, _ws_url) =
        ws_scripted_daemon(&exposed_env, "page-lend-exposed.json", &script);
    let exposed_outcome =
        goodfetch_test_support::real_time_runtime().block_on(play_lend(exposed_endpoint));
    assert_outcome(&exposed_outcome);
    assert!(
        exposed_proc.child().wait().unwrap().success(),
        "Exposed Scripted Daemon played its script whole"
    );

    // 3. Blocking `blocking::CdpEndpoint` twin (`Clone`, redacted `Debug`, idempotent `close()`).
    let blocking_env = TestEnv::new();
    let (blocking_proc, blocking_endpoint) = scripted_daemon(&blocking_env, "run/page-lend.json");
    let one = std::num::NonZeroUsize::MIN;
    let owned = goodfetch_runtime::named(goodfetch_runtime::Threads {
        workers: Some(one),
        blocking: one,
    })
    .unwrap();
    let (async_conn, _said) = goodfetch_test_support::real_time_runtime()
        .block_on(ClientConnection::open(
            ConnectionRuntime::owned(owned),
            &Network::Os,
            &Endpoint::Daemon(blocking_endpoint),
            daemon_hello(),
        ))
        .unwrap();
    let blocking_conn = blocking::ClientConnection::from(async_conn);
    let run = blocking_conn.start().send().unwrap();
    let page = run.new_page().send().unwrap();
    let lent = page.lend().send().unwrap();
    let lent_clone = lent.clone();
    assert_eq!(lent.id(), lent_clone.id());
    assert!(!lent.url().contains(CANARY_TOKEN));
    assert_eq!(
        lent.headers().get("Authorization").map(String::as_str),
        Some("Bearer lend-token-canary-9c3a7e1f2b4d")
    );
    assert!(!format!("{lent:?}").contains(CANARY_TOKEN));
    let _reserved = failure(page.lend().send());
    lent.close().send().unwrap();
    lent_clone.close().send().unwrap();

    let ff = run
        .new_session()
        .source(Some(SessionSource::InstalledBrowser {
            browser: BrowserName::Firefox,
            chromium_profile: None,
            domains: Vec::new(),
            path: None,
            executable: None,
        }))
        .send()
        .unwrap();
    let ff_page = ff.new_page().send().unwrap();
    assert_eq!(
        failure(ff_page.lend().send()).code(),
        ErrorCode::CAPABILITY_UNAVAILABLE
    );
    let wk = run
        .new_session()
        .source(Some(SessionSource::InstalledBrowser {
            browser: BrowserName::Safari,
            chromium_profile: None,
            domains: Vec::new(),
            path: None,
            executable: None,
        }))
        .send()
        .unwrap();
    let wk_page = wk.new_page().send().unwrap();
    assert_eq!(
        failure(wk_page.lend().send()).code(),
        ErrorCode::CAPABILITY_UNAVAILABLE
    );
    for _ in 0..5 {
        assert_eq!(failure(page.lend().send()).code(), ErrorCode::ATTACH_ENDED);
    }
    run.finish().send().unwrap();
    blocking_conn.close().unwrap();
    drop((ff, ff_page, wk, wk_page, page));
    assert!(
        blocking_proc.child().wait().unwrap().success(),
        "blocking Scripted Daemon played its script whole"
    );
}
