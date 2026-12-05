//! A scope's own settings through the client crate (ADR 0083), with the
//! Scripted engine as the Daemon playing the script the Python SDK plays
//! too: a Run's start, a Session's opening and a page's each send their
//! own typed `Settings`, nested by segment, a duration in whole
//! milliseconds and a cleared setting as null, and a key the scope does not
//! set fails the call before anything is sent, naming where it is set.

use std::time::Duration;

use goodfetch_collie_client::settings::{Settings, browser, checkpoint, content, timeout};
use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime, ErrorCode, blocking};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::connection::HelloParams;
use goodfetch_protocol::page::ExtractorName;
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{SettingNotApplicableDetails, SettingsExplanation};
use goodfetch_test_support::{TestEnv, case_logs};
use serde_json::{Value, json};

use crate::scripted_daemon::{daemon_hello, scripted_daemon, scripted_daemon_hearing};

/// The script's start, Session and page, each with its own settings; the
/// Connection's close aborts the Run.
const SCRIPT: &str = "sdk-python/run/settings-sent-by-scope.json";

#[test]
fn each_scope_sends_its_own_settings_and_a_key_it_does_not_set_is_refused_unsent() {
    let env = TestEnv::new();
    let (process, endpoint) = scripted_daemon(&env, SCRIPT);
    let runtime = goodfetch_test_support::real_time_runtime();
    runtime.block_on(async {
        let (connection, _said) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &Network::Os,
            &Endpoint::Daemon(endpoint),
            daemon_hello(),
        )
        .await
        .unwrap();

        let refused = connection
            .start()
            .settings(Settings::new().set(timeout::RUN, Duration::from_secs(60)))
            .await;
        let run = connection
            .start()
            .settings(
                Settings::new()
                    .set(timeout::NAVIGATION, Duration::from_secs(30))
                    .set(checkpoint::INTERVAL, None),
            )
            .await
            .unwrap();
        let session = run
            .new_session()
            .settings(Settings::new().set(browser::ACCESS_MODE, browser::AccessMode::Stealth))
            .await
            .unwrap();
        let page = session
            .new_page()
            .settings(Settings::new().set(content::EXTRACTOR, ExtractorName::TRAFILATURA))
            .await
            .unwrap();
        connection.close().await.unwrap();
        drop((page, session, run));

        let Err(failure) = &refused else {
            panic!("{refused:?}");
        };
        let details: SettingNotApplicableDetails = failure.details().unwrap();
        assert_eq!(
            (failure.code(), details.key.as_str(), details.fix.as_str()),
            (
                ErrorCode::SETTING_NOT_APPLICABLE,
                "timeout.run",
                "set it in the settings of the connection",
            )
        );
    });
    let status = process.child().wait().unwrap();
    assert!(
        status.success(),
        "the Scripted engine played its script whole"
    );
}

const SESSION_EXPLAIN_KEYS: [&str; 6] = [
    "browser.color_scheme",
    "browser.headless",
    "browser.locale",
    "browser.timezone_id",
    "session.source",
    "timeout.wait",
];

fn session_explain_rows(explanation: &SettingsExplanation) -> Vec<Value> {
    explanation
        .settings
        .iter()
        .map(|setting| {
            json!([
                setting.key,
                setting.value,
                setting.layer,
                setting.origin,
                setting.locked_by,
                setting.yields_to
            ])
        })
        .collect()
}

fn expected_session_explain_rows(path: &str) -> Vec<Value> {
    let source = json!({ "kind": "state_file", "path": path });
    let yields = json!({
        "key": "session.source",
        "value": source,
        "layer": "run",
        "origin": "argument"
    });
    vec![
        json!([
            "browser.color_scheme",
            "dark",
            "run",
            "settings",
            null,
            null
        ]),
        json!([
            "browser.headless",
            true,
            "operator_policy",
            null,
            "operator_policy",
            null
        ]),
        json!(["browser.locale", "fr-FR", "run", "settings", null, yields]),
        json!([
            "browser.timezone_id",
            "Europe/Paris",
            "run",
            "settings",
            null,
            yields
        ]),
        json!(["session.source", source, "run", "argument", null, null]),
        json!(["timeout.wait", 3000, "run", "settings", null, null]),
    ]
}

fn session_explain_hello() -> HelloParams {
    let mut hello = daemon_hello();
    hello.settings = serde_json::from_value(json!({ "timeout": { "wait": 3000 } })).unwrap();
    hello
}

