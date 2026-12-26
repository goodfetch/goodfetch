//! Human pause and its endings through the client crate (ADRs 0080, 0092 and
//! 0113; issue 1313): the corpus's script of the `human-pause-and-endings`
//! client conformance case, played with the Scripted engine as the Daemon in
//! both async and `blocking` faces. `Duration::ZERO` is forwarded on the wire
//! for the engine to refuse with `setting_invalid` naming `timeout.human_pause`
//! (ADR 0080); a pause resolved by a person outlasts `timeout.action` while
//! enclosing clocks are stopped so following reads and clicks succeed; a
//! visible-selector `PauseUntil` derived from a plain `Locator` (both async
//! and blocking) resolves by condition with `timeout: null` while semantic,
//! chained, empty, and whitespace-only locators are refused locally before
//! anything is sent; a decline carries `person` and `note`; a pause timeout
//! names `timeout.human_pause`; dropping an in-flight async `page.pause()`
//! future sends `$/cancel` naming its call id without surfacing
//! `call_cancelled`; and closing the page or quitting the browser raises
//! `call_cancelled` with `by: "browser"`, never `human_pause_declined`.

use std::future::IntoFuture as _;
use std::path::Path;
use std::time::Duration;

use goodfetch_collie_client::settings::{Settings, timeout};
use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{
    Answer, AriaRole, CallCancelledDetails, CancelledBy, ClientConnection, ClosedValue,
    ConnectionRuntime, DeadlineExceededDetails, Error, ErrorCode, HumanPause,
    HumanPauseDeclinedDetails, HumanPauseResult, PauseResolvedBy, PauseUntil, RoleOptions,
    UrlMatcher, WaitedFor, blocking,
};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::catalog::ErrorGroup;
use goodfetch_protocol::settings::{RunOrigin, SettingInvalidDetails, SettingLimit, SettingsLayer};
use goodfetch_test_support::{TestEnv, case_logs};
use serde_json::{Value, json};

use crate::scripted_daemon::{
    daemon_hello, scripted_daemon_hearing_patched, scripted_daemon_recorded,
};
use crate::start::{code_group_retryable, failure};

/// The Rust Daemon script for the `human-pause-and-endings` conformance case.
const SCRIPT: &str = "sdk-rust/run/human-pause-and-endings.json";

/// Reason string marking the async-cancelled pause step in [`SCRIPT`].
const CANCELLED_PAUSE_REASON: &str = "Wait for check the program cancels";

/// The 1-based `page.pause` call count at the async-cancelled pause step
/// (1: `timeout: 0`, 2: person, 3: condition, 4: declined, 5: timed out,
/// 6: cancelled).
const CANCELLED_PAUSE_COUNT: usize = 6;

/// Expected wire method order for the full async Daemon play.
const ASYNC_CLIENT_METHODS: &[&str] = &[
    "hello",
    "run.start",
    "run.new_page",
    "page.pause",
    "page.pause",
    "page.evaluate",
    "locator.click",
    "page.pause",
    "page.pause",
    "page.pause",
    "page.pause",
    "$/cancel",
    "page.pause",
    "run.new_page",
    "page.pause",
    "run.finish",
];

struct Played {
    zero_timeout: Error,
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
    refused_spaces: Error,
    refused_tabs_and_newlines: Error,
    refused_owned: Error,
    cancelled_methods: Option<Vec<String>>,
    script_succeeded: bool,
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

fn recorded_client_methods(contents: &str) -> Vec<String> {
    contents
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry["from"] == "client")
        .filter_map(|entry| entry["message"]["method"].as_str().map(str::to_owned))
        .collect()
}

#[expect(
    clippy::disallowed_methods,
    reason = "reads the Scripted engine's flushed JSONL record on local tmpfs in a test"
)]
fn read_recorded_methods(record: &Path) -> std::io::Result<Vec<String>> {
    let contents = std::fs::read_to_string(record)?;
    Ok(recorded_client_methods(&contents))
}

async fn wait_for_engine_read(record: &Path, method: &str, count: usize) {
    let mut poll = tokio::time::interval(Duration::from_millis(10));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut seen = 0;
    for _ in 0..1_000 {
        poll.tick().await;
        seen = read_recorded_methods(record).ok().map_or(0, |methods| {
            methods
                .into_iter()
                .filter(|seen_method| seen_method == method)
                .count()
        });
        if seen >= count {
            return;
        }
    }
    panic!("the Scripted engine never read {count} calls of {method} (saw {seen})");
}

