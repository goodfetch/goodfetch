//! Human pause and its endings through the client crate (ADRs 0080, 0092 and
//! 0113; issue 1313): the corpus's script of the `human-pause-and-endings`
//! client conformance case, played with the Scripted engine as the Daemon in
//! both async and `blocking` faces. A pause resolved by a person outlasts
//! `timeout.action` while enclosing clocks are stopped so following reads and
//! clicks succeed; a visible-selector `PauseUntil` derived from a plain
//! `Locator` (both async and blocking) resolves by condition with `timeout:
//! null` while semantic, chained, and empty locators are refused locally before
//! anything is sent; a decline carries `person` and `note`; a pause timeout
//! names `timeout.human_pause`; and closing the page or quitting the browser
//! raises `call_cancelled` with `by: "browser"`, never `human_pause_declined`.

use std::time::Duration;

use goodfetch_collie_client::settings::{Settings, timeout};
use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{
    Answer, AriaRole, CallCancelledDetails, CancelledBy, ClientConnection, ClosedValue,
    ConnectionRuntime, DeadlineExceededDetails, Error, ErrorCode, HumanPauseDeclinedDetails,
    HumanPauseResult, PauseResolvedBy, PauseUntil, RoleOptions, UrlMatcher, WaitedFor, blocking,
};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::catalog::ErrorGroup;
use goodfetch_protocol::settings::{SettingLimit, SettingsLayer};
use goodfetch_test_support::{TestEnv, case_logs};
use serde_json::{Value, json};

use crate::scripted_daemon::{daemon_hello, scripted_daemon};
use crate::start::{code_group_retryable, failure};

/// The Rust Daemon script for the `human-pause-and-endings` conformance case.
const SCRIPT: &str = "sdk-rust/run/human-pause-and-endings.json";

struct Played {
    by_person: Answer<HumanPauseResult>,
    title: Option<Value>,
    by_condition: Answer<HumanPauseResult>,
    declined: Error,
    timed_out: Error,
    page_closed: Error,
    browser_closed: Error,
    refused_role: Error,
    refused_chained: Error,
    refused_empty: Error,
    refused_owned: Error,
}

fn pause_run_settings() -> Settings {
    Settings::new()
        .set(timeout::ACTION, Duration::from_secs(1))
        .set(timeout::HUMAN_PAUSE, Duration::from_secs(5))
}

fn assert_refused_locator(error: &Error) {
    assert_eq!(error.code().as_str(), "invalid_params", "{error:?}");
    assert_eq!(error.group(), ErrorGroup::Program, "{error:?}");
    assert!(!error.retryable(), "{error:?}");
    assert_eq!(error.operation(), Some("page.pause"), "{error:?}");
    assert!(error.fix().is_some(), "{error:?}");
}

