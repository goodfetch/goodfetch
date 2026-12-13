//! A gesture's watch against a browser played in process: the order in
//! which the browser's pipe delivers an event and a command's answer is
//! replayed to the connection's driver.

use std::time::Duration;

use goodfetch_cdp::SessionId;
use goodfetch_test_support::runtime;
use serde_json::json;

use super::{GestureSettled, GestureWatch};
use crate::cdp::driver::navigation::Navigation;
use crate::cdp::driver::page_reader::PageReader;
use crate::cdp::driver::replay::{self, FRAME, Played, SESSION};

/// Where the form the click submitted goes.
const ACTION: &str = "https://site.test/account";

/// How many times the order is replayed: the watch read the event first in
/// each, never by chance.
const REPLAYS: usize = 64;

/// Plays the browser: reads the first command the client wrote, then sends,
/// in one write, the main frame's request to navigate and that command's
/// answer, as a renderer that sent the request before it answered a round
/// trip into it after the input.
async fn request_then_answer(mut browser: Played) {
    let command = browser.command().await;
    let requested = replay::event(
        "Page.frameRequestedNavigation",
        json!({
            "frameId": FRAME,
            "reason": "formSubmissionPost",
            "url": ACTION,
            "disposition": "currentTab",
        }),
    );
    let answered = replay::answer(
        &command,
        json!({ "result": { "type": "object", "value": { "state": "landed" } } }),
    );
    assert!(
        browser.send(&[requested, answered]).await,
        "the client left"
    );
    browser.hold().await;
}

/// The navigation a click requested, as the watch read it once the round
/// trip after the click answered, in one replay of the browser's order.
async fn requested_once_answered() -> Option<String> {
    let ((connection, driver), browser) = replay::connected();
    let session = SessionId(SESSION.to_owned());
    let reader = PageReader::new(&connection, &session);
    let mut watch = GestureWatch {
        reader: reader.clone(),
        events: reader.events_on(&session),
        navigation: Navigation::of(FRAME.to_owned()),
        navigation_generation: 0,
        cross_document_generation: 0,
        ended: false,
    };
    let (_, (), requested, ()) = tokio::join!(
        driver.run(),
        reader.reading(None),
        async {
            let answered = watch
                .during(connection.send_raw(
                    "Runtime.callFunctionOn",
                    Some(&session),
                    json!({}),
                    Duration::from_secs(30),
                ))
                .await;
            assert!(answered.is_ok(), "{answered:?}");
            drop(connection);
            watch.navigation.requested().map(str::to_owned)
        },
        request_then_answer(browser)
    );
    requested
}

/// An event the browser sent before the answer of the round trip a gesture
/// makes after its input is read before the gesture's wait goes on, as the
/// browser's pipe orders them: the main frame's request to navigate, which
/// a form's submission sends in the click's own task, is never left unread
/// behind the answer, which would let the click answer before the
/// navigation it started (#1766).
#[test]
fn an_event_sent_before_the_round_trip_answered_is_read_before_it() {
    runtime().block_on(async {
        let mut read = 0;
        for _ in 0..REPLAYS {
            if requested_once_answered().await.as_deref() == Some(ACTION) {
                read += 1;
            }
        }

        assert_eq!(read, REPLAYS, "replays in which the request was read");
    });
}

/// When the browser refuses a page command with "Not attached to an active
/// page" during a navigation commit, the driver waits for the navigation to
/// finish via `Runtime.getIsolateId` and retries the command cleanly instead
/// of raising `page_crashed` (issue #2328).
#[test]
fn not_attached_to_active_page_waits_for_renderer_round_trip_and_retries() {
    use goodfetch_cdp::generated::page;

    use crate::cdp::driver::PageDriver;
    use crate::errors::Call;

    runtime().block_on(async {
        let ((connection, driver), mut browser) = replay::connected();
        let page = PageDriver::played(connection);
        let (_, outcome, ()) = tokio::join!(
            driver.run(),
            async {
                let history = page
                    .command_for(&page::GetNavigationHistoryParams {}, &Call::History)
                    .await;
                drop(page);
                history
            },
            async {
                let first = browser.command().await;
                assert_eq!(first["method"], "Page.getNavigationHistory");
                let refused = json!({
                    "id": first["id"],
                    "sessionId": SESSION,
                    "error": { "code": -32000, "message": "Not attached to an active page" }
                });
                assert!(browser.send(&[refused]).await);

                let barrier = browser.command().await;
                assert_eq!(barrier["method"], "Runtime.getIsolateId");
                let barrier_ok = replay::answer(&barrier, json!({ "id": "isolate-1" }));
                assert!(browser.send(&[barrier_ok]).await);

                let retry = browser.command().await;
                assert_eq!(retry["method"], "Page.getNavigationHistory");
                let ok = replay::answer(
                    &retry,
                    json!({
                        "currentIndex": 0,
                        "entries": [{
                            "id": 1,
                            "url": "https://site.test/",
                            "userTypedURL": "https://site.test/",
                            "title": "Site",
                            "transitionType": "typed"
                        }]
                    }),
                );
                assert!(browser.send(&[ok]).await);
                browser.hold().await;
            }
        );

        let history = outcome.expect("retry after Runtime.getIsolateId succeeds");
        assert_eq!(history.current_index, 0);
        assert_eq!(history.entries.len(), 1);
    });
}