/// Removes the 3-step async future-drop cancellation sequence (`page.pause` ->
/// `$/cancel` -> `call_cancelled`) for the `blocking` face: `blocking::Call::send`
/// blocks its thread without a droppable future, so Rust caller cancellation is
/// exercised on the async face (ADRs 0080 and 0081).
fn strip_cancelled_pause_steps(script: &mut Value) {
    let steps = script["steps"].as_array_mut().unwrap();
    let idx = steps
        .iter()
        .position(|step| {
            step.pointer("/expect/method") == Some(&json!("page.pause"))
                && step.pointer("/expect/params/reason") == Some(&json!(CANCELLED_PAUSE_REASON))
        })
        .expect("cancelled pause step present in script");
    assert_eq!(
        steps[idx + 1].pointer("/expect/method"),
        Some(&json!("$/cancel"))
    );
    steps.drain(idx..idx + 3);
}

fn check_played(case: &mut ClientCaseRun, face: &str, played: &Played) {
    case.check(
        &format!(
            "{face}: Duration::ZERO forwards timeout 0 for engine setting_invalid naming timeout.human_pause"
        ),
        || {
            assert_eq!(
                code_group_retryable(&played.zero_timeout),
                (ErrorCode::SETTING_INVALID, ErrorGroup::Program, false)
            );
            let details: SettingInvalidDetails = played.zero_timeout.details().unwrap();
            assert_eq!(details.key, "timeout.human_pause");
            assert_eq!(details.layer, Some(SettingsLayer::Run));
            assert_eq!(
                details.limit,
                Some(SettingLimit {
                    key: "timeout.human_pause".to_owned(),
                    value: json!(0),
                    layer: SettingsLayer::Run,
                    origin: Some(RunOrigin::Argument),
                })
            );
            assert!(
                played
                    .zero_timeout
                    .fix()
                    .is_some_and(|fix| fix.contains("`timeout: null`")),
                "{:?}",
                played.zero_timeout
            );
        },
    );

    case.check(
        &format!(
            "{face}: pause resolved by person outlasts timeout.action while following evaluate and click succeed"
        ),
        || {
            assert_eq!(played.by_person.resolved_by, PauseResolvedBy::Person);
            assert_eq!(played.by_person.person.as_deref(), Some("alice"));
            assert_eq!(played.by_person.waited, 5000);
            assert_eq!(played.by_person.waited_duration(), Duration::from_secs(5));
            assert_eq!(played.title, Some(json!("Dashboard")));
        },
    );

    case.check(
        &format!(
            "{face}: pause with visible-selector PauseUntil and no_timeout resolves by condition; invalid locators refused locally"
        ),
        || {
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
            assert_refused_locator(&played.refused_spaces);
            assert_refused_locator(&played.refused_tabs_and_newlines);
            assert_refused_locator(&played.refused_owned);
        },
    );

    case.check(
        &format!("{face}: declined pause surfaces HumanPauseDeclinedDetails with person and note"),
        || {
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
        },
    );

    case.check(
        &format!(
            "{face}: timed-out pause raises retryable deadline_exceeded naming timeout.human_pause"
        ),
        || {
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
        },
    );

    if let Some(methods) = &played.cancelled_methods {
        case.check(
            &format!(
                "{face}: dropping an in-flight page.pause() sends $/cancel for its id without surfacing call_cancelled"
            ),
            || {
                let expected: Vec<String> = ASYNC_CLIENT_METHODS
                    .iter()
                    .map(|method| (*method).to_owned())
                    .collect();
                assert_eq!(methods, &expected);
            },
        );
    }

    case.check(
        &format!(
            "{face}: browser page close and browser quit surface call_cancelled (never human_pause_declined)"
        ),
        || {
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
        },
    );

    case.check(
        &format!("{face}: the Scripted engine played its script whole"),
        || {
            assert!(
                played.script_succeeded,
                "the Scripted engine played its script whole ({face})"
            );
        },
    );
}