fn run_session_explain_settings() -> Settings {
    Settings::new()
        .set(browser::COLOR_SCHEME, browser::ColorScheme::Light)
        .set(browser::LOCALE, Some("fr-FR".to_owned()))
        .set(browser::TIMEZONE_ID, Some("Europe/Paris".to_owned()))
}

fn session_explain_source() -> SessionSource {
    serde_json::from_value(json!({ "kind": "state_file", "path": "auth.json" })).unwrap()
}

fn play_daemon_session_explain_async(expected: &[Value]) {
    let env = TestEnv::new();
    let (process, endpoint) = scripted_daemon_hearing(
        &env,
        "run/session-settings-explained.json",
        &session_explain_hello(),
    );
    let (explained, after_close) = goodfetch_test_support::real_time_runtime().block_on(async {
        let (connection, _said) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &Network::Os,
            &Endpoint::Daemon(endpoint),
            session_explain_hello(),
        )
        .await
        .unwrap();
        let run = connection
            .start()
            .settings(run_session_explain_settings())
            .await
            .unwrap();
        let session = run
            .new_session()
            .source(Some(session_explain_source()))
            .settings(Settings::new().set(browser::COLOR_SCHEME, browser::ColorScheme::Dark))
            .await
            .unwrap();
        let explained = session
            .explain_settings()
            .keys(SESSION_EXPLAIN_KEYS)
            .await
            .unwrap();
        session.close().await.unwrap();
        let after_close = session
            .explain_settings()
            .keys(SESSION_EXPLAIN_KEYS)
            .await
            .unwrap_err();
        run.finish().await.unwrap();
        connection.close().await.unwrap();
        (explained, after_close)
    });
    assert_eq!(session_explain_rows(&explained), expected);
    assert_eq!(after_close.code(), ErrorCode::CLOSED, "{after_close:?}");
    assert!(
        process.child().wait().unwrap().success(),
        "the Scripted engine played its script whole (async)"
    );
}

fn play_daemon_session_explain_blocking(expected: &[Value]) {
    let env = TestEnv::new();
    let (process, endpoint) = scripted_daemon_hearing(
        &env,
        "run/session-settings-explained.json",
        &session_explain_hello(),
    );
    let one = std::num::NonZeroUsize::MIN;
    let owned = goodfetch_runtime::named(goodfetch_runtime::Threads {
        workers: Some(one),
        blocking: one,
    })
    .unwrap();
    let (opened, _said) = goodfetch_test_support::real_time_runtime()
        .block_on(ClientConnection::open(
            ConnectionRuntime::owned(owned),
            &Network::Os,
            &Endpoint::Daemon(endpoint),
            session_explain_hello(),
        ))
        .unwrap();
    let connection = blocking::ClientConnection::from(opened);
    let run = connection
        .start()
        .settings(run_session_explain_settings())
        .send()
        .unwrap();
    let session = run
        .new_session()
        .source(Some(session_explain_source()))
        .settings(Settings::new().set(browser::COLOR_SCHEME, browser::ColorScheme::Dark))
        .send()
        .unwrap();
    let explained = session
        .explain_settings()
        .keys(SESSION_EXPLAIN_KEYS)
        .send()
        .unwrap();
    session.close().send().unwrap();
    let after_close = session
        .explain_settings()
        .keys(SESSION_EXPLAIN_KEYS)
        .send()
        .unwrap_err();
    run.finish().send().unwrap();
    connection.close().unwrap();

    assert_eq!(session_explain_rows(&explained), expected);
    assert_eq!(after_close.code(), ErrorCode::CLOSED, "{after_close:?}");
    assert!(
        process.child().wait().unwrap().success(),
        "the Scripted engine played its script whole (blocking)"
    );
}

/// The `session-settings-explained` client conformance case in Rust's `daemon`
/// mode, exercised both async and through `blocking`: Session
/// `explain_settings()` reports value, layer, origin, `locked_by`, and
/// `yields_to` naming the identity-fixing setting, and refuses calls with
/// `closed` once the Session closes (ADR 0083; issue #3082).
/// Covers: story:11-74
#[test]
fn session_explain_settings_reports_value_layer_origin_lock_and_yields_to_on_daemon() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "session-settings-explained",
        RustMode::Daemon,
    )
    .unwrap();
    let expected = expected_session_explain_rows("auth.json");
    play_daemon_session_explain_async(&expected);
    play_daemon_session_explain_blocking(&expected);
}
