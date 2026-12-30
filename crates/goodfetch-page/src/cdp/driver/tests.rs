//! Unit tests for `Browser::retry_when_active` deadline bounding (#2328)
//! and `chrome-headless-shell` download event enablement (#3298).
#![expect(
    clippy::disallowed_methods,
    reason = "unit tests run on Tokio's paused clock and Clock::paused (ADR 0059)"
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use goodfetch_cdp::generated::{browser, page};
use goodfetch_cdp::{Failure, SessionId as TargetSession};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::egress::CdpUrlOrigin;
use goodfetch_engine::sync::{AtomicBool, Ordering};
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use serde_json::{Map, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::super::borrowed::CdpUrl;
use super::super::provider_limits::{PermitOutcome, ProviderLimits};
use super::{BorrowedBrowser, BorrowedSource, Browser, GpcDelivery, PageDriver, replay};
use crate::cdp::CdpPage;
use crate::emulation::SessionEmulation;
use crate::live_run::LiveRun;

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

fn page_not_active(command: &serde_json::Value) -> serde_json::Value {
    json!({
        "id": command["id"],
        "sessionId": replay::SESSION,
        "error": {
            "code": -32000,
            "message": "Not attached to an active page",
        }
    })
}

/// Pipelined `prepare_page` preserves `#2328`'s `Refusal::PageNotActive` retry
/// for page-setup and emulation commands and re-issues dependent
/// `Page.setLifecycleEventsEnabled` when `Page.enable` had to retry (#4054).
#[tokio::test(start_paused = true)]
async fn prepare_page_retries_on_page_not_active_and_reissues_dependent_lifecycle() {
    let clock = Clock::paused(UNIX_EPOCH);
    let ((connection, driver), mut played) = replay::connected();
    let browser = Browser::played(connection).with_clock(clock);
    let session = TargetSession(replay::SESSION.to_owned());

    let server = async move {
        let initial = [
            played.command().await,
            played.command().await,
            played.command().await,
            played.command().await,
            played.command().await,
        ];
        assert_eq!(
            initial.each_ref().map(|cmd| cmd["method"].clone()),
            [
                json!("Emulation.setFocusEmulationEnabled"),
                json!("Page.enable"),
                json!("Page.setLifecycleEventsEnabled"),
                json!("Network.enable"),
                json!("Emulation.setDeviceMetricsOverride"),
            ]
        );
        // `Page.enable` hits PageNotActive; the pipelined lifecycle command
        // fails because Page wasn't enabled yet; `Emulation.setDeviceMetricsOverride`
        // also hits PageNotActive.
        played
            .send(&[
                replay::answer(&initial[0], json!({})),
                page_not_active(&initial[1]),
                json!({
                    "id": initial[2]["id"],
                    "sessionId": replay::SESSION,
                    "error": {
                        "code": -32000,
                        "message": "Page agent needs to be enabled",
                    }
                }),
                replay::answer(&initial[3], json!({})),
                page_not_active(&initial[4]),
            ])
            .await;

        // Retry of `Page.enable` via `Runtime.getIsolateId`, followed by
        // re-issued `Page.setLifecycleEventsEnabled`.
        let wait_page = played.command().await;
        assert_eq!(wait_page["method"], json!("Runtime.getIsolateId"));
        played
            .send(&[replay::answer(&wait_page, json!({ "id": "iso-1" }))])
            .await;

        let retry_page = played.command().await;
        assert_eq!(retry_page["method"], json!("Page.enable"));
        played.send(&[replay::answer(&retry_page, json!({}))]).await;

        let resent_lifecycle = played.command().await;
        assert_eq!(
            resent_lifecycle["method"],
            json!("Page.setLifecycleEventsEnabled")
        );
        played
            .send(&[replay::answer(&resent_lifecycle, json!({}))])
            .await;

        // Retry of `Emulation.setDeviceMetricsOverride` via `Runtime.getIsolateId`.
        let wait_emul = played.command().await;
        assert_eq!(wait_emul["method"], json!("Runtime.getIsolateId"));
        played
            .send(&[replay::answer(&wait_emul, json!({ "id": "iso-2" }))])
            .await;

        let retry_emul = played.command().await;
        assert_eq!(
            retry_emul["method"],
            json!("Emulation.setDeviceMetricsOverride")
        );
        played.send(&[replay::answer(&retry_emul, json!({}))]).await;
        drop(played);
    };

    let (_, result, ()) = tokio::join!(
        driver.run(),
        async {
            let res = browser
                .prepare_page(&session, &SessionEmulation::default())
                .await;
            drop(browser);
            res
        },
        server,
    );
    result.unwrap();
}

/// Pipelined `take_styles_opening` retries `DOM.enable` on
/// `Refusal::PageNotActive` and re-sends `CSS.enable` after `DOM.enable`
/// succeeds so a stale pipelined `CSS.enable` rejection never fails page open
/// (#2328, #4054).
#[tokio::test(start_paused = true)]
async fn take_styles_opening_retries_dom_on_page_not_active_and_resends_css() {
    let ((connection, driver), mut played) = replay::connected();
    let page_driver = PageDriver::played(connection);

    let server = async move {
        let dom = played.command().await;
        let css = played.command().await;
        assert_eq!(dom["method"], json!("DOM.enable"));
        assert_eq!(css["method"], json!("CSS.enable"));

        played
            .send(&[
                page_not_active(&dom),
                json!({
                    "id": css["id"],
                    "sessionId": replay::SESSION,
                    "error": {
                        "code": -32000,
                        "message": "DOM agent needs to be enabled first",
                    }
                }),
            ])
            .await;

        let wait_dom = played.command().await;
        assert_eq!(wait_dom["method"], json!("Runtime.getIsolateId"));
        played
            .send(&[replay::answer(&wait_dom, json!({ "id": "iso-1" }))])
            .await;

        let retry_dom = played.command().await;
        assert_eq!(retry_dom["method"], json!("DOM.enable"));
        played.send(&[replay::answer(&retry_dom, json!({}))]).await;

        let resent_css = played.command().await;
        assert_eq!(resent_css["method"], json!("CSS.enable"));
        played.send(&[replay::answer(&resent_css, json!({}))]).await;
        drop(played);
    };

    let (_, result, ()) = tokio::join!(
        driver.run(),
        async {
            let res = CdpPage::of(&page_driver).take_styles_opening().await;
            drop(page_driver);
            res
        },
        server,
    );
    result.unwrap();
}

/// `take_styles_opening` keeps `DOM.enable` strictly ahead of `CSS.enable` on
/// the wire even when all 64 slots of the shared CDP command queue are full
/// when `DOM.enable` starts (#4054).
#[tokio::test(start_paused = true)]
async fn take_styles_opening_preserves_dom_before_css_when_queue_is_full() {
    const QUEUE_SLOTS: usize = 64;
    let ((connection, driver), mut played) = replay::connected();
    let filled: Vec<_> = (0..QUEUE_SLOTS)
        .map(|_| connection.start(None, &browser::GetVersionParams {}, Duration::from_secs(5)))
        .collect();
    let page_driver = PageDriver::played(connection);

    let server = async move {
        let mut methods = Vec::with_capacity(QUEUE_SLOTS + 2);
        for _ in 0..QUEUE_SLOTS + 2 {
            let command = played.command().await;
            let method = command["method"].as_str().unwrap_or_default().to_owned();
            let result = if method == "Browser.getVersion" {
                json!({
                    "protocolVersion": "1.3",
                    "product": "Chrome/156.0.8078.4",
                    "revision": "@test",
                    "userAgent": "Mozilla/5.0",
                    "jsVersion": "12.0",
                })
            } else {
                json!({})
            };
            methods.push(method);
            played.send(&[replay::answer(&command, result)]).await;
        }
        drop(played);
        methods
    };

    let (_, result, methods) = tokio::join!(
        driver.run(),
        async {
            let res = CdpPage::of(&page_driver).take_styles_opening().await;
            for answer in filled {
                answer.await.unwrap();
            }
            drop(page_driver);
            res
        },
        server,
    );
    result.unwrap();
    assert_eq!(
        &methods[QUEUE_SLOTS..],
        &["DOM.enable".to_owned(), "CSS.enable".to_owned()]
    );
}

/// When `Browser.setGlobalPrivacyControl` returns `-32000` (unsupported on
/// distribution Chromium 156), `enable_gpc_or_fallback` activates the fallback
/// instead of aborting with `browser_launch_failed`, and `prepare_page` sends
/// `Network.setExtraHTTPHeaders` (`Sec-GPC: 1`) plus a main-world
/// `Page.addScriptToEvaluateOnNewDocument` overriding
/// `navigator.globalPrivacyControl`.
#[tokio::test(start_paused = true)]
async fn unsupported_set_gpc_falls_back_to_sec_gpc_header_and_init_script() {
    let ((connection, driver), mut played) = replay::connected();
    let mut browser = Browser::played(connection);
    let session = TargetSession(replay::SESSION.to_owned());

    let server = async move {
        let gpc = played.command().await;
        assert_eq!(gpc["method"], json!("Browser.setGlobalPrivacyControl"));
        played
            .send(&[json!({
                "id": gpc["id"],
                "error": {
                    "code": -32000,
                    "message": "'Browser.setGlobalPrivacyControl' wasn't found",
                }
            })])
            .await;

        // `prepare_page` pipelines the 5 standard opening commands.
        let initial = [
            played.command().await,
            played.command().await,
            played.command().await,
            played.command().await,
            played.command().await,
        ];
        assert_eq!(
            initial.each_ref().map(|cmd| cmd["method"].clone()),
            [
                json!("Emulation.setFocusEmulationEnabled"),
                json!("Page.enable"),
                json!("Page.setLifecycleEventsEnabled"),
                json!("Network.enable"),
                json!("Emulation.setDeviceMetricsOverride"),
            ]
        );
        played
            .send(&initial.each_ref().map(|cmd| replay::answer(cmd, json!({}))))
            .await;

        // Followed by the GPC fallback header and init script.
        let extra_headers = played.command().await;
        assert_eq!(
            extra_headers["method"],
            json!("Network.setExtraHTTPHeaders")
        );
        assert_eq!(extra_headers["params"]["headers"]["Sec-GPC"], json!("1"));
        played
            .send(&[replay::answer(&extra_headers, json!({}))])
            .await;

        let init_script = played.command().await;
        assert_eq!(
            init_script["method"],
            json!("Page.addScriptToEvaluateOnNewDocument")
        );
        assert!(init_script["params"]["worldName"].is_null());
        assert_eq!(init_script["params"]["runImmediately"], json!(true));
        let source = init_script["params"]["source"]
            .as_str()
            .expect("source string");
        assert!(
            source.contains("globalPrivacyControl"),
            "fallback script must define navigator.globalPrivacyControl: {source}"
        );
        played
            .send(&[replay::answer(&init_script, json!({ "identifier": "1" }))])
            .await;
        drop(played);
    };

    let (_, result, ()) = tokio::join!(
        driver.run(),
        async {
            let delivery = browser.enable_gpc_or_fallback().await?;
            assert_eq!(
                delivery,
                GpcDelivery::PageFallback,
                "-32000 must enable GPC fallback"
            );
            browser.set_gpc_delivery(delivery);
            let res = browser
                .prepare_page(&session, &SessionEmulation::default())
                .await;
            drop(browser);
            res
        },
        server,
    );
    result.unwrap();
}

/// When `Browser.setGlobalPrivacyControl` succeeds natively, no fallback is
/// enabled and `prepare_page` sends neither `Network.setExtraHTTPHeaders` nor
/// an extra new-document script.
#[tokio::test(start_paused = true)]
async fn supported_set_gpc_keeps_native_path_without_extra_page_commands() {
    let ((connection, driver), mut played) = replay::connected();
    let browser = Browser::played(connection);
    let session = TargetSession(replay::SESSION.to_owned());

    let server = async move {
        let gpc = played.command().await;
        assert_eq!(gpc["method"], json!("Browser.setGlobalPrivacyControl"));
        played
            .send(&[replay::answer(&gpc, json!({ "gpc": true }))])
            .await;

        let initial = [
            played.command().await,
            played.command().await,
            played.command().await,
            played.command().await,
            played.command().await,
        ];
        assert_eq!(
            initial.each_ref().map(|cmd| cmd["method"].clone()),
            [
                json!("Emulation.setFocusEmulationEnabled"),
                json!("Page.enable"),
                json!("Page.setLifecycleEventsEnabled"),
                json!("Network.enable"),
                json!("Emulation.setDeviceMetricsOverride"),
            ]
        );
        played
            .send(&initial.each_ref().map(|cmd| replay::answer(cmd, json!({}))))
            .await;
        drop(played);
    };

    let (_, result, ()) = tokio::join!(
        driver.run(),
        async {
            let delivery = browser.enable_gpc_or_fallback().await?;
            assert_eq!(
                delivery,
                GpcDelivery::Native,
                "native CDP GPC must not activate fallback"
            );
            let res = browser
                .prepare_page(&session, &SessionEmulation::default())
                .await;
            drop(browser);
            res
        },
        server,
    );
    result.unwrap();
}

#[derive(Clone, Copy, Debug)]
enum TeardownPath {
    ReleaseProviderPermit,
    Stop,
    AbortConnect,
}

/// Closing a `cdp_url` `BorrowedBrowser` (`release_provider_permit`, `stop`, or
/// `abort_connect`) must cancel its connection and await `owner.stop()` —
/// waiting for the WebSocket close task to finish — BEFORE releasing or
/// abandoning its cloud-browser `ProviderPermit`, so a waiting Run cannot race
/// the provider's concurrent-session cap with an HTTP 429.
#[rstest]
#[case::release_provider_permit(TeardownPath::ReleaseProviderPermit)]
#[case::stop(TeardownPath::Stop)]
#[case::abort_connect(TeardownPath::AbortConnect)]
fn borrowed_browser_closes_connection_before_releasing_provider_permit(#[case] path: TeardownPath) {
    goodfetch_test_support::runtime().block_on(async {
        let env = TestEnv::new();
        let mut settings = Map::new();
        settings.insert(
            "politeness".to_owned(),
            json!({ "sharing": "shared" }),
        );
        let (live, engine) = LiveRun::start_with_settings(&env, settings).await;
        let resolved = live
            .run
            .identity
            .settings()
            .map(goodfetch_engine::settings::RunSettings::resolved)
            .expect("test Run has resolved settings");

        let url = "wss://provider.test/connect";
        let headers = BTreeMap::new();
        let limits = ProviderLimits::open(
            &live.run,
            Some(resolved),
            url,
            &headers,
            CancellationToken::new(),
        )
        .await
        .expect("ProviderLimits opens on shared Politeness");

        // Learn a provider ceiling of 1: hold permit1, then refuse permit2 with 429.
        let PermitOutcome::Granted(permit1) = limits.take().await else {
            panic!("expected first provider permit");
        };
        let PermitOutcome::Granted(permit2_refused) = limits.take().await else {
            panic!("expected second provider permit before 429");
        };
        permit2_refused.refused().await;

        let borrowed = BorrowedBrowser::new(
            Arc::clone(&live.run),
            BorrowedSource::CdpUrl(CdpUrl {
                url: url.to_owned(),
                headers,
                origin: CdpUrlOrigin {
                    layer: SettingsLayer::Run,
                    acting_for_model: false,
                },
                exclusive: true,
            }),
        );

        // Stand-in for `borrowed::bridge`: waits for `close_browser` cancellation,
        // then holds open until `allow_close_finish` before marking the WS closed.
        let close_started = Arc::new(Notify::new());
        let allow_close_finish = Arc::new(Notify::new());
        let ws_closed = Arc::new(AtomicBool::new(false));
        {
            let close_token = borrowed.close_browser.child_token();
            let close_started = Arc::clone(&close_started);
            let allow_close_finish = Arc::clone(&allow_close_finish);
            let ws_closed = Arc::clone(&ws_closed);
            borrowed.tasks().spawn(async move {
                close_token.cancelled().await;
                close_started.notify_one();
                allow_close_finish.notified().await;
                ws_closed.store(true, Ordering::Release);
            });
        }

        // Put permit1 into the slot (or pass it directly for `abort_connect`).
        let abort_permit = match path {
            TeardownPath::ReleaseProviderPermit | TeardownPath::Stop => {
                *borrowed.provider_permit.lock() = Some(permit1);
                None
            }
            TeardownPath::AbortConnect => Some(permit1),
        };

        // Start a second caller waiting for the single provider slot.
        let waiter_limits = Arc::clone(&limits);
        let waiter_ws_closed = Arc::clone(&ws_closed);
        let waiter = tokio::spawn(async move {
            let outcome = waiter_limits.take().await;
            let closed_when_woken = waiter_ws_closed.load(Ordering::Acquire);
            (outcome, closed_when_woken)
        });
        // Let the waiter register in Politeness before teardown begins.
        tokio::task::yield_now().await;

        let teardown = async {
            match path {
                TeardownPath::ReleaseProviderPermit => borrowed.release_provider_permit().await,
                TeardownPath::Stop => borrowed.stop().await,
                TeardownPath::AbortConnect => {
                    let ((connection, _driver), _played) = replay::connected();
                    let browser = Browser::played(connection);
                    borrowed.abort_connect(browser, abort_permit).await;
                }
            }
        };
        tokio::pin!(teardown);

        // Drive teardown until the bridge task observes cancellation (blocked on
        // `allow_close_finish`), verifying the waiter has NOT acquired the permit
        // while the WebSocket close is still in flight.
        tokio::select! {
            biased;
            () = &mut teardown => panic!("teardown must await owner.stop() before returning"),
            () = close_started.notified() => {}
            () = tokio::time::sleep(Duration::from_secs(2)) => {
                panic!("timed out waiting for close_browser cancellation");
            }
        }
        // Give the waiter task multiple scheduling turns while the WS close is still blocked.
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert!(
            !waiter.is_finished(),
            "provider permit must NOT be released before WebSocket close finishes ({path:?})"
        );
        assert!(
            !ws_closed.load(Ordering::Acquire),
            "bridge task should still be awaiting close completion"
        );

        // Now let the WebSocket close finish: teardown completes and releases the permit.
        allow_close_finish.notify_one();
        teardown.await;

        let (outcome, closed_when_woken) = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("waiter must wake after permit release")
            .expect("waiter task succeeded");
        assert!(
            matches!(outcome, PermitOutcome::Granted(_)),
            "waiter must be granted the provider permit once teardown finishes"
        );
        assert!(
            closed_when_woken,
            "WebSocket close must have completed BEFORE the waiting Run received the permit ({path:?})"
        );

        drop(live);
        engine.await;
    });
}

/// `CdpPage::stop_subresources()` must still send `Page.stopLoading` and
/// `Network.setBlockedURLs(["*"])` when the page's attempt lease has ended,
/// and must time out at `timeout.navigation` rather than stalling indefinitely
/// if the renderer wedges on `Network.setBlockedURLs` (#689, issue 1636).
#[tokio::test(start_paused = true)]
async fn stop_subresources_runs_when_lease_ended_and_bounds_wedged_renderer() {
    use goodfetch_engine::CallError;
    use goodfetch_engine::lease::{LeaseCheck, LeaseEnded};
    use goodfetch_protocol::connection::{CancelledBy, ClosedValue};
    use goodfetch_protocol::settings::TIMEOUT_NAVIGATION;

    use crate::page_value::{
        Admission, DocumentJudgment, DocumentResponse, Navigation, NavigationGate, PageValue,
        Permit, Sending,
    };

    #[derive(Debug)]
    struct AllowGate;
    impl NavigationGate for AllowGate {
        fn admit<'a>(&'a self, _navigation: &'a Navigation) -> Admission<'a> {
            Box::pin(std::future::ready(Ok(Permit::unlimited())))
        }
        fn sending<'a>(&'a self, _url: &'a str) -> Sending<'a> {
            Box::pin(std::future::ready(()))
        }
        fn judge_document<'a>(
            &'a self,
            _response: &'a DocumentResponse<'a>,
        ) -> DocumentJudgment<'a> {
            Box::pin(std::future::ready(Ok(())))
        }
        fn reads_document_body(&self) -> bool {
            false
        }
    }

    #[derive(Debug)]
    struct ExpiredLease;
    impl LeaseCheck for ExpiredLease {
        fn check(&self) -> Result<(), LeaseEnded> {
            Err(LeaseEnded::Lost)
        }
        fn withheld(&self, _ended: LeaseEnded, _method: &str) -> CallError {
            crate::errors::cancelled(CancelledBy::Client, ClosedValue::Page)
        }
    }

    // 1. Ended lease must NOT withhold Page.stopLoading or Network.setBlockedURLs.
    {
        let clock = Clock::paused(UNIX_EPOCH);
        let ((connection, driver), mut played) = replay::connected();
        let page = PageDriver::played(connection)
            .with_value(PageValue::new(AllowGate, ExpiredLease), clock);

        let (_, (), (first, second)) = tokio::join!(
            driver.run(),
            async {
                CdpPage::of(&page).stop_subresources().await;
                drop(page);
            },
            async {
                let first = tokio::time::timeout(Duration::from_secs(2), played.command())
                    .await
                    .expect("stop_subresources must send Page.stopLoading despite ended lease");
                played.send(&[replay::answer(&first, json!({}))]).await;
                let second = tokio::time::timeout(Duration::from_secs(2), played.command())
                    .await
                    .expect(
                        "stop_subresources must send Network.setBlockedURLs despite ended lease",
                    );
                played.send(&[replay::answer(&second, json!({}))]).await;
                drop(played);
                (first, second)
            },
        );
        assert_eq!(first["method"], json!("Page.stopLoading"));
        assert_eq!(second["method"], json!("Network.setBlockedURLs"));
        assert_eq!(second["params"]["urls"], json!(["*"]));
    }

    // 2. Wedged Network.setBlockedURLs must time out at timeout.navigation instead of hanging.
    {
        let clock = Clock::paused(UNIX_EPOCH);
        let ((connection, driver), mut played) = replay::connected();
        let page = PageDriver::played(connection)
            .with_value(PageValue::new(AllowGate, ExpiredLease), clock);
        let started = tokio::time::Instant::now();
        let expected_limit =
            goodfetch_engine::deadline::Deadline::declared(&TIMEOUT_NAVIGATION).duration();

        let server = async move {
            let stop = played.command().await;
            assert_eq!(stop["method"], json!("Page.stopLoading"));
            played.send(&[replay::answer(&stop, json!({}))]).await;
            let block = played.command().await;
            assert_eq!(block["method"], json!("Network.setBlockedURLs"));
            // Renderer wedges and never answers Network.setBlockedURLs.
            played.hold().await;
        };

        let cdp_page = CdpPage::of(&page);
        tokio::select! {
            () = cdp_page.stop_subresources() => {}
            _ = driver.run() => unreachable!("driver exits only when dropped"),
            () = server => unreachable!("server holds open"),
            () = tokio::time::sleep(expected_limit + Duration::from_secs(5)) => {
                panic!("stop_subresources stalled past navigation deadline ({expected_limit:?})");
            }
        }

        let elapsed = started.elapsed();
        assert!(
            elapsed >= expected_limit && elapsed <= expected_limit + Duration::from_secs(1),
            "expected stop_subresources to time out at navigation deadline {expected_limit:?}, elapsed {elapsed:?}"
        );
    }
}

