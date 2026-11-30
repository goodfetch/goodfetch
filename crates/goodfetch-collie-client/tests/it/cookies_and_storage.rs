//! Cookies and page Web Storage in the SDKs only (ADRs 0011, 0092 and 0099;
//! issue 1317): the `cookies-and-page-storage-sdk-only` client conformance case
//! played against the Scripted engine as a Daemon. TypeScript's
//! `cookies-and-storage.test.ts` and Python's `test_cookies_and_storage.py` are
//! its twins.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime, Error, ErrorCode};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::catalog::ErrorGroup;
use goodfetch_protocol::connection::DaemonEndpoint;
use goodfetch_protocol::page::session::DomainNotAllowedDetails;
use goodfetch_protocol::page::storage::{
    Cookie, CookieSameSite, NewCookie, PageStorageResult, WebStorageAction,
};
use goodfetch_protocol::settings::session_source::{BrowserName, SessionSource};
use goodfetch_test_support::{TestEnv, case_logs};

use crate::scripted_daemon::{daemon_hello, scripted_daemon};
use crate::start::failure;

/// 2027-06-15T12:30:00Z as a `SystemTime`.
fn persistent_expiry() -> SystemTime {
    // 2027-06-15T12:30:00Z = 30_217_710 minutes since Unix epoch.
    UNIX_EPOCH + Duration::from_mins(30_217_710)
}

struct Outcomes {
    cookies: Vec<Cookie>,
    local_get: PageStorageResult,
    local_items: PageStorageResult,
    session_items: PageStorageResult,
    domain_refused: Error,
}

#[expect(
    clippy::too_many_lines,
    reason = "single end-to-end conformance play walks cookie add/read/clear, Web Storage actions, and domain refusal in script order"
)]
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
    let session = run.new_session().source(None).await.unwrap();
    session
        .add_cookies(vec![
            NewCookie {
                name: "session_tok".to_owned(),
                value: "ephemeral".to_owned(),
                url: None,
                domain: Some("scope.test".to_owned()),
                path: Some("/".to_owned()),
                expires: None,
                http_only: Some(false),
                secure: Some(false),
                same_site: Some(CookieSameSite::Lax),
            },
            NewCookie {
                name: "persistent_tok".to_owned(),
                value: "kept".to_owned(),
                url: None,
                domain: Some("scope.test".to_owned()),
                path: Some("/".to_owned()),
                expires: Some(persistent_expiry()),
                http_only: Some(true),
                secure: Some(false),
                same_site: Some(CookieSameSite::Strict),
            },
        ])
        .await
        .unwrap();

    let cookies = session
        .cookies()
        .urls(vec!["https://scope.test/".to_owned()])
        .await
        .unwrap();
    session
        .clear_cookies()
        .name("session_tok")
        .domain("scope.test")
        .path("/")
        .await
        .unwrap();

    let page = session.new_page().await.unwrap();
    page.local_storage(WebStorageAction::SetItem {
        key: "theme".to_owned(),
        value: "dark".to_owned(),
    })
    .await
    .unwrap();
    let local_get = page
        .local_storage(WebStorageAction::GetItem {
            key: "theme".to_owned(),
        })
        .await
        .unwrap()
        .into_inner();
    let local_items = page
        .local_storage(WebStorageAction::Items)
        .await
        .unwrap()
        .into_inner();
    page.local_storage(WebStorageAction::RemoveItem {
        key: "theme".to_owned(),
    })
    .await
    .unwrap();
    page.local_storage(WebStorageAction::Clear).await.unwrap();

    page.session_storage(WebStorageAction::SetItem {
        key: "tab_step".to_owned(),
        value: "2".to_owned(),
    })
    .await
    .unwrap();
    let session_items = page
        .session_storage(WebStorageAction::Items)
        .await
        .unwrap()
        .into_inner();
    page.session_storage(WebStorageAction::Clear).await.unwrap();

    let bound = run
        .new_session()
        .source(Some(SessionSource::ProfileDirectory {
            path: "/tmp/chrome-profile".to_owned(),
            browser: BrowserName::Chromium,
            chromium_profile: None,
            domains: vec!["scope.test".to_owned()],
        }))
        .await
        .unwrap();
    let domain_refused = failure(
        bound
            .add_cookies(vec![NewCookie {
                name: "foreign".to_owned(),
                value: "blocked".to_owned(),
                url: None,
                domain: Some("other.test".to_owned()),
                path: Some("/".to_owned()),
                expires: None,
                http_only: None,
                secure: None,
                same_site: None,
            }])
            .await,
    );

    run.finish().await.unwrap();
    connection.close().await.unwrap();
    drop((page, session, bound));

    Outcomes {
        cookies,
        local_get,
        local_items,
        session_items,
        domain_refused,
    }
}

/// The `cookies-and-page-storage-sdk-only` client conformance case, played by
/// the Scripted engine's Daemon: session cookies decode `expires: None`,
/// persistent cookies decode `Some(SystemTime)`, `local_storage` and
/// `session_storage` round-trip every action, and a cookie outside a bound
/// source's `domains` fails with `domain_not_allowed`.
///
/// Covers: story:11-100, operation:session.cookies, operation:session.add_cookies, operation:session.clear_cookies, operation:page.local_storage, operation:page.session_storage, error:domain_not_allowed
#[test]
fn cookies_and_page_storage_sdk_only() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "cookies-and-page-storage-sdk-only",
        RustMode::Daemon,
    )
    .unwrap();
    let env = TestEnv::new();
    let (process, endpoint) =
        scripted_daemon(&env, "sdk-rust/run/cookies-and-page-storage-sdk-only.json");
    let outcomes = goodfetch_test_support::real_time_runtime().block_on(play(endpoint));

    assert_eq!(outcomes.cookies.len(), 2);
    assert_eq!(outcomes.cookies[0].name, "session_tok");
    assert_eq!(outcomes.cookies[0].expires, None);
    assert_eq!(outcomes.cookies[1].name, "persistent_tok");
    assert_eq!(outcomes.cookies[1].expires, Some(persistent_expiry()));

    assert_eq!(
        outcomes.local_get,
        PageStorageResult::Item {
            value: Some("dark".to_owned())
        }
    );
    match &outcomes.local_items {
        PageStorageResult::Items { items } => {
            assert_eq!(items.get("theme").map(String::as_str), Some("dark"));
        }
        other => panic!("expected local_storage Items, got {other:?}"),
    }
    match &outcomes.session_items {
        PageStorageResult::Items { items } => {
            assert_eq!(items.get("tab_step").map(String::as_str), Some("2"));
        }
        other => panic!("expected session_storage Items, got {other:?}"),
    }

    assert_eq!(
        (
            outcomes.domain_refused.code(),
            outcomes.domain_refused.group(),
            outcomes.domain_refused.retryable(),
        ),
        (ErrorCode::DOMAIN_NOT_ALLOWED, ErrorGroup::Refused, false)
    );
    let details = outcomes
        .domain_refused
        .details::<DomainNotAllowedDetails>()
        .expect("domain_not_allowed carries typed details");
    assert_eq!(details.domain, "other.test");
    assert_eq!(details.allowed, vec!["scope.test"]);

    assert!(
        process.child().wait().unwrap().success(),
        "the Scripted engine played its script whole"
    );
}