fn play_daemon_human_pause_async() -> Played {
    let env = TestEnv::new();
    let (process, endpoint, record) = scripted_daemon_recorded(&env, SCRIPT);
    let mut played = goodfetch_test_support::real_time_runtime().block_on(async {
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

        let zero_timeout = failure(page.pause().timeout(Duration::ZERO).await);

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
        let refused_spaces = PauseUntil::try_from(&page.locator("   ")).unwrap_err();
        let refused_tabs_and_newlines = PauseUntil::try_from(&page.locator("\t\n")).unwrap_err();
        let refused_owned = PauseUntil::try_from(page.locator("#form").first()).unwrap_err();
        let by_condition = page
            .pause()
            .until(until_visible)
            .no_timeout()
            .await
            .unwrap();

        let declined = failure(page.pause().reason("Approve payment transfer").await);
        let timed_out = failure(page.pause().reason("Wait for operator review").await);

        // Drop the in-flight `page.pause()` future once the Scripted engine has
        // read it: sends `$/cancel` naming its id without raising `call_cancelled`.
        {
            let mut cancelling =
                std::pin::pin!(page.pause().reason(CANCELLED_PAUSE_REASON).into_future());
            tokio::select! {
                result = &mut cancelling => panic!("the engine answers only its cancel: {result:?}"),
                () = wait_for_engine_read(&record, "page.pause", CANCELLED_PAUSE_COUNT) => {}
            }
        }

        let page_closed = failure(page.pause().reason("Complete login").await);

        let page2 = run.new_page().await.unwrap();
        let browser_closed = failure(page2.pause().reason("Complete verification").await);

        run.finish().await.unwrap();
        connection.close().await.unwrap();
        Played {
            zero_timeout,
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
            refused_spaces,
            refused_tabs_and_newlines,
            refused_owned,
            cancelled_methods: None,
            script_succeeded: false,
        }
    });

    played.script_succeeded = process.child().wait().unwrap().success();
    played.cancelled_methods = Some(read_recorded_methods(&record).unwrap());
    played
}

fn play_daemon_human_pause_blocking() -> Played {
    let env = TestEnv::new();
    let (process, endpoint) =
        scripted_daemon_hearing_patched(&env, SCRIPT, &daemon_hello(), strip_cancelled_pause_steps);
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

    let zero_timeout = failure(page.pause().timeout(Duration::ZERO).send());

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
    let refused_spaces = PauseUntil::try_from(&page.locator("   ")).unwrap_err();
    let refused_tabs_and_newlines = PauseUntil::try_from(&page.locator("\t\n")).unwrap_err();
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

    Played {
        zero_timeout,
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
        refused_spaces,
        refused_tabs_and_newlines,
        refused_owned,
        cancelled_methods: None,
        script_succeeded: process.child().wait().unwrap().success(),
    }
}

/// The `human-pause-and-endings` client conformance case in Rust's `daemon`
/// mode, exercised both async and through `blocking`: verifies `Duration::ZERO`
/// forwarding to engine `setting_invalid`, `page.pause` resolution by person
/// (stopping enclosing clocks) and by visible-locator `PauseUntil`, local
/// refusal of semantic/chained/empty/whitespace locators, decline details,
/// `timeout.human_pause` deadline details, dropped-future `$/cancel` on the
/// async face, and browser-initiated `call_cancelled` on page and browser
/// close (ADRs 0080, 0092 and 0113; issue #1313).
///
/// Covers: `story:11-49`, `story:11-94`, `story:11-96`, `error:human_pause_declined`, `error:call_cancelled`, `error:deadline_exceeded`, `error:setting_invalid`, `setting:timeout.human_pause`
#[test]
fn human_pause_and_endings_succeed_across_async_and_blocking_on_daemon() {
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "human-pause-and-endings",
        RustMode::Daemon,
    )
    .unwrap();

    case.check(
        "HumanPause and UrlMatcher::Regex serialize and re-export from goodfetch_collie_client",
        || {
            fn assert_exported<T>() {}
            assert_exported::<HumanPause>();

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
        },
    );

    let async_played = play_daemon_human_pause_async();
    check_played(&mut case, "async", &async_played);

    let blocking_played = play_daemon_human_pause_blocking();
    check_played(&mut case, "blocking", &blocking_played);
}