/// If the target really dies while waiting out "Not attached to an active
/// page", the call still fails with `page_crashed` (issue #2328).
#[test]
fn target_closed_while_waiting_out_not_attached_still_raises_page_crashed() {
    use goodfetch_cdp::generated::page;

    use crate::cdp::driver::PageDriver;
    use crate::errors::Call;

    runtime().block_on(async {
        let ((connection, driver), mut browser) = replay::connected();
        let page = PageDriver::played(connection);
        let (_, outcome, ()) = tokio::join!(
            driver.run(),
            async {
                let history = page
                    .command_for(&page::GetNavigationHistoryParams {}, &Call::History)
                    .await;
                drop(page);
                history
            },
            async {
                let first = browser.command().await;
                let refused = json!({
                    "id": first["id"],
                    "sessionId": SESSION,
                    "error": { "code": -32000, "message": "Not attached to an active page" }
                });
                assert!(browser.send(&[refused]).await);

                let barrier = browser.command().await;
                assert_eq!(barrier["method"], "Runtime.getIsolateId");
                let dead = json!({
                    "id": barrier["id"],
                    "sessionId": SESSION,
                    "error": { "code": -32000, "message": "Target closed" }
                });
                assert!(browser.send(&[dead]).await);
                browser.hold().await;
            }
        );

        let error = outcome.expect_err("real target death must still fail");
        assert_eq!(error.code(), "page_crashed");
    });
}

fn frame_requested_event(url: &str) -> serde_json::Value {
    replay::event(
        "Page.frameRequestedNavigation",
        json!({
            "frameId": FRAME,
            "reason": "anchorClick",
            "url": url,
            "disposition": "currentTab",
        }),
    )
}

fn frame_started_event(loader: &str, url: &str) -> serde_json::Value {
    replay::event(
        "Page.frameStartedNavigating",
        json!({
            "frameId": FRAME,
            "url": url,
            "loaderId": loader,
            "navigationType": "differentDocument",
        }),
    )
}

fn frame_navigated_event(loader: &str, url: &str) -> serde_json::Value {
    replay::event(
        "Page.frameNavigated",
        json!({
            "frame": {
                "id": FRAME,
                "loaderId": loader,
                "url": url,
                "domainAndRegistry": "site.test",
                "securityOrigin": "https://site.test",
                "mimeType": "text/html",
                "secureContextType": "Secure",
                "crossOriginIsolatedContextType": "NotIsolated",
                "gatedAPIFeatures": [],
            },
            "type": "Navigation",
        }),
    )
}

/// Runs `PageDriver::settle_gesture` against a played page whose initial
/// `watch` already saw `requested` and whose browser side is driven by
/// `play_browser`.
async fn run_settle_scenario<F, Fut>(
    spent: Duration,
    initial_events: Vec<serde_json::Value>,
    supersede_via_engine: bool,
    play_browser: F,
) -> Result<GestureSettled, goodfetch_engine::CallError>
where
    F: FnOnce(Played) -> Fut,
    Fut: Future<Output = ()>,
{
    use crate::cdp::driver::PageDriver;

    let ((connection, driver), browser) = replay::connected();
    let page = PageDriver::played(connection)
        .having_spent(spent)
        .into_owned();
    let mut watch = page.watch_gesture();
    for ev in &initial_events {
        let raw =
            goodfetch_cdp::RawEvent::new(ev["method"].as_str().expect("method"), &ev["params"]);
        watch.navigation.feed(&raw);
    }
    if supersede_via_engine {
        let _ = page.navigation_started();
    }
    let (_, (), outcome, ()) = tokio::join!(
        driver.run(),
        page.page_reader.clone().reading(None),
        async {
            let res = page.settle_gesture(watch, "locator.click").await;
            drop(page);
            res
        },
        play_browser(browser),
    );
    outcome
}

