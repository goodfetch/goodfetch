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

#[test]
fn record_secret_node_normalizes_main_session_to_none() {
    goodfetch_test_support::runtime().block_on(async {
        let ((connection, driver), mut played) = replay::connected();
        let page = PageDriver::played(connection);
        let main_session = TargetSession(replay::SESSION.to_owned());
        let oopif_session = TargetSession("OOPIF-SESSION-1".to_owned());

        // 1. Storage & query normalization on PageDriver.
        page.record_secret_node(Some(replay::SESSION.to_owned()), 101);
        page.record_secret_node(None, 102);
        page.record_secret_node(Some("OOPIF-SESSION-1".to_owned()), 201);

        let main_nodes = page.secret_nodes_for_session(None);
        assert!(
            main_nodes.contains(&101) && main_nodes.contains(&102) && !main_nodes.contains(&201),
            "main-session Secret nodes must canonicalize to session=None: {main_nodes:?}"
        );
        assert_eq!(
            page.secret_nodes_for_session(Some(replay::SESSION)),
            main_nodes,
            "querying with explicit main session ID must return the same canonical None bucket"
        );
        let oopif_nodes = page.secret_nodes_for_session(Some("OOPIF-SESSION-1"));
        assert!(
            oopif_nodes.contains(&201) && !oopif_nodes.contains(&101),
            "OOPIF Secret nodes must remain isolated under their OOPIF session ID: {oopif_nodes:?}"
        );

        // 2. Producer normalization in `CdpPage::take_guard_focused_backend_node_id`:
        //    same-origin child frame passes `Some(&main_session)` -> returns `(None, id)`;
        //    cross-origin OOPIF passes `Some(&oopif_session)` -> returns `(Some(oopif), id)`.
        let ((), (main_res, oopif_res)) = tokio::join!(
            async {
                driver.run().await;
            },
            async {
                let server = async {
                    for (expected_session, backend_id) in
                        [(replay::SESSION, 301_i64), ("OOPIF-SESSION-1", 401_i64)]
                    {
                        let eval = played.command().await;
                        assert_eq!(eval["method"], json!("Runtime.evaluate"));
                        assert_eq!(eval["sessionId"], json!(expected_session));
                        played
                            .send(&[json!({
                                "id": eval["id"],
                                "sessionId": expected_session,
                                "result": {
                                    "result": { "type": "object", "objectId": "obj-1" }
                                }
                            })])
                            .await;

                        let desc = played.command().await;
                        assert_eq!(desc["method"], json!("DOM.describeNode"));
                        assert_eq!(desc["sessionId"], json!(expected_session));
                        played
                            .send(&[json!({
                                "id": desc["id"],
                                "sessionId": expected_session,
                                "result": {
                                    "node": {
                                        "nodeId": 1,
                                        "backendNodeId": backend_id,
                                        "nodeType": 1,
                                        "nodeName": "INPUT",
                                        "localName": "input",
                                        "nodeValue": ""
                                    }
                                }
                            })])
                            .await;

                        let rel = played.command().await;
                        assert_eq!(rel["method"], json!("Runtime.releaseObject"));
                        assert_eq!(rel["sessionId"], json!(expected_session));
                        played
                            .send(&[json!({
                                "id": rel["id"],
                                "sessionId": expected_session,
                                "result": {}
                            })])
                            .await;
                    }
                    drop(played);
                };
                let client = async {
                    let (main_res, oopif_res) = {
                        let cdp = CdpPage::of(&page);
                        let main_res = cdp
                            .take_guard_focused_backend_node_id(Some(&main_session), 7)
                            .await;
                        let oopif_res = cdp
                            .take_guard_focused_backend_node_id(Some(&oopif_session), 9)
                            .await;
                        (main_res, oopif_res)
                    };
                    drop(page);
                    (main_res, oopif_res)
                };
                let ((), res) = tokio::join!(server, client);
                res
            }
        );

        assert_eq!(
            main_res,
            Some((None, 301)),
            "same-origin child frame using main session must normalize to session=None"
        );
        assert_eq!(
            oopif_res,
            Some((Some("OOPIF-SESSION-1".to_owned()), 401)),
            "OOPIF target session must keep its OOPIF session ID"
        );
    });
}