#[derive(Debug)]
struct ExpiredLease;

impl goodfetch_engine::lease::LeaseCheck for ExpiredLease {
    fn check(&self) -> Result<(), goodfetch_engine::lease::LeaseEnded> {
        Err(goodfetch_engine::lease::LeaseEnded::Lost)
    }

    fn withheld(
        &self,
        _ended: goodfetch_engine::lease::LeaseEnded,
        method: &str,
    ) -> goodfetch_engine::CallError {
        goodfetch_engine::CallError::protocol(
            goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
            format!("lease lost before {method}"),
        )
    }
}

#[derive(Debug)]
struct NoopGate;

impl crate::page_value::NavigationGate for NoopGate {
    fn admit<'a>(
        &'a self,
        _navigation: &'a crate::page_value::Navigation,
    ) -> crate::page_value::Admission<'a> {
        Box::pin(std::future::ready(Ok(
            crate::page_value::Permit::unlimited(),
        )))
    }

    fn sending<'a>(&'a self, _url: &'a str) -> crate::page_value::Sending<'a> {
        Box::pin(std::future::ready(()))
    }

    fn judge_document<'a>(
        &'a self,
        _response: &'a crate::page_value::DocumentResponse<'a>,
    ) -> crate::page_value::DocumentJudgment<'a> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn reads_document_body(&self) -> bool {
        false
    }
}