fn assert_played(played: &Played) {
    assert_eq!(played.by_person.resolved_by, PauseResolvedBy::Person);
    assert_eq!(played.by_person.person.as_deref(), Some("alice"));
    assert_eq!(played.by_person.waited, 5000);
    assert_eq!(played.by_person.waited_duration(), Duration::from_secs(5));
    assert_eq!(played.title, Some(json!("Dashboard")));

    assert_eq!(played.by_condition.resolved_by, PauseResolvedBy::Condition);
    assert_eq!(played.by_condition.person, None);
    assert_eq!(played.by_condition.waited, 1200);
    assert_eq!(
        played.by_condition.waited_duration(),
        Duration::from_millis(1200)
    );

    assert_refused_locator(&played.refused_role);
    assert_refused_locator(&played.refused_chained);
    assert_refused_locator(&played.refused_empty);
    assert_refused_locator(&played.refused_owned);

    assert_eq!(
        code_group_retryable(&played.declined),
        (ErrorCode::HUMAN_PAUSE_DECLINED, ErrorGroup::Refused, false)
    );
    assert_eq!(
        played
            .declined
            .details::<HumanPauseDeclinedDetails>()
            .unwrap(),
        HumanPauseDeclinedDetails {
            person: Some("alice".to_owned()),
            note: Some("wrong account".to_owned()),
        }
    );

    assert_eq!(
        code_group_retryable(&played.timed_out),
        (
            ErrorCode::DEADLINE_EXCEEDED,
            ErrorGroup::DeadlineExceeded,
            true,
        )
    );
    let expected_limit = SettingLimit {
        key: "timeout.human_pause".to_owned(),
        value: json!(5000),
        layer: SettingsLayer::Run,
        origin: None,
    };
    assert_eq!(played.timed_out.limit(), Some(expected_limit.clone()));
    assert_eq!(
        played
            .timed_out
            .details::<DeadlineExceededDetails>()
            .unwrap(),
        DeadlineExceededDetails {
            limit: expected_limit,
            elapsed: 5000,
            waited_for: WaitedFor::ANSWER,
            ended_by: None,
            observed: None,
        }
    );

    assert_eq!(
        code_group_retryable(&played.page_closed),
        (ErrorCode::CALL_CANCELLED, ErrorGroup::Unavailable, false)
    );
    assert_ne!(played.page_closed.code(), ErrorCode::HUMAN_PAUSE_DECLINED);
    assert_eq!(
        played
            .page_closed
            .details::<CallCancelledDetails>()
            .unwrap(),
        CallCancelledDetails {
            by: CancelledBy::Browser,
            closed: Some(ClosedValue::Page),
            person: None,
        }
    );

    assert_eq!(
        code_group_retryable(&played.browser_closed),
        (ErrorCode::CALL_CANCELLED, ErrorGroup::Unavailable, false)
    );
    assert_ne!(
        played.browser_closed.code(),
        ErrorCode::HUMAN_PAUSE_DECLINED
    );
    assert_eq!(
        played
            .browser_closed
            .details::<CallCancelledDetails>()
            .unwrap(),
        CallCancelledDetails {
            by: CancelledBy::Browser,
            closed: Some(ClosedValue::Browser),
            person: None,
        }
    );
}

fn play_daemon_human_pause_async() {
    let env = TestEnv::new();
    let (process, endpoint) = scripted_daemon(&env, SCRIPT);
    let played = goodfetch_test_support::real_time_runtime().block_on(async {
        let (connection, _said) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &Network::Os,
            &Endpoint::Daemon(endpoint),
            daemon_hello(),
        )
        .await
        .unwrap();

        let run = connection
            .start()
            .settings(pause_run_settings())
            .await
            .unwrap();
        let page = run.new_page().await.unwrap();

        let by_person = page
            .pause()
            .reason("Complete MFA in the browser")
            .until(PauseUntil::Url {
                url: UrlMatcher::Glob {
                    pattern: "**/dashboard**".to_owned(),
                },
            })
            .timeout(Duration::from_secs(30))
            .await
            .unwrap();
        let title = page.evaluate("() => document.title").await.unwrap();
        page.locator("#continue").click().await.unwrap();

        let ready = page.locator("#dashboard-ready");
        let until_visible = PauseUntil::try_from(&ready).unwrap();
        assert_eq!(
            PauseUntil::try_from(page.locator("#dashboard-ready")).unwrap(),
            until_visible
        );
        let refused_role =
            PauseUntil::try_from(&page.get_by_role(AriaRole::Button, RoleOptions::default()))
                .unwrap_err();
        let refused_chained = PauseUntil::try_from(&page.locator("#form").first()).unwrap_err();
        let refused_empty = PauseUntil::try_from(&page.locator("")).unwrap_err();
        let refused_owned = PauseUntil::try_from(page.locator("#form").first()).unwrap_err();
        let by_condition = page
            .pause()
            .until(until_visible)
            .no_timeout()
            .await
            .unwrap();

        let declined = failure(page.pause().reason("Approve payment transfer").await);
        let timed_out = failure(page.pause().reason("Wait for operator review").await);
        let page_closed = failure(page.pause().reason("Complete login").await);

        let page2 = run.new_page().await.unwrap();
        let browser_closed = failure(page2.pause().reason("Complete verification").await);

        run.finish().await.unwrap();
        connection.close().await.unwrap();
        Played {
            by_person,
            title,
            by_condition,
            declined,
            timed_out,
            page_closed,
            browser_closed,
            refused_role,
            refused_chained,
            refused_empty,
            refused_owned,
        }
    });

    assert_played(&played);
    assert!(
        process.child().wait().unwrap().success(),
        "the Scripted engine played its script whole (async)"
    );
}