/// `settle_gesture` returns `Ok(())` on committed navigation (after
/// `Runtime.getIsolateId`), on no requested navigation, and on known ends
/// without a document (same-document, download, dismissed `beforeunload`).
#[test]
fn settle_gesture_succeeds_on_commit_and_known_ends_without_document() {
    runtime().block_on(async {
        let none = run_settle_scenario(Duration::ZERO, vec![], false, |b| async move {
            b.hold().await;
        })
        .await;
        assert_eq!(none.ok(), Some(GestureSettled::SameDocument));

        let committed = run_settle_scenario(
            Duration::ZERO,
            vec![
                frame_requested_event(ACTION),
                frame_started_event("L1", ACTION),
                frame_navigated_event("L1", ACTION),
            ],
            false,
            |mut b| async move {
                let barrier = b.command().await;
                assert_eq!(barrier["method"], "Runtime.getIsolateId");
                assert!(
                    b.send(&[replay::answer(&barrier, json!({ "id": "iso-1" }))])
                        .await
                );
                b.hold().await;
            },
        )
        .await;
        assert_eq!(committed.ok(), Some(GestureSettled::Committed));

        let same_doc = run_settle_scenario(
            Duration::ZERO,
            vec![
                frame_requested_event("https://site.test/#sec"),
                replay::event(
                    "Page.navigatedWithinDocument",
                    json!({ "frameId": FRAME, "url": "https://site.test/#sec", "navigationType": "fragment" }),
                ),
            ],
            false,
            |b| async move {
                b.hold().await;
            },
        )
        .await;
        assert_eq!(same_doc.ok(), Some(GestureSettled::SameDocument));

        let download = run_settle_scenario(
            Duration::ZERO,
            vec![
                frame_requested_event("https://site.test/file.bin"),
                replay::event(
                    "Page.downloadWillBegin",
                    json!({
                        "frameId": FRAME,
                        "guid": "g1",
                        "url": "https://site.test/file.bin",
                        "suggestedFilename": "file.bin",
                    }),
                ),
            ],
            false,
            |b| async move {
                b.hold().await;
            },
        )
        .await;
        assert!(download.is_ok(), "download must succeed: {download:?}");

        let dismissed = run_settle_scenario(
            Duration::ZERO,
            vec![
                frame_requested_event(ACTION),
                replay::event(
                    "Page.javascriptDialogOpening",
                    json!({
                        "url": "https://site.test/",
                        "frameId": FRAME,
                        "message": "",
                        "type": "beforeunload",
                        "hasBrowserHandler": false,
                        "defaultPrompt": "",
                    }),
                ),
                replay::event(
                    "Page.javascriptDialogClosed",
                    json!({ "frameId": FRAME, "result": false, "userInput": "" }),
                ),
            ],
            false,
            |b| async move {
                b.hold().await;
            },
        )
        .await;
        assert!(
            dismissed.is_ok(),
            "dismissed beforeunload must succeed: {dismissed:?}"
        );
    });
}

