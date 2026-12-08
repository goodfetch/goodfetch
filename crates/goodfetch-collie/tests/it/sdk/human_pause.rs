//! The Human pause and how it ends (ADRs 0080, 0092 and 0113; issue 1313):
//! - The `human-pause-and-ending` client conformance case in `linked` mode via
//!   `Composed`, answering the five `page.pause` outcomes as the Scripted
//!   engine script does;
//! - A real-Chrome SDK test proving that closing the paused page's tab window
//!   outside every Client returns `call_cancelled` with `by: "browser"` and
//!   `closed: "page"` (never `human_pause_declined`) through `Collie`.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::future::ready;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use goodfetch_collie::linked::{Composed, ProductConnection};
use goodfetch_collie::{
    AriaRole, CallCancelledDetails, CancelledBy, ClosedValue, Collie, EngineChoice, Error,
    ErrorCode, HumanPauseDeclinedDetails, HumanPauseResult, PauseResolvedBy, PauseUntil,
    RoleOptions, UrlMatcher,
};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_engine::{CallContext, CallError, Composition, Contribution, Handler};
use goodfetch_protocol::catalog::{ErrorGroup, Product};
use goodfetch_protocol::connection::{CALL_CANCELLED, DEADLINE_EXCEEDED};
use goodfetch_protocol::page::RUN_NEW_PAGE;
use goodfetch_protocol::page::locator::{LocatorBy, LocatorStep, LocatorText};
use goodfetch_protocol::page::pause::{HUMAN_PAUSE_DECLINED, PAGE_PAUSE, PagePauseParams};
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_test_support::{
    TestEnv, browser_cache_in_home, case_logs, chrome_for_testing_debugged, real_time_runtime,
};
use serde_json::{Value, json};
use tungstenite::Message;

use super::options;

fn failure<T: std::fmt::Debug>(answer: Result<T, Error>) -> Error {
    let Err(error) = answer else {
        panic!("{answer:?}");
    };
    error
}

fn pause_script_composition() -> Composition {
    let step = Arc::new(AtomicUsize::new(0));
    Composition::default()
        .with(goodfetch_engine::contribution())
        .with(
            Contribution::new("test_human_pause_and_ending")
                .with_handler(Handler::new(&RUN_NEW_PAGE, |_: Value, _: CallContext| {
                    ready(Ok::<_, CallError>(
                        json!({ "page_id": "page-1", "session_id": "session-1" }),
                    ))
                }))
                .with_handler(Handler::new(
                    &PAGE_PAUSE,
                    move |params: PagePauseParams, _: CallContext| {
                        let current = step.fetch_add(1, Ordering::SeqCst);
                        let outcome = match current {
                            0 => {
                                assert_eq!(params.reason.as_deref(), Some("Complete sign-in"));
                                assert_eq!(
                                    params.until,
                                    Some(PauseUntil::Url {
                                        url: UrlMatcher::Glob {
                                            pattern: "**/account".to_owned(),
                                        },
                                    })
                                );
                                assert_eq!(params.timeout, None);
                                Ok(HumanPauseResult {
                                    resolved_by: PauseResolvedBy::Person,
                                    person: Some("alice".to_owned()),
                                    waited: Duration::from_millis(5_250),
                                })
                            }
                            1 => {
                                assert_eq!(params.reason, None);
                                assert_eq!(
                                    params.until,
                                    Some(PauseUntil::Visible {
                                        selector: String::new(),
                                        by: Some(LocatorBy::Role {
                                            role: AriaRole::Heading,
                                            name: Some(LocatorText::Text("Welcome".to_owned())),
                                            exact: None,
                                            checked: None,
                                            disabled: None,
                                            expanded: None,
                                            include_hidden: None,
                                            level: None,
                                            pressed: None,
                                            selected: None,
                                        }),
                                        steps: vec![LocatorStep::First],
                                    })
                                );
                                assert_eq!(params.timeout, None);
                                Ok(HumanPauseResult {
                                    resolved_by: PauseResolvedBy::Condition,
                                    person: None,
                                    waited: Duration::from_millis(1_500),
                                })
                            }
                            2 => {
                                assert_eq!(params.reason.as_deref(), Some("Approve transfer"));
                                assert_eq!(
                                    params.until,
                                    Some(PauseUntil::Url {
                                        url: UrlMatcher::Regex {
                                            pattern: r"/confirm$".to_owned(),
                                        },
                                    })
                                );
                                Err(CallError::new(
                                    &HUMAN_PAUSE_DECLINED,
                                    "A person declined the Human pause.",
                                    &json!({
                                        "operation": "page.pause",
                                        "person": "alice",
                                        "note": "wrong account",
                                    }),
                                ))
                            }
                            3 => {
                                assert_eq!(params.reason.as_deref(), Some("Solve challenge"));
                                assert_eq!(params.timeout, Some(Some(5_000)));
                                Err(CallError::new(
                                    &DEADLINE_EXCEEDED,
                                    "The Human pause timed out after 5000 ms (`timeout.human_pause`).",
                                    &json!({
                                        "operation": "page.pause",
                                        "limit": {
                                            "key": "timeout.human_pause",
                                            "value": 5_000,
                                            "layer": "run",
                                            "origin": "argument",
                                        },
                                        "elapsed": 5_000,
                                        "waited_for": "answer",
                                    }),
                                ))
                            }
                            4 => {
                                assert_eq!(
                                    params.reason.as_deref(),
                                    Some("Sign in in browser window")
                                );
                                assert_eq!(params.timeout, Some(None));
                                Err(CallError::new(
                                    &CALL_CANCELLED,
                                    "The page was closed in the browser while waiting in a Human pause.",
                                    &json!({
                                        "operation": "page.pause",
                                        "by": "browser",
                                        "closed": "page",
                                    }),
                                ))
                            }
                            other => panic!("unexpected page.pause step {other}"),
                        };
                        ready(outcome)
                    },
                )),
        )
}