/// Verifies `enable_lent_downloads` and `restore_lent_downloads` across
/// `HeadlessShell`, `Full`, `Borrowed` default context, `Borrowed` incognito
/// (`explicit_non_default_context == true`), and a popup attached from
/// borrowed incognito (`attach_popup` propagates `explicit_non_default_context`).
#[tokio::test]
async fn enable_and_restore_lent_downloads_context_and_behavior_matrix() {
    use std::path::Path;

    use super::{AttachedTarget, BrowserBuild, SessionEgress, SessionKey};

    enum ContextKind {
        LaunchedIsolated,
        BorrowedDefault,
        BorrowedIncognito,
    }

    struct Case {
        name: &'static str,
        context_kind: ContextKind,
        build: BrowserBuild,
        via_popup: bool,
        keep_events_enabled: bool,
        expected_context: Option<&'static str>,
        expected_restore_behavior: &'static str,
        expected_restore_events: bool,
    }

    let cases = [
        Case {
            name: "headless-shell-isolated",
            context_kind: ContextKind::LaunchedIsolated,
            build: BrowserBuild::HeadlessShell,
            via_popup: false,
            keep_events_enabled: false,
            expected_context: Some("ctx-1"),
            expected_restore_behavior: "deny",
            expected_restore_events: true,
        },
        Case {
            name: "full-launched-isolated-quiet",
            context_kind: ContextKind::LaunchedIsolated,
            build: BrowserBuild::Full,
            via_popup: false,
            keep_events_enabled: false,
            expected_context: Some("ctx-1"),
            expected_restore_behavior: "default",
            expected_restore_events: false,
        },
        Case {
            name: "full-launched-isolated-in-flight",
            context_kind: ContextKind::LaunchedIsolated,
            build: BrowserBuild::Full,
            via_popup: false,
            keep_events_enabled: true,
            expected_context: Some("ctx-1"),
            expected_restore_behavior: "default",
            expected_restore_events: true,
        },
        Case {
            name: "borrowed-default-context",
            context_kind: ContextKind::BorrowedDefault,
            build: BrowserBuild::Full,
            via_popup: false,
            keep_events_enabled: false,
            expected_context: None,
            expected_restore_behavior: "default",
            expected_restore_events: false,
        },
        Case {
            name: "borrowed-incognito-context",
            context_kind: ContextKind::BorrowedIncognito,
            build: BrowserBuild::Full,
            via_popup: false,
            keep_events_enabled: false,
            expected_context: Some("ctx-incognito"),
            expected_restore_behavior: "default",
            expected_restore_events: false,
        },
        Case {
            name: "borrowed-incognito-popup",
            context_kind: ContextKind::BorrowedIncognito,
            build: BrowserBuild::Full,
            via_popup: true,
            keep_events_enabled: false,
            expected_context: Some("ctx-incognito"),
            expected_restore_behavior: "default",
            expected_restore_events: false,
        },
    ];

    for case in cases {
        let (launched, default_context, explicit_non_default) = match case.context_kind {
            ContextKind::LaunchedIsolated => (true, false, false),
            ContextKind::BorrowedDefault => (false, true, false),
            ContextKind::BorrowedIncognito => (false, true, true),
        };
        let ((connection, driver), mut played) = replay::connected();
        let mut browser = Browser::played(connection);
        {
            let shared = Arc::get_mut(&mut browser.shared).unwrap();
            shared.launched = launched;
            shared.build = case.build;
            shared.default_context = default_context;
        }
        let ctx_name = case.expected_context.unwrap_or("ctx-default").to_owned();
        let browser_id = browser.id();
        let base_page = PageDriver::new(
            browser,
            TargetSession(replay::SESSION.to_owned()),
            SessionEgress::default(),
            ctx_name.clone(),
            replay::FRAME.to_owned(),
            SessionKey(0),
            explicit_non_default,
        );
        let page = if case.via_popup {
            let popup = base_page.attach_popup(AttachedTarget::played(
                browser_id,
                TargetSession("popup-sid".to_owned()),
                ctx_name.clone(),
                "popup-tid".to_owned(),
            ));
            drop(base_page);
            popup
        } else {
            base_page
        };
        let call = crate::errors::Call::Action {
            operation: "page.lend",
        };
        let staging = Path::new("/tmp/staging-case");

        let (_, enable_res, (enable_cmd, restore_cmd)) = tokio::join!(
            driver.run(),
            async {
                let res = page.enable_lent_downloads(staging, &call).await;
                page.restore_lent_downloads(case.keep_events_enabled, Duration::from_secs(5))
                    .await;
                drop(page);
                res
            },
            async {
                let enable_cmd = played.command().await;
                played.send(&[replay::answer(&enable_cmd, json!({}))]).await;
                let restore_cmd = played.command().await;
                played
                    .send(&[replay::answer(&restore_cmd, json!({}))])
                    .await;
                (enable_cmd, restore_cmd)
            },
        );

        enable_res.unwrap_or_else(|e| panic!("case {} enable failed: {e}", case.name));
        assert_eq!(enable_cmd["method"], json!("Browser.setDownloadBehavior"));
        assert_eq!(enable_cmd["params"]["behavior"], json!("allowAndName"));
        assert_eq!(
            enable_cmd["params"]["downloadPath"],
            json!(staging.display().to_string())
        );
        assert_eq!(enable_cmd["params"]["eventsEnabled"], json!(true));
        assert_eq!(
            enable_cmd["params"]
                .get("browserContextId")
                .and_then(|v| v.as_str()),
            case.expected_context,
            "case {} enable browserContextId mismatch: {enable_cmd}",
            case.name
        );

        assert_eq!(restore_cmd["method"], json!("Browser.setDownloadBehavior"));
        assert_eq!(
            restore_cmd["params"]["behavior"],
            json!(case.expected_restore_behavior),
            "case {} restore behavior mismatch: {restore_cmd}",
            case.name
        );
        assert_eq!(
            restore_cmd["params"]["eventsEnabled"],
            json!(case.expected_restore_events),
            "case {} restore eventsEnabled mismatch: {restore_cmd}",
            case.name
        );
        assert!(
            restore_cmd["params"].get("downloadPath").is_none(),
            "case {} restore must omit downloadPath: {restore_cmd}",
            case.name
        );
        assert_eq!(
            restore_cmd["params"]
                .get("browserContextId")
                .and_then(|v| v.as_str()),
            case.expected_context,
            "case {} restore browserContextId mismatch: {restore_cmd}",
            case.name
        );
    }
}

