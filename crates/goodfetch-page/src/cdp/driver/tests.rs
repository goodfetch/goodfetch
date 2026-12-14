//! Unit tests for `Browser::retry_when_active` deadline bounding (#2328)
//! and `chrome-headless-shell` download event enablement (#3298).
#![expect(
    clippy::disallowed_methods,
    reason = "unit tests run on Tokio's paused clock and Clock::paused (ADR 0059)"
)]

use std::time::{Duration, UNIX_EPOCH};

use goodfetch_cdp::generated::page;
use goodfetch_cdp::{Failure, SessionId as TargetSession};
use goodfetch_engine::clock::Clock;
use serde_json::json;

use super::{Browser, replay};

/// `retry_when_active` bounds cumulative wait + retry time by the single
/// caller `limit` rather than multiplying `limit` across retries (#2328).
#[tokio::test(start_paused = true)]
async fn retry_when_active_bounds_cumulative_time_by_limit() {
    let clock = Clock::paused(UNIX_EPOCH);
    let ((connection, driver), mut played) = replay::connected();
    let browser = Browser::played(connection).with_clock(clock);
    let session = TargetSession(replay::SESSION.to_owned());
    let limit = Duration::from_secs(2);
    let started = clock.now();

    let server = async move {
        // 1. Initial command stalls 800ms then fails with PageNotActive.
        let first = played.command().await;
        clock.sleep(Duration::from_millis(800)).await;
        played
            .send(&[json!({
                "id": first["id"],
                "sessionId": replay::SESSION,
                "error": {
                    "code": -32000,
                    "message": "Not attached to an active page",
                }
            })])
            .await;

        // 2. Runtime.getIsolateId stalls indefinitely: must time out once
        //    cumulative elapsed reaches `limit` (2s), not 800ms + 2s.
        let wait_cmd = played.command().await;
        assert_eq!(wait_cmd["method"], json!("Runtime.getIsolateId"));
        played.hold().await;
    };

    let result = tokio::select! {
        res = browser.try_send_within(
            Some(&session),
            &page::GetFrameTreeParams {},
            limit,
        ) => res,
        _ = driver.run() => unreachable!("driver exits only when dropped"),
        () = server => unreachable!("server holds open"),
    };

    let elapsed = clock.now().saturating_duration_since(started);
    assert!(
        matches!(result, Err(Failure::TimedOut { ref method }) if method == "Page.getFrameTree"),
        "expected Failure::TimedOut for Page.getFrameTree, got {result:?}"
    );
    assert!(
        elapsed <= limit + Duration::from_millis(50),
        "cumulative time {elapsed:?} must stay within caller limit {limit:?}"
    );
}

/// When `Runtime.getIsolateId` answers partway through `limit` and the retried
/// command then stalls, the retry times out at the original `limit` deadline.
#[tokio::test(start_paused = true)]
async fn retry_when_active_bounds_retry_send_by_remaining_limit() {
    let clock = Clock::paused(UNIX_EPOCH);
    let ((connection, driver), mut played) = replay::connected();
    let browser = Browser::played(connection).with_clock(clock);
    let session = TargetSession(replay::SESSION.to_owned());
    let limit = Duration::from_secs(2);
    let started = clock.now();

    let server = async move {
        let first = played.command().await;
        clock.sleep(Duration::from_millis(500)).await;
        played
            .send(&[json!({
                "id": first["id"],
                "sessionId": replay::SESSION,
                "error": {
                    "code": -32000,
                    "message": "Not attached to an active page",
                }
            })])
            .await;

        let wait_cmd = played.command().await;
        assert_eq!(wait_cmd["method"], json!("Runtime.getIsolateId"));
        clock.sleep(Duration::from_millis(1000)).await;
        played
            .send(&[replay::answer(&wait_cmd, json!({ "id": "iso-1" }))])
            .await;

        // Retry arrives at t = 1500ms; only 500ms remain before `limit` (2s).
        let retry = played.command().await;
        assert_eq!(retry["method"], json!("Page.getFrameTree"));
        played.hold().await;
    };

    let result = tokio::select! {
        res = browser.try_send_within(
            Some(&session),
            &page::GetFrameTreeParams {},
            limit,
        ) => res,
        _ = driver.run() => unreachable!("driver exits only when dropped"),
        () = server => unreachable!("server holds open"),
    };

    let elapsed = clock.now().saturating_duration_since(started);
    assert!(
        matches!(result, Err(Failure::TimedOut { ref method }) if method == "Page.getFrameTree"),
        "expected Failure::TimedOut for Page.getFrameTree, got {result:?}"
    );
    assert!(
        elapsed <= limit + Duration::from_millis(50),
        "cumulative time {elapsed:?} must stay within caller limit {limit:?}"
    );
}

/// `enable_shell_download_events` sends `Browser.setDownloadBehavior` with
/// `behavior: "deny"` and `eventsEnabled: true`, scoped to `browserContextId`
/// when provided and omitting `downloadPath` (#3298).
#[tokio::test]
async fn enable_shell_download_events_sends_deny_with_events_enabled() {
    let ((connection, driver), mut played) = replay::connected();
    let browser = Browser::played(connection);
    let call = browser.opening();

    let (_, (first_res, second_res), (first_cmd, second_cmd)) = tokio::join!(
        driver.run(),
        async {
            let first = browser
                .enable_shell_download_events(Some("ctx-shell".to_owned()), &call)
                .await;
            let second = browser.enable_shell_download_events(None, &call).await;
            drop(browser);
            (first, second)
        },
        async {
            let first = played.command().await;
            played.send(&[replay::answer(&first, json!({}))]).await;
            let second = played.command().await;
            played.send(&[replay::answer(&second, json!({}))]).await;
            (first, second)
        },
    );

    first_res.expect("context-scoped setDownloadBehavior succeeds");
    second_res.expect("default-context setDownloadBehavior succeeds");
    assert_eq!(first_cmd["method"], json!("Browser.setDownloadBehavior"));
    assert_eq!(
        first_cmd["params"],
        json!({
            "behavior": "deny",
            "browserContextId": "ctx-shell",
            "eventsEnabled": true,
        })
    );
    assert_eq!(second_cmd["method"], json!("Browser.setDownloadBehavior"));
    assert_eq!(
        second_cmd["params"],
        json!({
            "behavior": "deny",
            "eventsEnabled": true,
        })
    );
}