/// The `human-pause-and-ending` client conformance case, linked.
///
/// Covers: story:11-49, story:11-94, story:11-96, operation:page.pause, error:human_pause_declined, error:call_cancelled, error:deadline_exceeded, setting:timeout.human_pause
#[test]
fn human_pause_and_ending() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "human-pause-and-ending",
        RustMode::Linked,
    )
    .unwrap();
    let env = TestEnv::new();

    real_time_runtime().block_on(async {
        let engine = Composed {
            product: Product::Collie,
            composition: pause_script_composition,
        };
        let collie = ProductConnection::connect(engine, options(&env).engine(EngineChoice::Linked))
            .await
            .unwrap();
        let run = collie.connection().start().await.unwrap();
        let page = run.new_page().await.unwrap();

        let by_person = page
            .pause()
            .reason("Complete sign-in")
            .until("**/account")
            .await
            .unwrap()
            .into_inner();
        assert_eq!(by_person.resolved_by, PauseResolvedBy::Person);
        assert_eq!(by_person.person.as_deref(), Some("alice"));
        assert_eq!(by_person.waited, Duration::from_millis(5_250));

        let heading = page
            .get_by_role(AriaRole::Heading, RoleOptions::default().name("Welcome"))
            .first();
        let by_condition = page.pause().until(&heading).await.unwrap().into_inner();
        assert_eq!(by_condition.resolved_by, PauseResolvedBy::Condition);
        assert_eq!(by_condition.person, None);
        assert_eq!(by_condition.waited, Duration::from_millis(1_500));

        let declined = failure(
            page.pause()
                .reason("Approve transfer")
                .until(UrlMatcher::Regex {
                    pattern: r"/confirm$".to_owned(),
                })
                .await,
        );
        assert_eq!(
            (declined.code(), declined.group(), declined.retryable()),
            (ErrorCode::HUMAN_PAUSE_DECLINED, ErrorGroup::Refused, false)
        );
        assert_eq!(
            declined.details::<HumanPauseDeclinedDetails>(),
            Some(HumanPauseDeclinedDetails {
                person: Some("alice".to_owned()),
                note: Some("wrong account".to_owned()),
            })
        );

        let timed_out = failure(
            page.pause()
                .reason("Solve challenge")
                .timeout(Duration::from_secs(5))
                .await,
        );
        assert_eq!(
            (timed_out.code(), timed_out.group(), timed_out.retryable()),
            (
                ErrorCode::DEADLINE_EXCEEDED,
                ErrorGroup::DeadlineExceeded,
                true,
            )
        );
        assert_eq!(
            timed_out.limit().map(|limit| limit.key),
            Some("timeout.human_pause".to_owned())
        );

        let browser_closed = failure(
            page.pause()
                .reason("Sign in in browser window")
                .no_timeout()
                .await,
        );
        assert_eq!(
            (
                browser_closed.code(),
                browser_closed.group(),
                browser_closed.retryable(),
            ),
            (ErrorCode::CALL_CANCELLED, ErrorGroup::Unavailable, false)
        );
        assert_ne!(browser_closed.code(), ErrorCode::HUMAN_PAUSE_DECLINED);
        assert_eq!(
            browser_closed.details::<CallCancelledDetails>(),
            Some(CallCancelledDetails {
                by: CancelledBy::Browser,
                closed: Some(ClosedValue::Page),
                person: None,
            })
        );

        run.finish().await.unwrap();
        collie.close().await.unwrap();
    });
}