fn play_daemon_human_pause_blocking() {
    let env = TestEnv::new();
    let (process, endpoint) = scripted_daemon(&env, SCRIPT);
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
            daemon_hello(),
        ))
        .unwrap();
    let connection = blocking::ClientConnection::from(opened);

    let run = connection
        .start()
        .settings(pause_run_settings())
        .send()
        .unwrap();
    let page = run.new_page().send().unwrap();

    let by_person = page
        .pause()
        .reason("Complete MFA in the browser")
        .until(PauseUntil::Url {
            url: UrlMatcher::Glob {
                pattern: "**/dashboard**".to_owned(),
            },
        })
        .timeout(Duration::from_secs(30))
        .send()
        .unwrap();
    let title = page.evaluate("() => document.title").send().unwrap();
    page.locator("#continue").click().send().unwrap();

    let ready = page.locator("#dashboard-ready");
    let until_visible = PauseUntil::try_from(&ready).unwrap();
    assert_eq!(
        PauseUntil::try_from(page.locator("#dashboard-ready")).unwrap(),
        until_visible
    );
    let refused_role =
        PauseUntil::try_from(&page.get_by_role(AriaRole::Button, RoleOptions::default()))
            .unwrap_err();
    let refused_chained = PauseUntil::try_from(&page.locator("#form").first()).unwrap_err();
    let refused_empty = PauseUntil::try_from(&page.locator("")).unwrap_err();
    let refused_owned = PauseUntil::try_from(page.locator("#form").first()).unwrap_err();
    let by_condition = page
        .pause()
        .until(until_visible)
        .no_timeout()
        .send()
        .unwrap();

    let declined = failure(page.pause().reason("Approve payment transfer").send());
    let timed_out = failure(page.pause().reason("Wait for operator review").send());
    let page_closed = failure(page.pause().reason("Complete login").send());

    let page2 = run.new_page().send().unwrap();
    let browser_closed = failure(page2.pause().reason("Complete verification").send());

    run.finish().send().unwrap();
    connection.close().unwrap();

    let played = Played {
        by_person,
        title,
        by_condition,
        declined,
        timed_out,
        page_closed,
        browser_closed,
        refused_role,
        refused_chained,
        refused_empty,
        refused_owned,
    };
    assert_played(&played);
    assert!(
        process.child().wait().unwrap().success(),
        "the Scripted engine played its script whole (blocking)"
    );
}

/// The `human-pause-and-endings` client conformance case in Rust's `daemon`
/// mode, exercised both async and through `blocking`: verifies `page.pause`
/// resolution by person (stopping enclosing clocks) and by visible-locator
/// `PauseUntil`, local refusal of semantic/chained/empty locators, decline
/// details, `timeout.human_pause` deadline details, and browser-initiated
/// `call_cancelled` on page and browser close (ADRs 0080, 0092 and 0113;
/// issue #1313).
///
/// Covers: `story:11-49`, `story:11-94`, `story:11-96`, `error:human_pause_declined`, `error:call_cancelled`, `error:deadline_exceeded`
#[test]
fn human_pause_and_endings_succeed_across_async_and_blocking_on_daemon() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "human-pause-and-endings",
        RustMode::Daemon,
    )
    .unwrap();

    let regex_until = PauseUntil::Url {
        url: UrlMatcher::Regex {
            pattern: r"/dashboard$".to_owned(),
        },
    };
    assert_eq!(
        serde_json::to_value(&regex_until).unwrap(),
        json!({
            "kind": "url",
            "url": {
                "kind": "regex",
                "pattern": r"/dashboard$",
            },
        })
    );

    play_daemon_human_pause_async();
    play_daemon_human_pause_blocking();
}
