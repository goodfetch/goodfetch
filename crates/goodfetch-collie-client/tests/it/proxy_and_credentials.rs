//! One proxy per Session and basic-auth credentials as settings (ADRs 0088 and
//! 0092; issue 1322): the `session-proxy-and-http-credentials` client
//! conformance case played against the Scripted engine as a Daemon.
//! TypeScript's `proxy-and-credentials.test.ts` and Python's
//! `test_proxy_and_credentials.py` are its twins.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use goodfetch_collie_client::settings::{Settings, proxy, session};
use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime, Error, ErrorCode};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::catalog::ErrorGroup;
use goodfetch_protocol::connection::DaemonEndpoint;
use goodfetch_protocol::settings::http_credentials::HttpCredential;
use goodfetch_protocol::settings::{SettingInvalidDetails, SettingLockedDetails, SettingsLayer};
use goodfetch_test_support::{TestEnv, case_logs};

use crate::scripted_daemon::{daemon_hello, scripted_daemon};
use crate::start::failure;

const CANARY_SENTINEL: &str = "gf-secret-canary-not-on-wire-1322";

struct Outcomes {
    empty_domains: Error,
    locked_proxy: Error,
    locked_credentials: Error,
}

async fn play(endpoint: DaemonEndpoint) -> Outcomes {
    let (connection, _said) = ClientConnection::open(
        ConnectionRuntime::driven(tokio::runtime::Handle::current()),
        &Network::Os,
        &Endpoint::Daemon(endpoint),
        daemon_hello(),
    )
    .await
    .unwrap();

    let run = connection.start().await.unwrap();
    let proxied = run
        .new_session()
        .settings(
            Settings::new()
                .set(
                    proxy::SERVER,
                    Some("http://proxy.example.test:3128".to_owned()),
                )
                .set(proxy::BYPASS, Some("scope.test, .internal.test".to_owned()))
                .set(proxy::USERNAME, Some("proxy-user".to_owned()))
                .set(proxy::PASSWORD, Some("env:PROXY_PASS_REF".to_owned()))
                .set(
                    session::HTTP_CREDENTIALS,
                    vec![HttpCredential {
                        username: "alice".to_owned(),
                        password: "env:BASIC_PASS_REF".to_owned(),
                        domains: vec!["statuses.test".to_owned()],
                    }],
                ),
        )
        .await
        .unwrap();

    let empty_domains = failure(
        run.new_session()
            .settings(Settings::new().set(
                session::HTTP_CREDENTIALS,
                vec![HttpCredential {
                    username: "alice".to_owned(),
                    password: "env:BASIC_PASS_REF".to_owned(),
                    domains: vec![],
                }],
            ))
            .await,
    );

    let locked_proxy = failure(
        run.new_session()
            .settings(Settings::new().set(
                proxy::SERVER,
                Some("http://proxy.example.test:3128".to_owned()),
            ))
            .await,
    );

    let locked_credentials = failure(
        run.new_session()
            .settings(Settings::new().set(
                session::HTTP_CREDENTIALS,
                vec![HttpCredential {
                    username: "alice".to_owned(),
                    password: "env:BASIC_PASS_REF".to_owned(),
                    domains: vec!["statuses.test".to_owned()],
                }],
            ))
            .await,
    );

    run.finish().await.unwrap();
    connection.close().await.unwrap();
    drop(proxied);

    Outcomes {
        empty_domains,
        locked_proxy,
        locked_credentials,
    }
}

/// The `session-proxy-and-http-credentials` client conformance case, played by
/// the Scripted engine's Daemon: `proxy.server`/`bypass`/`username`/`password`
/// and `session.http_credentials` serialize in their wire shapes, empty
/// `domains` fails `setting_invalid`, model-client attempts to set
/// `proxy.server` or `session.http_credentials` fail `setting_locked`, and no
/// password canary leaks into errors or Debug representations.
///
/// Covers: story:11-103, setting:proxy.server, setting:proxy.bypass, setting:proxy.username, setting:proxy.password, setting:session.http_credentials, error:setting_locked, error:setting_invalid
#[test]
fn session_proxy_and_http_credentials() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "session-proxy-and-http-credentials",
        RustMode::Daemon,
    )
    .unwrap();
    let env = TestEnv::new();
    let (process, endpoint) = scripted_daemon(&env, "run/session-proxy-and-http-credentials.json");
    let outcomes = goodfetch_test_support::real_time_runtime().block_on(play(endpoint));

    assert_eq!(
        (
            outcomes.empty_domains.code(),
            outcomes.empty_domains.group(),
            outcomes.empty_domains.retryable(),
        ),
        (ErrorCode::SETTING_INVALID, ErrorGroup::Program, false)
    );
    let invalid = outcomes
        .empty_domains
        .details::<SettingInvalidDetails>()
        .expect("setting_invalid carries typed details");
    assert_eq!(invalid.key, "session.http_credentials");
    assert_eq!(invalid.layer, Some(SettingsLayer::Run));

    for (error, expected_key) in [
        (&outcomes.locked_proxy, "proxy.server"),
        (&outcomes.locked_credentials, "session.http_credentials"),
    ] {
        assert_eq!(
            (error.code(), error.group(), error.retryable()),
            (ErrorCode::SETTING_LOCKED, ErrorGroup::Refused, false),
            "{error:?}"
        );
        let locked = error
            .details::<SettingLockedDetails>()
            .expect("setting_locked carries typed details");
        assert_eq!(locked.key, expected_key);
        assert_eq!(locked.layer, SettingsLayer::Run);
    }

    let rendered = format!(
        "{:?} {:?} {:?}",
        outcomes.empty_domains, outcomes.locked_proxy, outcomes.locked_credentials
    );
    assert!(!rendered.contains(CANARY_SENTINEL));

    assert!(
        process.child().wait().unwrap().success(),
        "the Scripted engine played its script whole"
    );
}