/// Real-Chrome linked SDK test: closing a paused page's tab window from
/// outside every Client returns `call_cancelled` with `by: "browser"` and
/// `closed: "page"`, never `human_pause_declined` (ADR 0113).
///
/// Covers: story:11-96, operation:page.pause, error:call_cancelled
#[test]
fn real_browser_tab_close_during_human_pause_gives_call_cancelled_by_browser() {
    let env = TestEnv::new();
    let cache = browser_cache_in_home(&env).expect("Chrome for Testing is installed");
    let debugged_profile = env.home().join("debugged-profile");
    std::fs::create_dir_all(&debugged_profile).expect("debugged profile directory");
    let debugged = chrome_for_testing_debugged(&env, &cache, &debugged_profile, &[] as &[&str])
        .expect("debugged Chrome for Testing starts");
    let cdp_url = debugged.url.clone();

    real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();
        let session = run
            .new_session()
            .source(Some(SessionSource::CdpUrl {
                url: cdp_url.clone(),
                headers: None,
                domains: None,
                exclusive: None,
            }))
            .await
            .unwrap();
        let page = session.new_page().await.unwrap();
        let _ = page
            .evaluate("() => { document.title = 'gf-sdk-pause-close-target'; }")
            .await
            .unwrap();

        let mut progress = run.progress();
        let pause_page = page.clone();
        let pause_handle = tokio::spawn(async move {
            pause_page
                .pause()
                .reason("Close tab externally")
                .no_timeout()
                .await
        });

        // Wait until the engine reports the active pause on `run.progress`.
        while let Some(next) = progress.next().await {
            let item = next.unwrap();
            if !item.pauses.is_empty() {
                break;
            }
        }
        drop(progress);

        // Close that tab directly over Chromium's CDP socket (outside every Client).
        let url_for_close = cdp_url.clone();
        std::thread::spawn(move || {
            let (mut ws, _) = tungstenite::connect(url_for_close.as_str()).unwrap();
            ws.send(Message::Text(
                json!({ "id": 1, "method": "Target.getTargets", "params": {} })
                    .to_string()
                    .into(),
            ))
            .unwrap();
            let target_id = loop {
                let Message::Text(txt) = ws.read().unwrap() else {
                    continue;
                };
                let msg: Value = serde_json::from_str(txt.as_str()).unwrap();
                if msg.get("id") == Some(&json!(1)) {
                    break msg["result"]["targetInfos"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|t| t["title"] == json!("gf-sdk-pause-close-target"))
                        .expect("tagged target exists")["targetId"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                }
            };
            ws.send(Message::Text(
                json!({
                    "id": 2,
                    "method": "Target.closeTarget",
                    "params": { "targetId": target_id },
                })
                .to_string()
                .into(),
            ))
            .unwrap();
            let _ = ws.close(None);
        })
        .join()
        .unwrap();

        let error = failure(pause_handle.await.unwrap());
        assert_eq!(
            (error.code(), error.group(), error.retryable()),
            (ErrorCode::CALL_CANCELLED, ErrorGroup::Unavailable, false),
            "external browser tab close must yield call_cancelled: {error:?}"
        );
        assert_ne!(error.code(), ErrorCode::HUMAN_PAUSE_DECLINED);
        assert_eq!(
            error.details::<CallCancelledDetails>(),
            Some(CallCancelledDetails {
                by: CancelledBy::Browser,
                closed: Some(ClosedValue::Page),
                person: None,
            })
        );

        run.finish().await.unwrap();
        collie.close().await.unwrap();
    });

    let _ = debugged.process.stop();
}