/// `settle_gesture` returns `navigation_interrupted` on supersession (by a
/// second loader or an engine navigation), non-retryable `deadline_exceeded`
/// with `observed` on `timeout.navigation`, and non-retryable `page_crashed`
/// on renderer crash or disconnect (#4783).
#[test]
fn settle_gesture_reports_supersession_timeout_and_crash_non_retryably() {
    runtime().block_on(async {
        let superseded_loader = run_settle_scenario(
            Duration::ZERO,
            vec![
                frame_requested_event(ACTION),
                frame_started_event("L1", ACTION),
                frame_started_event("L2", "https://site.test/other"),
            ],
            false,
            |b| async move {
                b.hold().await;
            },
        )
        .await
        .expect_err("superseding loader must return navigation_interrupted");
        assert_eq!(superseded_loader.code(), "navigation_interrupted");
        assert!(!superseded_loader.retryable());

        let superseded_engine = run_settle_scenario(
            Duration::ZERO,
            vec![
                frame_requested_event(ACTION),
                frame_started_event("L1", ACTION),
                replay::event("Page.frameStoppedLoading", json!({ "frameId": FRAME })),
            ],
            true,
            |b| async move {
                b.hold().await;
            },
        )
        .await
        .expect_err("engine supersession must return navigation_interrupted");
        assert_eq!(superseded_engine.code(), "navigation_interrupted");
        assert!(!superseded_engine.retryable());

        let timed_out = run_settle_scenario(
            Duration::from_secs(30),
            vec![
                frame_requested_event(ACTION),
                frame_started_event("L1", ACTION),
            ],
            false,
            |b| async move {
                b.hold().await;
            },
        )
        .await
        .expect_err("expired navigation deadline must fail");
        assert_eq!(timed_out.code(), "deadline_exceeded");
        assert!(!timed_out.retryable());
        assert_eq!(
            timed_out.details().and_then(|d| d.get("waited_for")),
            Some(&json!("navigation"))
        );
        assert!(
            timed_out
                .details()
                .and_then(|d| d.get("observed"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|obs| obs.contains(ACTION)),
            "timeout must carry delivery evidence in observed: {timed_out:?}"
        );

        let crashed = run_settle_scenario(
            Duration::ZERO,
            vec![
                frame_requested_event(ACTION),
                replay::event("Inspector.targetCrashed", json!({})),
            ],
            false,
            |b| async move {
                b.hold().await;
            },
        )
        .await
        .expect_err("renderer crash must fail");
        assert_eq!(crashed.code(), "page_crashed");
        assert!(!crashed.retryable());

        let disconnected = run_settle_scenario(
            Duration::ZERO,
            vec![
                frame_requested_event(ACTION),
                frame_started_event("L1", ACTION),
            ],
            false,
            |b| async move {
                drop(b);
            },
        )
        .await
        .expect_err("browser disconnect must fail");
        assert_eq!(disconnected.code(), "page_crashed");
        assert!(!disconnected.retryable());
    });
}

/// When Chromium starts a requested cross-document navigation and holds the
/// post-input renderer epilogue (`Runtime.callFunctionOn`), `during_epilogue`
/// yields `None` immediately so the guard drops the Page turn and hands off
/// to `settle_gesture` instead of stalling inside `timeout.action` (#4783).
#[test]
fn during_epilogue_yields_when_cross_document_navigation_starts_while_command_is_held() {
    runtime().block_on(async {
        let ((connection, driver), mut browser) = replay::connected();
        let session = SessionId(SESSION.to_owned());
        let reader = PageReader::new(&connection, &session);
        let mut watch = GestureWatch {
            reader: reader.clone(),
            events: reader.events_on(&session),
            navigation: Navigation::of(FRAME.to_owned()),
            navigation_generation: 0,
            cross_document_generation: 0,
            ended: false,
        };
        let (_, (), epilogue_result, requested, ()) = tokio::join!(
            driver.run(),
            reader.reading(None),
            async {
                let res = watch
                    .during_epilogue(connection.send_raw(
                        "Runtime.callFunctionOn",
                        Some(&session),
                        json!({}),
                        Duration::from_secs(30),
                    ))
                    .await;
                let req = watch.navigation.requested().map(str::to_owned);
                drop(connection);
                (res, req)
            },
            async { Some(ACTION.to_owned()) },
            async {
                let _held_command = browser.command().await;
                assert!(
                    browser
                        .send(&[
                            frame_requested_event(ACTION),
                            frame_started_event("L1", ACTION),
                        ])
                        .await
                );
                // Intentionally never answer `_held_command` (simulating
                // Chromium holding renderer commands during navigation).
                browser.hold().await;
            }
        );
        let (res, observed_requested) = epilogue_result;
        assert!(
            res.is_none(),
            "held renderer epilogue must yield early once cross-document navigation starts"
        );
        assert_eq!(observed_requested, requested);
    });
}

/// `settle_gesture` drains pending `watch.events` before evaluating
/// `superseded_before_start` (so an already-committed loader queued in
/// `watch.events` is never misreported as `navigation_interrupted`) and does
/// not treat a non-cross-document / `#hash` / `javascript:` / refused
/// `page.goto` bump to `started` before `FrameStartedNavigating` as
/// superseding the gesture's navigation (#4783).
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "scripted CDP unit test exercises both drained-commit precedence and non-cross-document goto supersession cases"
)]
fn settle_gesture_drains_committed_events_and_ignores_non_cross_document_goto_before_start() {
    use crate::cdp::driver::PageDriver;

    runtime().block_on(async {
        // Case A: L1 started & committed in `watch.events` before `settle_gesture`
        // enters, and a concurrent `page.goto` bumped `started`.
        {
            let ((connection, driver), mut browser) = replay::connected();
            let page = PageDriver::played(connection);
            let mut watch = page.watch_gesture();
            let req = frame_requested_event(ACTION);
            let raw_req = goodfetch_cdp::RawEvent::new(
                req["method"].as_str().expect("method"),
                &req["params"],
            );
            watch.navigation.feed(&raw_req);

            let (delivered_tx, delivered_rx) = tokio::sync::oneshot::channel::<()>();
            let (_, (), outcome, ()) = tokio::join!(
                driver.run(),
                page.page_reader.clone().reading(None),
                async {
                    let _ = delivered_rx.await;
                    page.page_reader.caught_up().await;
                    let _ = page.navigation_started();
                    page.cross_document_navigation_started();
                    let res = page.settle_gesture(watch, "locator.click").await;
                    drop(page);
                    res
                },
                async {
                    assert!(
                        browser
                            .send(&[
                                frame_started_event("L1", ACTION),
                                frame_navigated_event("L1", ACTION),
                            ])
                            .await
                    );
                    let _ = delivered_tx.send(());
                    let barrier = browser.command().await;
                    assert_eq!(barrier["method"], "Runtime.getIsolateId");
                    assert!(
                        browser
                            .send(&[replay::answer(&barrier, json!({ "id": "iso-1" }))])
                            .await
                    );
                    browser.hold().await;
                }
            );
            assert!(
                outcome.is_ok(),
                "already-committed navigation queued in watch.events must not be misreported as interrupted: {outcome:?}"
            );
        }

        // Case B: a concurrent `#hash` / `javascript:` / refused `page.goto`
        // bumped `started` before `/b`'s `FrameStartedNavigating` arrived, then
        // `/b` starts and commits normally.
        {
            let ((connection, driver), mut browser) = replay::connected();
            let page = PageDriver::played(connection);
            let mut watch = page.watch_gesture();
            let req = frame_requested_event(ACTION);
            let raw_req = goodfetch_cdp::RawEvent::new(
                req["method"].as_str().expect("method"),
                &req["params"],
            );
            watch.navigation.feed(&raw_req);
            // Non-cross-document / refused `page.goto` bumps `started` without
            // starting a cross-document browser navigation.
            let _ = page.navigation_started();

            let (_, (), outcome, ()) = tokio::join!(
                driver.run(),
                page.page_reader.clone().reading(None),
                async {
                    let res = page.settle_gesture(watch, "locator.click").await;
                    drop(page);
                    res
                },
                async {
                    tokio::task::yield_now().await;
                    assert!(
                        browser
                            .send(&[
                                frame_started_event("L1", ACTION),
                                frame_navigated_event("L1", ACTION),
                            ])
                            .await
                    );
                    let barrier = browser.command().await;
                    assert_eq!(barrier["method"], "Runtime.getIsolateId");
                    assert!(
                        browser
                            .send(&[replay::answer(&barrier, json!({ "id": "iso-2" }))])
                            .await
                    );
                    browser.hold().await;
                }
            );
            assert!(
                outcome.is_ok(),
                "non-cross-document / refused goto before start must not falsely interrupt gesture nav: {outcome:?}"
            );
        }

        // Case C: a confirmed cross-document engine navigation before the
        // gesture's cross-document load starts still reports
        // `navigation_interrupted`.
        {
            let ((connection, driver), mut browser) = replay::connected();
            let page = PageDriver::played(connection);
            let mut watch = page.watch_gesture();
            let req = frame_requested_event(ACTION);
            let raw_req = goodfetch_cdp::RawEvent::new(
                req["method"].as_str().expect("method"),
                &req["params"],
            );
            watch.navigation.feed(&raw_req);
            let _ = page.navigation_started();
            page.cross_document_navigation_started();

            let (_, (), outcome, ()) = tokio::join!(
                driver.run(),
                page.page_reader.clone().reading(None),
                async {
                    let res = page.settle_gesture(watch, "locator.click").await;
                    drop(page);
                    res
                },
                async {
                    tokio::task::yield_now().await;
                    assert!(
                        browser
                            .send(&[frame_started_event("L2", "https://site.test/other")])
                            .await
                    );
                    browser.hold().await;
                }
            );
            let error = outcome.expect_err("real cross-doc engine nav before start must interrupt");
            assert_eq!(error.code(), "navigation_interrupted");
            assert!(!error.retryable());
        }
    });
}