/// `frame_tree_contains_any` bypasses an expired attempt lease (unleased) and
/// stops promptly at `limit` when the browser stalls `Page.getFrameTree` (#806).
#[tokio::test(start_paused = true)]
async fn frame_tree_contains_any_is_bounded_and_unleased() {
    use std::collections::BTreeSet;

    // 1. With an expired lease installed, `frame_tree_contains_any` still
    //    succeeds instead of failing with `Failure::Withheld`.
    {
        let clock = Clock::paused(UNIX_EPOCH);
        let ((connection, driver), mut played) = replay::connected();
        let browser = Browser::played(connection).with_clock(clock);
        let page = PageDriver::new(
            browser,
            TargetSession(replay::SESSION.to_owned()),
            super::SessionEgress::default(),
            "ctx-1".to_owned(),
            replay::FRAME.to_owned(),
            super::SessionKey(0),
            false,
        )
        .with_value(
            crate::page_value::PageValue::new(NoopGate, ExpiredLease),
            clock,
        );
        let candidates = BTreeSet::from(["child-frame-1".to_owned()]);

        let (_, (hit, discovered), ()) = tokio::join!(
            driver.run(),
            async {
                let sessions = [page.main_document_key().0];
                let res = page
                    .probe_frame_trees(&sessions, &candidates, Duration::from_secs(2))
                    .await;
                drop(page);
                res
            },
            async {
                let cmd = played.command().await;
                assert_eq!(cmd["method"], json!("Page.getFrameTree"));
                played
                    .send(&[replay::answer(
                        &cmd,
                        json!({
                            "frameTree": {
                                "frame": {
                                    "id": replay::FRAME,
                                    "loaderId": "l1",
                                    "url": "https://example.test/",
                                    "domainAndRegistry": "example.test",
                                    "securityOrigin": "https://example.test",
                                    "mimeType": "text/html",
                                    "secureContextType": "Secure",
                                    "crossOriginIsolatedContextType": "NotIsolated",
                                    "gatedAPIFeatures": [],
                                },
                                "childFrames": [{
                                    "frame": {
                                        "id": "child-frame-1",
                                        "parentId": replay::FRAME,
                                        "loaderId": "l2",
                                        "url": "https://example.test/sub",
                                        "domainAndRegistry": "example.test",
                                        "securityOrigin": "https://example.test",
                                        "mimeType": "text/html",
                                        "secureContextType": "Secure",
                                        "crossOriginIsolatedContextType": "NotIsolated",
                                        "gatedAPIFeatures": [],
                                    }
                                }]
                            }
                        }),
                    )])
                    .await;
            },
        );
        assert!(
            hit,
            "expired lease must not withhold frame_tree_contains_any"
        );
        assert!(discovered.contains(&"child-frame-1".to_owned()));
    }

    // 2. When the browser withholds `Page.getFrameTree` forever, returns
    //    `(false, [])` promptly at `limit` on the paused clock.
    {
        let clock = Clock::paused(UNIX_EPOCH);
        let ((connection, driver), mut played) = replay::connected();
        let browser = Browser::played(connection).with_clock(clock);
        let page = PageDriver::new(
            browser,
            TargetSession(replay::SESSION.to_owned()),
            super::SessionEgress::default(),
            "ctx-1".to_owned(),
            replay::FRAME.to_owned(),
            super::SessionKey(0),
            false,
        );
        let candidates = BTreeSet::from(["missing-frame".to_owned()]);
        let limit = Duration::from_secs(2);
        let started = clock.now();

        let server = async move {
            let cmd = played.command().await;
            assert_eq!(cmd["method"], json!("Page.getFrameTree"));
            played.hold().await;
        };

        let sessions = [page.main_document_key().0];
        let (hit, discovered) = tokio::select! {
            res = page.probe_frame_trees(&sessions, &candidates, limit) => res,
            _ = driver.run() => unreachable!("driver exits only when dropped"),
            () = server => unreachable!("server holds open"),
        };

        let elapsed = clock.now().saturating_duration_since(started);
        assert!(!hit);
        assert_eq!(discovered, Vec::<String>::new());
        assert!(
            elapsed <= limit + Duration::from_millis(50),
            "bounded lookup elapsed {elapsed:?} exceeded limit {limit:?}"
        );
    }
}
