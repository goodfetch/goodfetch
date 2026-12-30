//! Unit tests for the Wall allowance policy, withholds-content test, refetch
//! eligibility/stops, and `setting_locked` refusals (ADR 0052; ticket #757).

use goodfetch_clean_up_rules::walls::{WITHHOLDS_CONTENT_MIN_WORDS, withholds_content};
use goodfetch_engine::settings::{Layers, Policy, Resolved, Values, resolve as resolve_settings};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::settings::{SETTING_LOCKED, SettingsLayer, WALL_REFETCH_DOMAINS};
use serde_json::{Map, Value, json};

use super::{OnWall, RefetchEligibility, WallPolicy, refuse_refetch_answer_widening};
use crate::wall_state::{RefetchSkipReason, RunWalls};

fn values(layer: SettingsLayer, settings: &Value) -> Values {
    let nested: Map<String, Value> = serde_json::from_value(settings.clone()).expect("an object");
    Values::read(layer, &nested, Product::Collie).expect("settings read")
}

fn resolved(operator_policy: &Value, user_configuration: &Value) -> Resolved {
    let layers = Layers {
        operator_policy: Policy {
            settings: values(SettingsLayer::OperatorPolicy, operator_policy),
            ..Policy::default()
        },
        user_configuration: values(SettingsLayer::UserConfiguration, user_configuration),
        ..Layers::default()
    };
    resolve_settings(&layers, Product::Collie, Product::Collie).expect("valid settings")
}

/// Covers: `story:5-102`, `setting:wall.domains`, `setting:wall.refetch_domains`, `setting:wall.denied_domains`, `setting:wall.on_wall`
#[test]
fn denied_domains_always_win_over_wall_domains_and_refetch_domains_including_star() {
    let settings = resolved(
        &json!({ "wall": { "denied_domains": ["blocked.test"] } }),
        &json!({
            "wall": {
                "domains": ["*"],
                "refetch_domains": ["*"],
                "on_wall": "ask",
            }
        }),
    );
    let policy = WallPolicy::of(&settings);

    assert!(policy.is_allowed("allowed.test"));
    assert!(policy.is_refetch_allowed("allowed.test"));
    assert_eq!(policy.on_wall_for("allowed.test"), OnWall::Ask);

    assert!(policy.is_denied("blocked.test"));
    assert!(!policy.is_allowed("blocked.test"));
    assert!(!policy.is_refetch_allowed("blocked.test"));
    // Denied domain forces `wall.on_wall = ask` to act as `report`.
    assert_eq!(policy.on_wall_for("blocked.test"), OnWall::Report);
}

/// Covers: `story:5-102`, `setting:wall.refetch_domains`
#[test]
fn refetch_runs_at_most_once_per_page_and_respects_logged_in_identified_exit_and_stop() {
    let walls = RunWalls::default();
    let session: SessionId = serde_json::from_value(json!("s1")).expect("session id");
    let ok = RefetchEligibility {
        logged_in: false,
        identified: false,
        exit_kept: true,
    };

    assert_eq!(
        walls.try_begin_refetch(
            "https://news.test/a",
            "news.test",
            &session,
            RefetchEligibility {
                logged_in: true,
                ..ok
            }
        ),
        Err(RefetchSkipReason::LoggedIn)
    );
    assert_eq!(
        walls.try_begin_refetch(
            "https://news.test/a",
            "news.test",
            &session,
            RefetchEligibility {
                identified: true,
                ..ok
            }
        ),
        Err(RefetchSkipReason::Identified)
    );
    assert_eq!(
        walls.try_begin_refetch(
            "https://news.test/a",
            "news.test",
            &session,
            RefetchEligibility {
                exit_kept: false,
                ..ok
            }
        ),
        Err(RefetchSkipReason::ExitNotKept)
    );

    // First refetch succeeds; second for the same URL is skipped.
    assert_eq!(
        walls.try_begin_refetch("https://news.test/a", "news.test", &session, ok),
        Ok(())
    );
    assert!(walls.session_cleared(&session, "news.test"));
    assert_eq!(
        walls.try_begin_refetch("https://news.test/a", "news.test", &session, ok),
        Err(RefetchSkipReason::AlreadyRefetched)
    );

    // Stopping the domain stops any new page on that domain for the rest of the run.
    walls.mark_stopped("news.test");
    assert!(walls.is_stopped("news.test"));
    assert_eq!(
        walls.try_begin_refetch("https://news.test/b", "news.test", &session, ok),
        Err(RefetchSkipReason::StoppedForDomain)
    );

    // Audit dedup: once per (run, domain).
    assert!(walls.mark_audited("news.test"));
    assert!(!walls.mark_audited("news.test"));
}

/// Covers: `story:5-102`, `error:setting_locked`, `setting:wall.refetch_domains`
#[test]
fn widening_wall_refetch_domains_by_answer_is_refused_with_setting_locked() {
    let err = refuse_refetch_answer_widening(SettingsLayer::Run);
    assert_eq!(err.code(), SETTING_LOCKED.name);
    assert_eq!(
        err.details().expect("details")["key"],
        WALL_REFETCH_DOMAINS.name
    );

    // Withholds-content test: paid section empty OR < 150 words.
    assert!(withholds_content(true, true, 500));
    assert!(withholds_content(true, false, 149));
    assert!(!withholds_content(true, false, WITHHOLDS_CONTENT_MIN_WORDS));
    assert!(!withholds_content(false, true, 0));
}

/// Regression for #4900 (R3 N1): `attempt_refetch` clears any prior cached
/// observation before `clear_site_data_and_reload_uncached` and records the
/// reloaded live document's observation so `PageOwner::observed_at` refreshes
/// from cached `T1` to the live clock.
#[test]
fn attempt_refetch_refreshes_cached_observation_to_live_clock() {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::{Duration, UNIX_EPOCH};

    use goodfetch_engine::metrics::Metrics;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::connection::CLOSED;
    use goodfetch_protocol::page::{PageId, PageResponse};
    use goodfetch_test_support::{TestEnv, runtime};
    use tokio::sync::watch;

    use super::{WallContext, WallKind, attempt_refetch};
    use crate::blocks::BlockClassifier;
    use crate::cdp::driver::replay::{FRAME, answer, event};
    use crate::dialogs::Dialogs;
    use crate::gesture_order::GestureOrder;
    use crate::interception::NavigationObservation;
    use crate::interception::tests::{hold_serving_with_state, session_side};
    use crate::live_run::{LiveRun, Served, played_page};
    use crate::page_events::tests::started;
    use crate::page_owner::PageOwner;
    use crate::page_owner::tests::parts;

    struct NoBlocks;
    impl BlockClassifier for NoBlocks {
        fn markers(&self, _status: u16) -> &'static [&'static str] {
            &[]
        }
        fn classify(
            &self,
            _response: &PageResponse,
            _party: crate::blocks::Party,
            _markers: &str,
        ) -> Option<crate::blocks::Block> {
            None
        }
    }

    let t1 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let page_id = PageId("page-wall-refetch-obs".to_owned());
    let session_id: SessionId = serde_json::from_value(json!("s-refetch-obs")).unwrap();
    let url = "https://news.test/article";

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = Arc::new(watch::Sender::new(page_id.clone()));
        let session_interception = session_side();
        let (interception, state) =
            hold_serving_with_state(&cell.subscribe(), &session_interception);
        let page_parts = parts(
            (&cell, &driver, &live),
            &Dialogs::default(),
            (started(cell.subscribe(), &driver, &live), interception),
        );

        let body = async {
            let task_owner = TaskOwner::root(BlockingPolicy::Inline);
            let owner = PageOwner::start(
                (&task_owner, task_owner.child()),
                &tracing::Span::none(),
                (page_parts, GestureOrder::new().0),
                goodfetch_engine::CallError::new(&CLOSED, "closed", &json!({ "page_id": page_id })),
                &Metrics::default(),
            );

            // Initial cached navigation observation at T1.
            let clock = live.run.identity.clock();
            state.note_navigation_observation(Some("loader-cached"), NavigationObservation::At(t1));
            owner.record_navigation_observation(&clock, Some("loader-cached"));
            assert_eq!(owner.observed_at(&clock), Some(t1));

            let response = PageResponse {
                url: url.to_owned(),
                status: 200,
                status_text: "OK".to_owned(),
                headers: BTreeMap::new(),
                encoding: None,
                from_service_worker: false,
                request_id: "loader-cached".to_owned(),
                redirect_chain: Vec::new(),
            };
            let blocks = NoBlocks;
            let ctx = WallContext {
                run: &live.run,
                session: &session_id,
                page_id: &page_id,
                driver: &driver,
                owner: &owner,
                blocks: &blocks,
            };
            let eligibility = RefetchEligibility {
                logged_in: false,
                identified: false,
                exit_kept: true,
            };

            let ((), ()) = tokio::join!(
                attempt_refetch(
                    &ctx,
                    &response,
                    "news.test",
                    WallKind::Paywall,
                    eligibility,
                    |_reloaded| async { false },
                ),
                async {
                    // Snapshot first-served document before clearing & reloading.
                    let world = played.command().await;
                    assert_eq!(world["method"], "Page.createIsolatedWorld");
                    assert!(
                        played
                            .send(&[answer(&world, json!({ "executionContextId": 1 }))])
                            .await
                    );
                    let snap = played.command().await;
                    assert_eq!(snap["method"], "Runtime.callFunctionOn");
                    assert!(
                        played
                            .send(&[answer(
                                &snap,
                                json!({ "result": { "type": "string", "value": "<html><title>Short paywall</title></html>" } }),
                            )])
                            .await
                    );

                    let clear = played.command().await;
                    assert_eq!(clear["method"], "Storage.clearDataForOrigin");
                    assert!(played.send(&[answer(&clear, json!({}))]).await);

                    let reload = played.command().await;
                    assert_eq!(reload["method"], "Page.reload");
                    assert!(played.send(&[answer(&reload, json!({}))]).await);

                    assert!(
                        played
                            .send(&[
                                event(
                                    "Page.frameStartedNavigating",
                                    json!({
                                        "frameId": FRAME,
                                        "url": url,
                                        "loaderId": "loader-refetched",
                                        "navigationType": "differentDocument",
                                    }),
                                ),
                                event(
                                    "Network.requestWillBeSent",
                                    json!({
                                        "requestId": "loader-refetched",
                                        "loaderId": "loader-refetched",
                                        "documentURL": url,
                                        "request": { "url": url, "method": "GET", "headers": {} },
                                        "timestamp": 1.0,
                                        "wallTime": 1.0,
                                        "initiator": { "type": "other" },
                                        "type": "Document",
                                        "frameId": FRAME
                                    }),
                                ),
                                event(
                                    "Network.responseReceived",
                                    json!({
                                        "requestId": "loader-refetched",
                                        "loaderId": "loader-refetched",
                                        "timestamp": 1.1,
                                        "type": "Document",
                                        "response": {
                                            "url": url,
                                            "status": 200,
                                            "statusText": "OK",
                                            "headers": { "content-type": "text/html" },
                                            "mimeType": "text/html",
                                            "fromDiskCache": false,
                                            "fromServiceWorker": false
                                        },
                                        "frameId": FRAME
                                    }),
                                ),
                                event(
                                    "Page.frameNavigated",
                                    json!({
                                        "frame": {
                                            "id": FRAME,
                                            "loaderId": "loader-refetched",
                                            "url": url,
                                            "domainAndRegistry": "news.test",
                                            "securityOrigin": "https://news.test",
                                            "mimeType": "text/html",
                                            "secureContextType": "Secure",
                                            "crossOriginIsolatedContextType": "NotIsolated",
                                            "gatedAPIFeatures": [],
                                        },
                                        "type": "Navigation"
                                    }),
                                ),
                                event(
                                    "Page.lifecycleEvent",
                                    json!({
                                        "frameId": FRAME,
                                        "loaderId": "loader-refetched",
                                        "name": "load",
                                        "timestamp": 1.2
                                    }),
                                ),
                            ])
                            .await
                    );
                }
            );

            let after = owner
                .observed_at(&clock)
                .expect("refetched live document must have a live observation timestamp");
            assert_ne!(
                after, t1,
                "attempt_refetch must replace stale cached T1 with the live refetch observation"
            );
            task_owner.stop().await;
        };

        tokio::select! {
            biased;
            () = body => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }
        drop(live);
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}

/// A Challenge (403 interstitial) returned by a Wall allowance refetch stops
/// refetching with cause `"challenge"` (never `"http_403"`), marks the
/// refetched document judged so no later page call triggers `judge_unjudged`
/// or the Challenge ladder, and leaves `RunWalls::is_stopped` set (ADR 0052;
/// ticket #1071).
#[test]
fn attempt_refetch_challenge_stops_with_challenge_cause_and_marks_document_judged() {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use goodfetch_engine::metrics::Metrics;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::block::BlockCause;
    use goodfetch_protocol::connection::CLOSED;
    use goodfetch_protocol::page::{PageId, PageResponse};
    use goodfetch_test_support::{TestEnv, runtime};
    use tokio::sync::watch;

    use super::{WallContext, WallKind, attempt_refetch};
    use crate::blocks::{Block, BlockClassifier};
    use crate::cdp::driver::replay::{FRAME, answer, event};
    use crate::dialogs::Dialogs;
    use crate::gesture_order::GestureOrder;
    use crate::interception::tests::{hold_serving_with_state, session_side};
    use crate::live_run::{LiveRun, Served, played_page};
    use crate::page_events::tests::started;
    use crate::page_owner::PageOwner;
    use crate::page_owner::tests::parts;

    struct ChallengeOn403;
    impl BlockClassifier for ChallengeOn403 {
        fn markers(&self, _status: u16) -> &'static [&'static str] {
            &[]
        }
        fn classify(
            &self,
            response: &PageResponse,
            _party: crate::blocks::Party,
            _markup: &str,
        ) -> Option<Block> {
            (response.status == 403
                && response
                    .headers
                    .get("cf-mitigated")
                    .is_some_and(|v| v == "challenge"))
            .then_some(Block {
                cause: BlockCause::Challenge,
                rule: "cloudflare-interstitial",
            })
        }
    }

    let page_id = PageId("page-wall-refetch-chal".to_owned());
    let session_id: SessionId = serde_json::from_value(json!("s-refetch-chal")).unwrap();
    let url = "https://news.test/article";

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = Arc::new(watch::Sender::new(page_id.clone()));
        let session_interception = session_side();
        let (interception, _state) =
            hold_serving_with_state(&cell.subscribe(), &session_interception);
        let page_parts = parts(
            (&cell, &driver, &live),
            &Dialogs::default(),
            (started(cell.subscribe(), &driver, &live), interception),
        );

        let body = async {
            let task_owner = TaskOwner::root(BlockingPolicy::Inline);
            let owner = PageOwner::start(
                (&task_owner, task_owner.child()),
                &tracing::Span::none(),
                (page_parts, GestureOrder::new().0),
                goodfetch_engine::CallError::new(&CLOSED, "closed", &json!({ "page_id": page_id })),
                &Metrics::default(),
            );

            let response = PageResponse {
                url: url.to_owned(),
                status: 200,
                status_text: "OK".to_owned(),
                headers: BTreeMap::new(),
                encoding: None,
                from_service_worker: false,
                request_id: "loader-initial".to_owned(),
                redirect_chain: Vec::new(),
            };
            let blocks = ChallengeOn403;
            let ctx = WallContext {
                run: &live.run,
                session: &session_id,
                page_id: &page_id,
                driver: &driver,
                owner: &owner,
                blocks: &blocks,
            };
            let eligibility = RefetchEligibility {
                logged_in: false,
                identified: false,
                exit_kept: true,
            };

            let ((), ()) = tokio::join!(
                attempt_refetch(
                    &ctx,
                    &response,
                    "news.test",
                    WallKind::Paywall,
                    eligibility,
                    |_reloaded| async { false },
                ),
                async {
                    // Snapshot first-served document before clearing & reloading.
                    let world = played.command().await;
                    assert_eq!(world["method"], "Page.createIsolatedWorld");
                    assert!(
                        played
                            .send(&[answer(&world, json!({ "executionContextId": 1 }))])
                            .await
                    );
                    let snap = played.command().await;
                    assert_eq!(snap["method"], "Runtime.callFunctionOn");
                    assert!(
                        played
                            .send(&[answer(
                                &snap,
                                json!({ "result": { "type": "string", "value": "<!DOCTYPE html><html><head><title>Short paywall</title></head><body>Teaser</body></html>" } }),
                            )])
                            .await
                    );

                    let clear = played.command().await;
                    assert_eq!(clear["method"], "Storage.clearDataForOrigin");
                    assert!(played.send(&[answer(&clear, json!({}))]).await);

                    let reload = played.command().await;
                    assert_eq!(reload["method"], "Page.reload");
                    assert!(played.send(&[answer(&reload, json!({}))]).await);

                    assert!(
                        played
                            .send(&[
                                event(
                                    "Page.frameStartedNavigating",
                                    json!({
                                        "frameId": FRAME,
                                        "url": url,
                                        "loaderId": "loader-refetched-chal",
                                        "navigationType": "differentDocument",
                                    }),
                                ),
                                event(
                                    "Network.requestWillBeSent",
                                    json!({
                                        "requestId": "loader-refetched-chal",
                                        "loaderId": "loader-refetched-chal",
                                        "documentURL": url,
                                        "request": {
                                            "url": url,
                                            "method": "GET",
                                            "headers": {},
                                            "initialPriority": "VeryHigh",
                                            "referrerPolicy": "strict-origin-when-cross-origin"
                                        },
                                        "timestamp": 1.0,
                                        "wallTime": 1.0,
                                        "initiator": { "type": "other" },
                                        "redirectHasExtraInfo": false,
                                        "type": "Document",
                                        "frameId": FRAME
                                    }),
                                ),
                                event(
                                    "Network.responseReceived",
                                    json!({
                                        "requestId": "loader-refetched-chal",
                                        "loaderId": "loader-refetched-chal",
                                        "timestamp": 1.1,
                                        "type": "Document",
                                        "response": {
                                            "url": url,
                                            "status": 403,
                                            "statusText": "Forbidden",
                                            "headers": {
                                                "content-type": "text/html",
                                                "cf-mitigated": "challenge"
                                            },
                                            "mimeType": "text/html",
                                            "charset": "utf-8",
                                            "connectionReused": false,
                                            "connectionId": 1.0,
                                            "encodedDataLength": 64.0,
                                            "securityState": "neutral",
                                            "fromDiskCache": false,
                                            "fromServiceWorker": false
                                        },
                                        "hasExtraInfo": false,
                                        "frameId": FRAME
                                    }),
                                ),
                                event(
                                    "Network.loadingFinished",
                                    json!({
                                        "requestId": "loader-refetched-chal",
                                        "timestamp": 1.15,
                                        "encodedDataLength": 64.0
                                    }),
                                ),
                                event(
                                    "Page.frameNavigated",
                                    json!({
                                        "frame": {
                                            "id": FRAME,
                                            "loaderId": "loader-refetched-chal",
                                            "url": url,
                                            "domainAndRegistry": "news.test",
                                            "securityOrigin": "https://news.test",
                                            "mimeType": "text/html",
                                            "secureContextType": "Secure",
                                            "crossOriginIsolatedContextType": "NotIsolated",
                                            "gatedAPIFeatures": [],
                                        },
                                        "type": "Navigation"
                                    }),
                                ),
                                event(
                                    "Page.lifecycleEvent",
                                    json!({
                                        "frameId": FRAME,
                                        "loaderId": "loader-refetched-chal",
                                        "name": "load",
                                        "timestamp": 1.2
                                    }),
                                ),
                            ])
                            .await
                    );

                    // Refused refetch must stop loading and restore the first-served document.
                    let stop = played.command().await;
                    assert_eq!(stop["method"], "Page.stopLoading");
                    assert!(played.send(&[answer(&stop, json!({}))]).await);

                    let restore = played.command().await;
                    assert_eq!(restore["method"], "Page.reload");
                    assert!(played.send(&[answer(&restore, json!({}))]).await);

                    assert!(
                        played
                            .send(&[
                                event(
                                    "Page.frameStartedNavigating",
                                    json!({
                                        "frameId": FRAME,
                                        "url": url,
                                        "loaderId": "loader-restored",
                                        "navigationType": "differentDocument",
                                    }),
                                ),
                                event(
                                    "Network.requestWillBeSent",
                                    json!({
                                        "requestId": "loader-restored",
                                        "loaderId": "loader-restored",
                                        "documentURL": url,
                                        "request": {
                                            "url": url,
                                            "method": "GET",
                                            "headers": {},
                                            "initialPriority": "VeryHigh",
                                            "referrerPolicy": "strict-origin-when-cross-origin"
                                        },
                                        "timestamp": 2.0,
                                        "wallTime": 2.0,
                                        "initiator": { "type": "other" },
                                        "redirectHasExtraInfo": false,
                                        "type": "Document",
                                        "frameId": FRAME
                                    }),
                                ),
                                event(
                                    "Network.responseReceived",
                                    json!({
                                        "requestId": "loader-restored",
                                        "loaderId": "loader-restored",
                                        "timestamp": 2.1,
                                        "type": "Document",
                                        "response": {
                                            "url": url,
                                            "status": 200,
                                            "statusText": "OK",
                                            "headers": { "content-type": "text/html; charset=utf-8" },
                                            "mimeType": "text/html",
                                            "charset": "utf-8",
                                            "connectionReused": false,
                                            "connectionId": 2.0,
                                            "encodedDataLength": 84.0,
                                            "securityState": "neutral",
                                            "fromDiskCache": false,
                                            "fromServiceWorker": false
                                        },
                                        "hasExtraInfo": false,
                                        "frameId": FRAME
                                    }),
                                ),
                                event(
                                    "Network.loadingFinished",
                                    json!({
                                        "requestId": "loader-restored",
                                        "timestamp": 2.15,
                                        "encodedDataLength": 84.0
                                    }),
                                ),
                                event(
                                    "Page.frameNavigated",
                                    json!({
                                        "frame": {
                                            "id": FRAME,
                                            "loaderId": "loader-restored",
                                            "url": url,
                                            "domainAndRegistry": "news.test",
                                            "securityOrigin": "https://news.test",
                                            "mimeType": "text/html",
                                            "secureContextType": "Secure",
                                            "crossOriginIsolatedContextType": "NotIsolated",
                                            "gatedAPIFeatures": [],
                                        },
                                        "type": "Navigation"
                                    }),
                                ),
                                event(
                                    "Page.lifecycleEvent",
                                    json!({
                                        "frameId": FRAME,
                                        "loaderId": "loader-restored",
                                        "name": "load",
                                        "timestamp": 2.2
                                    }),
                                ),
                            ])
                            .await
                    );
                }
            );

            assert!(live.run.walls.is_stopped("news.test"));
            let stops = live
                .run
                .engine
                .run_index()
                .refetch_stops_for_run_domain(live.run.identity.id(), "news.test")
                .await
                .expect("refetch_stops reads");
            assert_eq!(stops.len(), 1);
            assert_eq!(
                stops[0].cause, "challenge",
                "403 Challenge on Wall refetch must stop with cause `challenge`, not `http_403`"
            );
            assert!(
                owner.take_unjudged_document().is_none(),
                "restored document must be marked judged so no next page call runs the Challenge ladder"
            );
            task_owner.stop().await;
        };

        tokio::select! {
            biased;
            () = body => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }
        drop(live);
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}

/// A withholding Consent wall left by the Consent prompt runner on a Wall
/// refetch stops refetching with cause `"consent_required"`, consumes the
/// Consent wall so it is not raised over the restored first-served page, and
/// stops loading & restores the first-served document (ADR 0052; #1071).
#[test]
fn attempt_refetch_withholding_consent_wall_stops_with_consent_required_and_restores() {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use goodfetch_engine::metrics::Metrics;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::connection::CLOSED;
    use goodfetch_protocol::page::{PageId, PageResponse};
    use goodfetch_test_support::{TestEnv, runtime};
    use tokio::sync::watch;

    use super::{WallContext, WallKind, attempt_refetch};
    use crate::blocks::BlockClassifier;
    use crate::cdp::driver::replay::{FRAME, answer, event};
    use crate::consent_walls::Wall as ConsentWall;
    use crate::dialogs::Dialogs;
    use crate::gesture_order::GestureOrder;
    use crate::interception::tests::{hold_serving_with_state, session_side};
    use crate::live_run::{LiveRun, Served, played_page};
    use crate::page_events::tests::started;
    use crate::page_owner::PageOwner;
    use crate::page_owner::tests::parts;

    struct NoBlocks;
    impl BlockClassifier for NoBlocks {
        fn markers(&self, _status: u16) -> &'static [&'static str] {
            &[]
        }
        fn classify(
            &self,
            _response: &PageResponse,
            _party: crate::blocks::Party,
            _markup: &str,
        ) -> Option<crate::blocks::Block> {
            None
        }
    }

    let page_id = PageId("page-wall-refetch-consent".to_owned());
    let session_id: SessionId = serde_json::from_value(json!("s-refetch-consent")).unwrap();
    let url = "https://consent-news.test/article";

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = Arc::new(watch::Sender::new(page_id.clone()));
        let session_interception = session_side();
        let (interception, _state) =
            hold_serving_with_state(&cell.subscribe(), &session_interception);
        let page_parts = parts(
            (&cell, &driver, &live),
            &Dialogs::default(),
            (started(cell.subscribe(), &driver, &live), interception),
        );

        let body = async {
            let task_owner = TaskOwner::root(BlockingPolicy::Inline);
            let owner = PageOwner::start(
                (&task_owner, task_owner.child()),
                &tracing::Span::none(),
                (page_parts, GestureOrder::new().0),
                goodfetch_engine::CallError::new(&CLOSED, "closed", &json!({ "page_id": page_id })),
                &Metrics::default(),
            );

            let response = PageResponse {
                url: url.to_owned(),
                status: 200,
                status_text: "OK".to_owned(),
                headers: BTreeMap::new(),
                encoding: None,
                from_service_worker: false,
                request_id: "loader-initial".to_owned(),
                redirect_chain: Vec::new(),
            };
            let blocks = NoBlocks;
            let ctx = WallContext {
                run: &live.run,
                session: &session_id,
                page_id: &page_id,
                driver: &driver,
                owner: &owner,
                blocks: &blocks,
            };
            let eligibility = RefetchEligibility {
                logged_in: false,
                identified: false,
                exit_kept: true,
            };

            let ((), ()) = tokio::join!(
                attempt_refetch(
                    &ctx,
                    &response,
                    "consent-news.test",
                    WallKind::Paywall,
                    eligibility,
                    |_reloaded| async { false },
                ),
                async {
                    let world = played.command().await;
                    assert_eq!(world["method"], "Page.createIsolatedWorld");
                    assert!(
                        played
                            .send(&[answer(&world, json!({ "executionContextId": 1 }))])
                            .await
                    );
                    let snap = played.command().await;
                    assert_eq!(snap["method"], "Runtime.callFunctionOn");
                    assert!(
                        played
                            .send(&[answer(
                                &snap,
                                json!({ "result": { "type": "string", "value": "<html><title>Short paywall</title></html>" } }),
                            )])
                            .await
                    );

                    let clear = played.command().await;
                    assert_eq!(clear["method"], "Storage.clearDataForOrigin");
                    assert!(played.send(&[answer(&clear, json!({}))]).await);

                    let reload = played.command().await;
                    assert_eq!(reload["method"], "Page.reload");
                    assert!(played.send(&[answer(&reload, json!({}))]).await);

                    // Simulate the Consent prompt runner recording a withholding
                    // Consent wall for the reloaded document's loader.
                    owner.put_consent_wall(ConsentWall {
                        loader: "loader-refetched-consent".to_owned(),
                        rule: "consent_wall_covers",
                    });

                    assert!(
                        played
                            .send(&[
                                event(
                                    "Page.frameStartedNavigating",
                                    json!({
                                        "frameId": FRAME,
                                        "url": url,
                                        "loaderId": "loader-refetched-consent",
                                        "navigationType": "differentDocument",
                                    }),
                                ),
                                event(
                                    "Network.requestWillBeSent",
                                    json!({
                                        "requestId": "loader-refetched-consent",
                                        "loaderId": "loader-refetched-consent",
                                        "documentURL": url,
                                        "request": {
                                            "url": url,
                                            "method": "GET",
                                            "headers": {},
                                            "initialPriority": "VeryHigh",
                                            "referrerPolicy": "strict-origin-when-cross-origin"
                                        },
                                        "timestamp": 1.0,
                                        "wallTime": 1.0,
                                        "initiator": { "type": "other" },
                                        "redirectHasExtraInfo": false,
                                        "type": "Document",
                                        "frameId": FRAME
                                    }),
                                ),
                                event(
                                    "Network.responseReceived",
                                    json!({
                                        "requestId": "loader-refetched-consent",
                                        "loaderId": "loader-refetched-consent",
                                        "timestamp": 1.1,
                                        "type": "Document",
                                        "response": {
                                            "url": url,
                                            "status": 200,
                                            "statusText": "OK",
                                            "headers": { "content-type": "text/html" },
                                            "mimeType": "text/html",
                                            "charset": "utf-8",
                                            "connectionReused": false,
                                            "connectionId": 1.0,
                                            "encodedDataLength": 64.0,
                                            "securityState": "neutral",
                                            "fromDiskCache": false,
                                            "fromServiceWorker": false
                                        },
                                        "hasExtraInfo": false,
                                        "frameId": FRAME
                                    }),
                                ),
                                event(
                                    "Network.loadingFinished",
                                    json!({
                                        "requestId": "loader-refetched-consent",
                                        "timestamp": 1.15,
                                        "encodedDataLength": 64.0
                                    }),
                                ),
                                event(
                                    "Page.frameNavigated",
                                    json!({
                                        "frame": {
                                            "id": FRAME,
                                            "loaderId": "loader-refetched-consent",
                                            "url": url,
                                            "domainAndRegistry": "consent-news.test",
                                            "securityOrigin": "https://consent-news.test",
                                            "mimeType": "text/html",
                                            "secureContextType": "Secure",
                                            "crossOriginIsolatedContextType": "NotIsolated",
                                            "gatedAPIFeatures": [],
                                        },
                                        "type": "Navigation"
                                    }),
                                ),
                                event(
                                    "Page.lifecycleEvent",
                                    json!({
                                        "frameId": FRAME,
                                        "loaderId": "loader-refetched-consent",
                                        "name": "load",
                                        "timestamp": 1.2
                                    }),
                                ),
                            ])
                            .await
                    );

                    // Consent wall refusal must stop loading and restore first-served doc.
                    let stop = played.command().await;
                    assert_eq!(stop["method"], "Page.stopLoading");
                    assert!(played.send(&[answer(&stop, json!({}))]).await);

                    let restore = played.command().await;
                    assert_eq!(restore["method"], "Page.reload");
                    assert!(played.send(&[answer(&restore, json!({}))]).await);

                    assert!(
                        played
                            .send(&[
                                event(
                                    "Page.frameStartedNavigating",
                                    json!({
                                        "frameId": FRAME,
                                        "url": url,
                                        "loaderId": "loader-restored-consent",
                                        "navigationType": "differentDocument",
                                    }),
                                ),
                                event(
                                    "Network.requestWillBeSent",
                                    json!({
                                        "requestId": "loader-restored-consent",
                                        "loaderId": "loader-restored-consent",
                                        "documentURL": url,
                                        "request": {
                                            "url": url,
                                            "method": "GET",
                                            "headers": {},
                                            "initialPriority": "VeryHigh",
                                            "referrerPolicy": "strict-origin-when-cross-origin"
                                        },
                                        "timestamp": 2.0,
                                        "wallTime": 2.0,
                                        "initiator": { "type": "other" },
                                        "redirectHasExtraInfo": false,
                                        "type": "Document",
                                        "frameId": FRAME
                                    }),
                                ),
                                event(
                                    "Network.responseReceived",
                                    json!({
                                        "requestId": "loader-restored-consent",
                                        "loaderId": "loader-restored-consent",
                                        "timestamp": 2.1,
                                        "type": "Document",
                                        "response": {
                                            "url": url,
                                            "status": 200,
                                            "statusText": "OK",
                                            "headers": { "content-type": "text/html" },
                                            "mimeType": "text/html",
                                            "charset": "utf-8",
                                            "connectionReused": false,
                                            "connectionId": 2.0,
                                            "encodedDataLength": 64.0,
                                            "securityState": "neutral",
                                            "fromDiskCache": false,
                                            "fromServiceWorker": false
                                        },
                                        "hasExtraInfo": false,
                                        "frameId": FRAME
                                    }),
                                ),
                                event(
                                    "Network.loadingFinished",
                                    json!({
                                        "requestId": "loader-restored-consent",
                                        "timestamp": 2.15,
                                        "encodedDataLength": 64.0
                                    }),
                                ),
                                event(
                                    "Page.frameNavigated",
                                    json!({
                                        "frame": {
                                            "id": FRAME,
                                            "loaderId": "loader-restored-consent",
                                            "url": url,
                                            "domainAndRegistry": "consent-news.test",
                                            "securityOrigin": "https://consent-news.test",
                                            "mimeType": "text/html",
                                            "secureContextType": "Secure",
                                            "crossOriginIsolatedContextType": "NotIsolated",
                                            "gatedAPIFeatures": [],
                                        },
                                        "type": "Navigation"
                                    }),
                                ),
                                event(
                                    "Page.lifecycleEvent",
                                    json!({
                                        "frameId": FRAME,
                                        "loaderId": "loader-restored-consent",
                                        "name": "load",
                                        "timestamp": 2.2
                                    }),
                                ),
                            ])
                            .await
                    );
                }
            );

            assert!(live.run.walls.is_stopped("consent-news.test"));
            let stops = live
                .run
                .engine
                .run_index()
                .refetch_stops_for_run_domain(live.run.identity.id(), "consent-news.test")
                .await
                .expect("refetch_stops reads");
            assert_eq!(stops.len(), 1);
            assert_eq!(stops[0].cause, "consent_required");
            assert!(
                owner.take_current_consent_wall().is_none(),
                "withholding Consent wall from refused refetch must be consumed and not raised over first-served page"
            );
            assert!(owner.take_unjudged_document().is_none());
            task_owner.stop().await;
        };

        tokio::select! {
            biased;
            () = body => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }
        drop(live);
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}

/// `stop_refetch_if_session_cleared` checks domain keys across BOTH
/// `response.url` and every hop of `response.redirect_chain`, so a
/// post-data-clear Challenge reached via a cross-domain 302 redirect still
/// stops refetching on the cleared domain (ADR 0052; #1071).
#[test]
fn stop_refetch_if_session_cleared_checks_redirect_chain_hops() {
    use std::collections::BTreeMap;

    use goodfetch_protocol::page::{PageId, PageResponse, ResponseRedirect};
    use goodfetch_test_support::{TestEnv, runtime};

    use super::stop_refetch_if_session_cleared;
    use crate::live_run::{LiveRun, Served};

    let session: SessionId = serde_json::from_value(json!("s-redir-stop")).unwrap();
    let page_id = PageId("p-redir-stop".to_owned());

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let body = async {
            let ok = RefetchEligibility {
                logged_in: false,
                identified: false,
                exit_kept: true,
            };
            live.run
                .walls
                .try_begin_refetch(
                    "https://cleared-site.test/a",
                    "cleared-site.test",
                    &session,
                    ok,
                )
                .expect("clears site data on cleared-site.test");

            let redirected_challenge = PageResponse {
                url: "https://challenge-edge.test/verify".to_owned(),
                status: 403,
                status_text: "Forbidden".to_owned(),
                headers: BTreeMap::new(),
                encoding: None,
                from_service_worker: false,
                request_id: "req-redir".to_owned(),
                redirect_chain: vec![
                    ResponseRedirect {
                        url: "https://cleared-site.test/gated".to_owned(),
                        status: 302,
                        refresh: false,
                    },
                    ResponseRedirect {
                        url: "https://www.cleared-site.test/hop".to_owned(),
                        status: 302,
                        refresh: false,
                    },
                ],
            };

            stop_refetch_if_session_cleared(
                &live.run,
                &session,
                &page_id,
                &redirected_challenge,
                "challenge",
            )
            .await;

            assert!(
                live.run.walls.is_stopped("cleared-site.test"),
                "cleared domain in redirect_chain must be stopped"
            );
            assert!(
                !live.run.walls.is_stopped("challenge-edge.test"),
                "uncleared redirect target domain must not be marked stopped"
            );
            let stops = live
                .run
                .engine
                .run_index()
                .refetch_stops_for_run_domain(live.run.identity.id(), "cleared-site.test")
                .await
                .expect("refetch_stops reads");
            assert_eq!(
                stops.len(),
                1,
                "duplicate hops on same domain record one stop"
            );
            assert_eq!(stops[0].cause, "challenge");
        };

        tokio::select! {
            biased;
            () = body => {}
            () = &mut engine => panic!("the engine ended before the test"),
        }
        drop(live);
        engine.await;
    });
}

fn replay_document_events(
    frame: &str,
    loader: &str,
    url: &str,
    status: u16,
    extra_headers: &[(&str, &str)],
    t: f64,
) -> Vec<Value> {
    use crate::cdp::driver::replay::event;

    let mut headers = serde_json::Map::new();
    headers.insert("content-type".to_owned(), json!("text/html; charset=utf-8"));
    for (k, v) in extra_headers {
        headers.insert((*k).to_owned(), json!(v));
    }
    vec![
        event(
            "Page.frameStartedNavigating",
            json!({
                "frameId": frame,
                "url": url,
                "loaderId": loader,
                "navigationType": "differentDocument",
            }),
        ),
        event(
            "Network.requestWillBeSent",
            json!({
                "requestId": loader,
                "loaderId": loader,
                "documentURL": url,
                "request": {
                    "url": url,
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "VeryHigh",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
                "timestamp": t,
                "wallTime": t,
                "initiator": { "type": "other" },
                "redirectHasExtraInfo": false,
                "type": "Document",
                "frameId": frame,
            }),
        ),
        event(
            "Network.responseReceived",
            json!({
                "requestId": loader,
                "loaderId": loader,
                "timestamp": t + 0.1,
                "type": "Document",
                "response": {
                    "url": url,
                    "status": status,
                    "statusText": if status == 200 { "OK" } else { "Forbidden" },
                    "headers": headers,
                    "mimeType": "text/html",
                    "charset": "utf-8",
                    "connectionReused": false,
                    "connectionId": 1.0,
                    "encodedDataLength": 84.0,
                    "securityState": "neutral",
                    "fromDiskCache": false,
                    "fromServiceWorker": false,
                },
                "hasExtraInfo": false,
                "frameId": frame,
            }),
        ),
        event(
            "Network.loadingFinished",
            json!({
                "requestId": loader,
                "timestamp": t + 0.15,
                "encodedDataLength": 84.0,
            }),
        ),
        event(
            "Page.frameNavigated",
            json!({
                "frame": {
                    "id": frame,
                    "loaderId": loader,
                    "url": url,
                    "domainAndRegistry": "news.test",
                    "securityOrigin": "https://news.test",
                    "mimeType": "text/html",
                    "secureContextType": "Secure",
                    "crossOriginIsolatedContextType": "NotIsolated",
                    "gatedAPIFeatures": [],
                },
                "type": "Navigation",
            }),
        ),
        event(
            "Page.lifecycleEvent",
            json!({
                "frameId": frame,
                "loaderId": loader,
                "name": "load",
                "timestamp": t + 0.2,
            }),
        ),
    ]
}

/// Target identity and optional pre-refetch URL for [`run_refetch_replay_scenario`].
#[derive(Clone, Copy)]
struct ReplayScenario<'a> {
    page_name: &'a str,
    session_name: &'a str,
    url: &'a str,
    domain: &'a str,
    pre_refetch_url: Option<&'a str>,
}

/// Runs one Wall refetch replay scenario against a real `LiveRun`, `PageOwner`,
/// and played CDP connection so each test writes only its block classifier,
/// CDP script, and assertions (zero copy-paste harness duplication).
fn run_refetch_replay_scenario<B, Script, ScriptFut, Check, CheckFut>(
    scenario: ReplayScenario<'_>,
    blocks: &B,
    script: Script,
    check: Check,
) where
    B: crate::blocks::BlockClassifier,
    Script: FnOnce(crate::cdp::driver::replay::Played) -> ScriptFut,
    ScriptFut: std::future::Future<Output = crate::cdp::driver::replay::Played>,
    Check: FnOnce(crate::live_run::LiveRun, crate::page_owner::PageOwner) -> CheckFut,
    CheckFut: std::future::Future<Output = crate::live_run::LiveRun>,
{
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use goodfetch_engine::metrics::Metrics;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::connection::CLOSED;
    use goodfetch_protocol::page::{PageId, PageResponse};
    use goodfetch_test_support::{TestEnv, runtime};
    use tokio::sync::watch;

    use super::{WallContext, WallKind, attempt_refetch};
    use crate::cdp::driver::replay::{FRAME, event};
    use crate::dialogs::Dialogs;
    use crate::gesture_order::GestureOrder;
    use crate::interception::tests::{hold_serving_with_state, session_side};
    use crate::live_run::{LiveRun, Served, played_page};
    use crate::page_events::tests::started;
    use crate::page_owner::PageOwner;
    use crate::page_owner::tests::parts;

    let ReplayScenario {
        page_name,
        session_name,
        url,
        domain,
        pre_refetch_url,
    } = scenario;

    let page_id = PageId(page_name.to_owned());
    let session_id: SessionId = serde_json::from_value(json!(session_name)).unwrap();

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = Arc::new(watch::Sender::new(page_id.clone()));
        let session_interception = session_side();
        let (interception, _state) =
            hold_serving_with_state(&cell.subscribe(), &session_interception);
        let page_parts = parts(
            (&cell, &driver, &live),
            &Dialogs::default(),
            (started(cell.subscribe(), &driver, &live), interception),
        );

        let body = async {
            let task_owner = TaskOwner::root(BlockingPolicy::Inline);
            let owner = PageOwner::start(
                (&task_owner, task_owner.child()),
                &tracing::Span::none(),
                (page_parts, GestureOrder::new().0),
                goodfetch_engine::CallError::new(&CLOSED, "closed", &json!({ "page_id": page_id })),
                &Metrics::default(),
            );

            if let Some(mutated) = pre_refetch_url {
                assert!(
                    played
                        .send(&[event(
                            "Page.navigatedWithinDocument",
                            json!({
                                "frameId": FRAME,
                                "url": mutated,
                                "navigationType": "historyApi",
                            }),
                        )])
                        .await
                );
                for _ in 0..64 {
                    if owner.current_url().as_deref() == Some(mutated) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                assert_eq!(owner.current_url().as_deref(), Some(mutated));
            }

            let response = PageResponse {
                url: url.to_owned(),
                status: 200,
                status_text: "OK".to_owned(),
                headers: BTreeMap::new(),
                encoding: None,
                from_service_worker: false,
                request_id: "loader-init".to_owned(),
                redirect_chain: Vec::new(),
            };
            let ctx = WallContext {
                run: &live.run,
                session: &session_id,
                page_id: &page_id,
                driver: &driver,
                owner: &owner,
                blocks,
            };
            let eligibility = RefetchEligibility {
                logged_in: false,
                identified: false,
                exit_kept: true,
            };

            let ((), played) = tokio::join!(
                attempt_refetch(
                    &ctx,
                    &response,
                    domain,
                    WallKind::Paywall,
                    eligibility,
                    |_reloaded| async { false },
                ),
                script(played),
            );
            let live = check(live, owner).await;
            task_owner.stop().await;
            (live, played)
        };

        let (live, played) = tokio::select! {
            biased;
            done = body => done,
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        };
        drop(live);
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}

async fn answer_snapshot_and_clear(played: &mut crate::cdp::driver::replay::Played) {
    use crate::cdp::driver::replay::answer;

    let world = played.command().await;
    assert_eq!(world["method"], "Page.createIsolatedWorld");
    assert!(
        played
            .send(&[answer(&world, json!({ "executionContextId": 1 }))])
            .await
    );
    let snap = played.command().await;
    assert_eq!(snap["method"], "Runtime.callFunctionOn");
    assert!(
        played
            .send(&[answer(
                &snap,
                json!({ "result": { "type": "string", "value": "<html><title>Short paywall</title></html>" } }),
            )])
            .await
    );
    let clear = played.command().await;
    assert_eq!(clear["method"], "Storage.clearDataForOrigin");
    assert!(played.send(&[answer(&clear, json!({}))]).await);
}

/// Refetch refusal restores through Stage 1 (`Page.navigate` on `#hash`),
/// Stage 3 (`about:blank` cross-document window destruction before
/// `Page.navigate(&served.url)` when Stage 1 returns `Ok(None)`), AND S2 uses
/// `Page.navigate(&response.url)` when the first-served page mutated its live
/// URL before refetching (ADR 0052; #1071).
#[test]
fn attempt_refetch_replace_state_hash_and_stage3_about_blank_restore() {
    use goodfetch_protocol::block::BlockCause;
    use goodfetch_protocol::page::PageResponse;

    use crate::blocks::{Block, BlockClassifier};
    use crate::cdp::driver::replay::{FRAME, answer, event};

    struct ChallengeOn403;
    impl BlockClassifier for ChallengeOn403 {
        fn classify(
            &self,
            response: &PageResponse,
            _party: crate::blocks::Party,
            _markup: &str,
        ) -> Option<Block> {
            (response.status == 403).then_some(Block {
                cause: BlockCause::Challenge,
                rule: "cf-403",
            })
        }
    }

    let url = "https://news.test/article";
    let hash_url = "https://news.test/article#verify";
    run_refetch_replay_scenario(
        ReplayScenario {
            page_name: "page-wall-stage3",
            session_name: "s-stage3",
            url,
            domain: "news.test",
            pre_refetch_url: Some("https://news.test/mutated"),
        },
        &ChallengeOn403,
        |mut played| async move {
            answer_snapshot_and_clear(&mut played).await;

            // S2: because live URL was `/mutated != response.url`, refetch uses `Page.navigate`, not `Page.reload`.
            let nav = played.command().await;
            assert_eq!(nav["method"], "Page.navigate");
            assert_eq!(nav["params"]["url"], json!(url));
            assert!(
                played
                    .send(&[answer(
                        &nav,
                        json!({ "frameId": FRAME, "loaderId": "loader-refetch-403" }),
                    )])
                    .await
            );
            let mut events =
                replay_document_events(FRAME, "loader-refetch-403", url, 403, &[], 1.0);
            events.push(event(
                "Page.navigatedWithinDocument",
                json!({
                    "frameId": FRAME,
                    "url": hash_url,
                    "navigationType": "fragment",
                }),
            ));
            assert!(played.send(&events).await);

            let stop = played.command().await;
            assert_eq!(stop["method"], "Page.stopLoading");
            assert!(played.send(&[answer(&stop, json!({}))]).await);

            // Stage 1: `#verify != url` -> `Page.navigate(url)`. Answer with no loaderId (`Ok(None)`) so Stage 3 triggers.
            let stage1 = played.command().await;
            assert_eq!(stage1["method"], "Page.navigate");
            assert_eq!(stage1["params"]["url"], json!(url));
            assert!(
                played
                    .send(&[answer(&stage1, json!({ "frameId": FRAME }))])
                    .await
            );

            // Stage 3a: cross-document `about:blank` destroys refused LocalDOMWindow.
            let blank = played.command().await;
            assert_eq!(blank["method"], "Page.navigate");
            assert_eq!(blank["params"]["url"], json!("about:blank"));
            assert!(
                played
                    .send(&[answer(
                        &blank,
                        json!({ "frameId": FRAME, "loaderId": "loader-blank" }),
                    )])
                    .await
            );
            assert!(
                played
                    .send(&[
                        event(
                            "Page.frameStartedNavigating",
                            json!({
                                "frameId": FRAME,
                                "url": "about:blank",
                                "loaderId": "loader-blank",
                                "navigationType": "differentDocument",
                            }),
                        ),
                        event(
                            "Page.frameNavigated",
                            json!({
                                "frame": {
                                    "id": FRAME,
                                    "loaderId": "loader-blank",
                                    "url": "about:blank",
                                    "domainAndRegistry": "",
                                    "securityOrigin": "://",
                                    "mimeType": "text/html",
                                    "secureContextType": "Insecure",
                                    "crossOriginIsolatedContextType": "NotIsolated",
                                    "gatedAPIFeatures": [],
                                },
                                "type": "Navigation",
                            }),
                        ),
                        event(
                            "Page.lifecycleEvent",
                            json!({
                                "frameId": FRAME,
                                "loaderId": "loader-blank",
                                "name": "load",
                                "timestamp": 2.0,
                            }),
                        ),
                    ])
                    .await
            );

            // Stage 3b: `Page.navigate(url)` restores locally from `Restoring`.
            let stage3b = played.command().await;
            assert_eq!(stage3b["method"], "Page.navigate");
            assert_eq!(stage3b["params"]["url"], json!(url));
            assert!(
                played
                    .send(&[answer(
                        &stage3b,
                        json!({ "frameId": FRAME, "loaderId": "loader-restored" }),
                    )])
                    .await
            );
            assert!(
                played
                    .send(&replay_document_events(
                        FRAME,
                        "loader-restored",
                        url,
                        200,
                        &[],
                        3.0
                    ))
                    .await
            );
            played
        },
        |live, owner| async move {
            assert!(live.run.walls.is_stopped("news.test"));
            assert!(owner.take_unjudged_document().is_none());
            live
        },
    );
}

/// Stage 2 (late `replaceState` race): when `current_url == served.url` so
/// Stage 1 tries `Page.reload` and that reload fails (`net::ERR_ABORTED`),
/// `refuse_and_restore` retries via Stage 2 `Page.navigate(&served.url)` and
/// commits the restored first-served document cleanly (ADR 0052; #1071).
#[test]
fn attempt_refetch_late_replace_state_race_recovers_in_stage2_navigate() {
    use goodfetch_protocol::block::BlockCause;
    use goodfetch_protocol::page::PageResponse;

    use crate::blocks::{Block, BlockClassifier};
    use crate::cdp::driver::replay::{FRAME, answer, event};

    struct ChallengeOn403;
    impl BlockClassifier for ChallengeOn403 {
        fn classify(
            &self,
            response: &PageResponse,
            _party: crate::blocks::Party,
            _markup: &str,
        ) -> Option<Block> {
            (response.status == 403).then_some(Block {
                cause: BlockCause::Challenge,
                rule: "cf-403",
            })
        }
    }

    let url = "https://race.test/article";
    run_refetch_replay_scenario(
        ReplayScenario {
            page_name: "page-wall-stage2",
            session_name: "s-stage2",
            url,
            domain: "race.test",
            pre_refetch_url: None,
        },
        &ChallengeOn403,
        |mut played| async move {
            answer_snapshot_and_clear(&mut played).await;

            let reload = played.command().await;
            assert_eq!(reload["method"], "Page.reload");
            assert!(played.send(&[answer(&reload, json!({}))]).await);
            assert!(
                played
                    .send(&replay_document_events(
                        FRAME,
                        "loader-refetch-race",
                        url,
                        403,
                        &[],
                        1.0
                    ))
                    .await
            );

            let stop = played.command().await;
            assert_eq!(stop["method"], "Page.stopLoading");
            assert!(played.send(&[answer(&stop, json!({}))]).await);

            // Stage 1: exact match -> `Page.reload`. Simulate late `replaceState`
            // causing `Restoring` to abort the reload (`net::ERR_ABORTED`).
            let stage1 = played.command().await;
            assert_eq!(stage1["method"], "Page.reload");
            assert!(played.send(&[answer(&stage1, json!({}))]).await);
            assert!(
                played
                    .send(&[
                        event(
                            "Page.frameStartedNavigating",
                            json!({
                                "frameId": FRAME,
                                "url": "https://race.test/challenged",
                                "loaderId": "loader-aborted",
                                "navigationType": "differentDocument",
                            }),
                        ),
                        event(
                            "Network.requestWillBeSent",
                            json!({
                                "requestId": "loader-aborted",
                                "loaderId": "loader-aborted",
                                "documentURL": "https://race.test/challenged",
                                "request": {
                                    "url": "https://race.test/challenged",
                                    "method": "GET",
                                    "headers": {},
                                    "initialPriority": "VeryHigh",
                                    "referrerPolicy": "strict-origin-when-cross-origin",
                                },
                                "timestamp": 1.5,
                                "wallTime": 1.5,
                                "initiator": { "type": "other" },
                                "redirectHasExtraInfo": false,
                                "type": "Document",
                                "frameId": FRAME,
                            }),
                        ),
                        event(
                            "Network.loadingFailed",
                            json!({
                                "requestId": "loader-aborted",
                                "timestamp": 1.55,
                                "type": "Document",
                                "errorText": "net::ERR_ABORTED",
                                "canceled": true,
                            }),
                        ),
                    ])
                    .await
            );
            // `renderer_crashed` probes `Page.getFrameTree` on `ERR_ABORTED`.
            let probe = played.command().await;
            assert_eq!(probe["method"], "Page.getFrameTree");
            assert!(
                played
                    .send(&[answer(
                        &probe,
                        json!({
                            "frameTree": {
                                "frame": {
                                    "id": FRAME,
                                    "loaderId": "loader-refetch-race",
                                    "url": "https://race.test/challenged",
                                    "domainAndRegistry": "race.test",
                                    "securityOrigin": "https://race.test",
                                    "mimeType": "text/html",
                                    "secureContextType": "Secure",
                                    "crossOriginIsolatedContextType": "NotIsolated",
                                    "gatedAPIFeatures": [],
                                }
                            }
                        }),
                    )])
                    .await
            );

            // Stage 2: retries `Page.navigate(url)` and succeeds!
            let stage2 = played.command().await;
            assert_eq!(stage2["method"], "Page.navigate");
            assert_eq!(stage2["params"]["url"], json!(url));
            assert!(
                played
                    .send(&[answer(
                        &stage2,
                        json!({ "frameId": FRAME, "loaderId": "loader-restored-s2" }),
                    )])
                    .await
            );
            assert!(
                played
                    .send(&replay_document_events(
                        FRAME,
                        "loader-restored-s2",
                        url,
                        200,
                        &[],
                        2.0
                    ))
                    .await
            );
            played
        },
        |live, owner| async move {
            assert!(live.run.walls.is_stopped("race.test"));
            assert!(owner.take_unjudged_document().is_none());
            live
        },
    );
}

/// S6: When a Wall refetch response (`loader-2`, 200 OK) is replaced before
/// `load` by another document (`loader-3`, e.g. `about:blank`/`data:` or a
/// self-reload), `classify_reloaded_block` never trusts the replacement DOM or
/// defaults to `[]`; it reads `response_body_text("loader-2")`, classifies the
/// Challenge markers on `loader-2`, stops refetching, restores the
/// first-served document, and marks BOTH `loader-2` and `loader-3` judged
/// (ADR 0052; #1071).
#[test]
fn attempt_refetch_replaced_loader_classifies_via_response_body_and_marks_both_loaders_judged() {
    use goodfetch_protocol::block::BlockCause;
    use goodfetch_protocol::page::PageResponse;

    use crate::blocks::{Block, BlockClassifier};
    use crate::cdp::driver::replay::{FRAME, answer, event};

    struct Anubis200Blocks;
    impl BlockClassifier for Anubis200Blocks {
        fn markers(&self, status: u16) -> &'static [&'static str] {
            if status == 200 {
                &["anubis/static/js/main.mjs"]
            } else {
                &[]
            }
        }
        fn classify(
            &self,
            response: &PageResponse,
            _party: crate::blocks::Party,
            markup: &str,
        ) -> Option<Block> {
            (response.status == 200 && markup.contains("anubis/static/js/main.mjs")).then_some(
                Block {
                    cause: BlockCause::Challenge,
                    rule: "anubis-pow",
                },
            )
        }
    }

    let url = "https://anubis.test/article";
    run_refetch_replay_scenario(
        ReplayScenario {
            page_name: "page-wall-s6",
            session_name: "s-s6",
            url,
            domain: "anubis.test",
            pre_refetch_url: None,
        },
        &Anubis200Blocks,
        |mut played| async move {
            answer_snapshot_and_clear(&mut played).await;

            let reload = played.command().await;
            assert_eq!(reload["method"], "Page.reload");
            assert!(played.send(&[answer(&reload, json!({}))]).await);

            // `loader-refetch-2` commits (200 OK Anubis) then a non-Fetch
            // `about:blank` (`loader-replaced-3`) replaces it before `load`!
            let mut events = replay_document_events(FRAME, "loader-refetch-2", url, 200, &[], 1.0);
            events.pop(); // drop load for loader-refetch-2
            events.push(event(
                "Page.frameStartedNavigating",
                json!({
                    "frameId": FRAME,
                    "url": "about:blank",
                    "loaderId": "loader-replaced-3",
                    "navigationType": "differentDocument",
                }),
            ));
            events.push(event(
                "Page.frameNavigated",
                json!({
                    "frame": {
                        "id": FRAME,
                        "loaderId": "loader-replaced-3",
                        "url": "about:blank",
                        "domainAndRegistry": "",
                        "securityOrigin": "://",
                        "mimeType": "text/html",
                        "secureContextType": "Insecure",
                        "crossOriginIsolatedContextType": "NotIsolated",
                        "gatedAPIFeatures": [],
                    },
                    "type": "Navigation",
                }),
            ));
            events.push(event(
                "Page.lifecycleEvent",
                json!({
                    "frameId": FRAME,
                    "loaderId": "loader-replaced-3",
                    "name": "load",
                    "timestamp": 1.3,
                }),
            ));
            assert!(played.send(&events).await);

            // S6: Must NOT read DOM markers from `about:blank`; must read
            // `Network.getResponseBody` for `loader-refetch-2` instead!
            let get_body = played.command().await;
            assert_eq!(get_body["method"], "Network.getResponseBody");
            assert_eq!(get_body["params"]["requestId"], json!("loader-refetch-2"));
            assert!(
                played
                    .send(&[answer(
                        &get_body,
                        json!({
                            "body": "<script src=\"/.within.website/x/cmd/anubis/static/js/main.mjs\"></script>",
                            "base64Encoded": false,
                        }),
                    )])
                    .await
            );

            let stop = played.command().await;
            assert_eq!(stop["method"], "Page.stopLoading");
            assert!(played.send(&[answer(&stop, json!({}))]).await);

            let restore = played.command().await;
            assert_eq!(restore["method"], "Page.navigate");
            assert_eq!(restore["params"]["url"], json!(url));
            assert!(
                played
                    .send(&[answer(
                        &restore,
                        json!({ "frameId": FRAME, "loaderId": "loader-restored" }),
                    )])
                    .await
            );
            assert!(
                played
                    .send(&replay_document_events(
                        FRAME,
                        "loader-restored",
                        url,
                        200,
                        &[],
                        2.0
                    ))
                    .await
            );
            played
        },
        |live, owner| async move {
            assert!(live.run.walls.is_stopped("anubis.test"));
            let stops = live
                .run
                .engine
                .run_index()
                .refetch_stops_for_run_domain(live.run.identity.id(), "anubis.test")
                .await
                .expect("refetch_stops reads");
            assert_eq!(stops.len(), 1);
            assert_eq!(stops[0].cause, "challenge");
            assert!(owner.take_unjudged_document().is_none());
            live
        },
    );
}

/// When a Wall refetch Challenge fires `location.reload()` mid-load (before
/// `load`, while a slow subresource is in flight) and `Refetching` aborts the
/// reload so Chromium emits `Page.frameStoppedLoading` without ever firing
/// `load`, `clear_site_data_and_reload_uncached` settles immediately (never
/// burning `action_deadline`) and classifies the committed Challenge as
/// `"challenge"` rather than `"refetch_failed"` (ADR 0052; #1071).
#[test]
fn attempt_refetch_mid_load_suppressed_reload_settles_on_frame_stopped_loading() {
    use goodfetch_protocol::block::BlockCause;
    use goodfetch_protocol::page::PageResponse;

    use crate::blocks::{Block, BlockClassifier};
    use crate::cdp::driver::replay::{FRAME, answer, event};

    struct ChallengeOn403;
    impl BlockClassifier for ChallengeOn403 {
        fn classify(
            &self,
            response: &PageResponse,
            _party: crate::blocks::Party,
            _markup: &str,
        ) -> Option<Block> {
            (response.status == 403).then_some(Block {
                cause: BlockCause::Challenge,
                rule: "cf-403",
            })
        }
    }

    let url = "https://slowsub.test/article";
    run_refetch_replay_scenario(
        ReplayScenario {
            page_name: "page-wall-stopped",
            session_name: "s-stopped",
            url,
            domain: "slowsub.test",
            pre_refetch_url: None,
        },
        &ChallengeOn403,
        |mut played| async move {
            answer_snapshot_and_clear(&mut played).await;

            let reload = played.command().await;
            assert_eq!(reload["method"], "Page.reload");
            assert!(played.send(&[answer(&reload, json!({}))]).await);

            // Commit loader-refetch-403 WITHOUT firing `load`; client reload
            // `loader-suppressed` starts and is aborted, leaving `Page.frameStoppedLoading`.
            let mut events =
                replay_document_events(FRAME, "loader-refetch-403", url, 403, &[], 1.0);
            events.pop(); // drop load
            events.push(event(
                "Page.frameStartedNavigating",
                json!({
                    "frameId": FRAME,
                    "url": url,
                    "loaderId": "loader-suppressed",
                    "navigationType": "differentDocument",
                }),
            ));
            events.push(event(
                "Page.frameStoppedLoading",
                json!({ "frameId": FRAME }),
            ));
            assert!(played.send(&events).await);

            let stop = played.command().await;
            assert_eq!(stop["method"], "Page.stopLoading");
            assert!(played.send(&[answer(&stop, json!({}))]).await);

            let restore = played.command().await;
            assert_eq!(restore["method"], "Page.reload");
            assert!(played.send(&[answer(&restore, json!({}))]).await);
            assert!(
                played
                    .send(&replay_document_events(
                        FRAME,
                        "loader-restored-stopped",
                        url,
                        200,
                        &[],
                        2.0
                    ))
                    .await
            );
            played
        },
        |live, owner| async move {
            assert!(live.run.walls.is_stopped("slowsub.test"));
            let stops = live
                .run
                .engine
                .run_index()
                .refetch_stops_for_run_domain(live.run.identity.id(), "slowsub.test")
                .await
                .expect("refetch_stops reads");
            assert_eq!(stops.len(), 1);
            assert_eq!(stops[0].cause, "challenge");
            assert!(owner.take_unjudged_document().is_none());
            live
        },
    );
}

/// S6 on/after `load`: when a 200 Wall refetch (`loader-refetch-2`) finishes
/// `load` so `reloaded.loader == Some("loader-refetch-2")`, and then replaces
/// itself with a non-Fetch `about:blank` document (`loader-blank-3`) that has
/// no `Network.responseReceived` entry (`current_document() == None`),
/// `classify_reloaded_block` must still detect the replacement via
/// `current_document_loader()`, read `Network.getResponseBody("loader-refetch-2")`,
/// classify the 200 Challenge, stop refetching, and restore the first-served
/// document (ADR 0052; #1071).
#[test]
fn attempt_refetch_about_blank_on_load_detected_via_document_loader() {
    use goodfetch_protocol::block::BlockCause;
    use goodfetch_protocol::page::PageResponse;

    use crate::blocks::{Block, BlockClassifier};
    use crate::cdp::driver::replay::{FRAME, answer, event};

    struct Anubis200Blocks;
    impl BlockClassifier for Anubis200Blocks {
        fn markers(&self, status: u16) -> &'static [&'static str] {
            if status == 200 {
                &["anubis/static/js/main.mjs"]
            } else {
                &[]
            }
        }
        fn classify(
            &self,
            response: &PageResponse,
            _party: crate::blocks::Party,
            markup: &str,
        ) -> Option<Block> {
            (response.status == 200 && markup.contains("anubis/static/js/main.mjs")).then_some(
                Block {
                    cause: BlockCause::Challenge,
                    rule: "anubis-pow",
                },
            )
        }
    }

    let url = "https://blank-onload.test/article";
    run_refetch_replay_scenario(
        ReplayScenario {
            page_name: "page-wall-s6-blank-onload",
            session_name: "s-s6-blank-onload",
            url,
            domain: "blank-onload.test",
            pre_refetch_url: None,
        },
        &Anubis200Blocks,
        |mut played| async move {
            answer_snapshot_and_clear(&mut played).await;

            let reload = played.command().await;
            assert_eq!(reload["method"], "Page.reload");
            assert!(played.send(&[answer(&reload, json!({}))]).await);

            // `loader-refetch-2` completes `load` so `reloaded.loader == Some("loader-refetch-2")`.
            assert!(
                played
                    .send(&replay_document_events(
                        FRAME,
                        "loader-refetch-2",
                        url,
                        200,
                        &[],
                        1.0
                    ))
                    .await
            );

            // `classify_reloaded_block` starts its DOM read; during the read,
            // `location.replace('about:blank')` commits `loader-blank-3` (no
            // `Network.responseReceived`, so `current_document()` becomes `None`).
            let world = played.command().await;
            assert_eq!(world["method"], "Page.createIsolatedWorld");
            assert!(
                played
                    .send(&[answer(&world, json!({ "executionContextId": 2 }))])
                    .await
            );
            let call = played.command().await;
            assert_eq!(call["method"], "Runtime.callFunctionOn");
            assert!(
                played
                    .send(&[event(
                        "Page.frameNavigated",
                        json!({
                            "frame": {
                                "id": FRAME,
                                "loaderId": "loader-blank-3",
                                "url": "about:blank",
                                "domainAndRegistry": "",
                                "securityOrigin": "://",
                                "mimeType": "text/html",
                                "secureContextType": "Insecure",
                                "crossOriginIsolatedContextType": "NotIsolated",
                                "gatedAPIFeatures": [],
                            },
                            "type": "Navigation",
                        }),
                    )])
                    .await
            );
            for _ in 0..32 {
                tokio::task::yield_now().await;
            }
            assert!(
                played
                    .send(&[answer(
                        &call,
                        json!({
                            "result": {
                                "type": "object",
                                "value": { "markers": [], "url": url, "incomplete": false },
                            }
                        }),
                    )])
                    .await
            );
            // `Network.getResponseBody` for `loader-refetch-2`.
            let get_body =
                tokio::time::timeout(std::time::Duration::from_secs(3), played.command())
                    .await
                    .expect("must request Network.getResponseBody for loader-refetch-2 after about:blank replacement");
            assert_eq!(get_body["method"], "Network.getResponseBody");
            assert_eq!(get_body["params"]["requestId"], json!("loader-refetch-2"));
            assert!(
                played
                    .send(&[answer(
                        &get_body,
                        json!({
                            "body": "<script src=\"/.within.website/x/cmd/anubis/static/js/main.mjs\"></script>",
                            "base64Encoded": false,
                        }),
                    )])
                    .await
            );

            let stop = played.command().await;
            assert_eq!(stop["method"], "Page.stopLoading");
            assert!(played.send(&[answer(&stop, json!({}))]).await);

            let restore = played.command().await;
            assert_eq!(restore["method"], "Page.navigate");
            assert_eq!(restore["params"]["url"], json!(url));
            assert!(
                played
                    .send(&[answer(
                        &restore,
                        json!({ "frameId": FRAME, "loaderId": "loader-restored" }),
                    )])
                    .await
            );
            assert!(
                played
                    .send(&replay_document_events(
                        FRAME,
                        "loader-restored",
                        url,
                        200,
                        &[],
                        2.0
                    ))
                    .await
            );
            played
        },
        |live, owner| async move {
            assert!(live.run.walls.is_stopped("blank-onload.test"));
            let stops = live
                .run
                .engine
                .run_index()
                .refetch_stops_for_run_domain(live.run.identity.id(), "blank-onload.test")
                .await
                .expect("refetch_stops reads");
            assert_eq!(stops.len(), 1);
            assert_eq!(stops[0].cause, "challenge");
            assert!(owner.take_unjudged_document().is_none());
            live
        },
    );
}

/// S7: when `<head><script>window.stop();</script></head>` settles a Wall
/// refetch early via `Page.frameStoppedLoading` before `<body>` parses, DOM
/// marker reading returns empty; `classify_reloaded_block` must fall back to
/// `Network.getResponseBody`, classify the 200 Challenge markers from the
/// response body, stop refetching, and restore the first-served document
/// (ADR 0052; #1071).
#[test]
fn attempt_refetch_head_window_stop_falls_back_to_response_body_and_stops_refetching() {
    use goodfetch_protocol::block::BlockCause;
    use goodfetch_protocol::page::PageResponse;

    use crate::blocks::{Block, BlockClassifier};
    use crate::cdp::driver::replay::{FRAME, answer, event};

    struct Anubis200Blocks;
    impl BlockClassifier for Anubis200Blocks {
        fn markers(&self, status: u16) -> &'static [&'static str] {
            if status == 200 {
                &["anubis/static/js/main.mjs"]
            } else {
                &[]
            }
        }
        fn classify(
            &self,
            response: &PageResponse,
            _party: crate::blocks::Party,
            markup: &str,
        ) -> Option<Block> {
            (response.status == 200 && markup.contains("anubis/static/js/main.mjs")).then_some(
                Block {
                    cause: BlockCause::Challenge,
                    rule: "anubis-pow",
                },
            )
        }
    }

    let url = "https://head-stop.test/article";
    run_refetch_replay_scenario(
        ReplayScenario {
            page_name: "page-wall-s7-head-stop",
            session_name: "s-s7-head-stop",
            url,
            domain: "head-stop.test",
            pre_refetch_url: None,
        },
        &Anubis200Blocks,
        |mut played| async move {
            answer_snapshot_and_clear(&mut played).await;

            let reload = played.command().await;
            assert_eq!(reload["method"], "Page.reload");
            assert!(played.send(&[answer(&reload, json!({}))]).await);

            // Commit loader-head-stop WITHOUT `load`, then emit
            // `Page.frameStoppedLoading` (as `<head><script>window.stop()</script></head>` does).
            let mut events = replay_document_events(FRAME, "loader-head-stop", url, 200, &[], 1.0);
            events.pop(); // drop `load`
            events.push(event(
                "Page.frameStoppedLoading",
                json!({ "frameId": FRAME }),
            ));
            assert!(played.send(&events).await);

            // `classify_reloaded_block` reads the truncated DOM (empty markers).
            let world = played.command().await;
            assert_eq!(world["method"], "Page.createIsolatedWorld");
            assert!(
                played
                    .send(&[answer(&world, json!({ "executionContextId": 2 }))])
                    .await
            );
            let call = played.command().await;
            assert_eq!(call["method"], "Runtime.callFunctionOn");
            assert!(
                played
                    .send(&[answer(
                        &call,
                        json!({
                            "result": {
                                "type": "object",
                                "value": { "markers": [], "url": url, "incomplete": true },
                            }
                        }),
                    )])
                    .await
            );

            // Must fall back to `Network.getResponseBody` for `loader-head-stop`.
            let get_body = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                played.command(),
            )
            .await
            .expect("must fall back to Network.getResponseBody after early-settled window.stop()");
            assert_eq!(get_body["method"], "Network.getResponseBody");
            assert_eq!(get_body["params"]["requestId"], json!("loader-head-stop"));
            assert!(
                played
                    .send(&[answer(
                        &get_body,
                        json!({
                            "body": "<html><head><script>window.stop();</script></head><body><script src=\"/.within.website/x/cmd/anubis/static/js/main.mjs\"></script></body></html>",
                            "base64Encoded": false,
                        }),
                    )])
                    .await
            );

            let stop = played.command().await;
            assert_eq!(stop["method"], "Page.stopLoading");
            assert!(played.send(&[answer(&stop, json!({}))]).await);

            let restore = played.command().await;
            assert_eq!(restore["method"], "Page.reload");
            assert!(played.send(&[answer(&restore, json!({}))]).await);
            assert!(
                played
                    .send(&replay_document_events(
                        FRAME,
                        "loader-restored-s7",
                        url,
                        200,
                        &[],
                        2.0
                    ))
                    .await
            );
            played
        },
        |live, owner| async move {
            assert!(live.run.walls.is_stopped("head-stop.test"));
            let stops = live
                .run
                .engine
                .run_index()
                .refetch_stops_for_run_domain(live.run.identity.id(), "head-stop.test")
                .await
                .expect("refetch_stops reads");
            assert_eq!(stops.len(), 1);
            assert_eq!(stops[0].cause, "challenge");
            assert!(owner.take_unjudged_document().is_none());
            live
        },
    );
}

/// Refusal teardown: when a refused Wall refetch leaves `PageState.failure`
/// (e.g. `egress_refused` from a refused 302 redirect or `data:` navigation),
/// `refuse_and_restore` clears that failure after restoring the first-served
/// document so the next page call never fails with a stale `egress_refused`
/// error (ADR 0052; #1071).
#[test]
fn attempt_refetch_refusal_clears_left_failure_on_restore() {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use goodfetch_engine::CallError;
    use goodfetch_engine::metrics::Metrics;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::connection::CLOSED;
    use goodfetch_protocol::egress::EGRESS_REFUSED;
    use goodfetch_protocol::page::{PageId, PageResponse};
    use goodfetch_test_support::{TestEnv, runtime};
    use tokio::sync::watch;

    use super::{WallContext, WallKind, attempt_refetch};
    use crate::blocks::BlockClassifier;
    use crate::cdp::driver::replay::{FRAME, answer, event};
    use crate::dialogs::Dialogs;
    use crate::gesture_order::GestureOrder;
    use crate::interception::tests::{hold_serving_with_failure, session_side};
    use crate::live_run::{LiveRun, Served, played_page};
    use crate::page_events::tests::started;
    use crate::page_owner::PageOwner;
    use crate::page_owner::tests::parts;

    struct NoBlocks;
    impl BlockClassifier for NoBlocks {
        fn classify(
            &self,
            _response: &PageResponse,
            _party: crate::blocks::Party,
            _markup: &str,
        ) -> Option<crate::blocks::Block> {
            None
        }
    }

    let page_id = PageId("page-wall-refusal-failure".to_owned());
    let session_id: SessionId = serde_json::from_value(json!("s-refusal-failure")).unwrap();
    let url = "https://egress-302.test/article";

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = Arc::new(watch::Sender::new(page_id.clone()));
        let session_interception = session_side();
        let (interception, failure_slot) =
            hold_serving_with_failure(&cell.subscribe(), &session_interception);
        let page_parts = parts(
            (&cell, &driver, &live),
            &Dialogs::default(),
            (started(cell.subscribe(), &driver, &live), interception),
        );

        let body = async {
            let task_owner = TaskOwner::root(BlockingPolicy::Inline);
            let owner = PageOwner::start(
                (&task_owner, task_owner.child()),
                &tracing::Span::none(),
                (page_parts, GestureOrder::new().0),
                CallError::new(&CLOSED, "closed", &json!({ "page_id": page_id })),
                &Metrics::default(),
            );

            let response = PageResponse {
                url: url.to_owned(),
                status: 200,
                status_text: "OK".to_owned(),
                headers: BTreeMap::new(),
                encoding: None,
                from_service_worker: false,
                request_id: "loader-init".to_owned(),
                redirect_chain: Vec::new(),
            };
            let blocks = NoBlocks;
            let ctx = WallContext {
                run: &live.run,
                session: &session_id,
                page_id: &page_id,
                driver: &driver,
                owner: &owner,
                blocks: &blocks,
            };
            let eligibility = RefetchEligibility {
                logged_in: false,
                identified: false,
                exit_kept: true,
            };
            let failure_during_refetch = Arc::clone(&failure_slot);

            let ((), ()) = tokio::join!(
                attempt_refetch(
                    &ctx,
                    &response,
                    "egress-302.test",
                    WallKind::Paywall,
                    eligibility,
                    |_reloaded| async { false },
                ),
                async {
                    answer_snapshot_and_clear(&mut played).await;

                    let reload = played.command().await;
                    assert_eq!(reload["method"], "Page.reload");
                    assert!(played.send(&[answer(&reload, json!({}))]).await);

                    // Simulate a 302 redirect refused by egress during refetch:
                    // interception leaves `egress_refused` in `PageState.failure`
                    // and fails the request with `ERR_BLOCKED_BY_CLIENT`.
                    *failure_during_refetch.lock() = Some(CallError::new(
                        &EGRESS_REFUSED,
                        "egress refused private address",
                        &json!({ "url": "http://blocked-edge.test/chal", "rule": "private_address" }),
                    ));
                    assert!(
                        played
                            .send(&[
                                event(
                                    "Page.frameStartedNavigating",
                                    json!({
                                        "frameId": FRAME,
                                        "url": url,
                                        "loaderId": "loader-egress-refused",
                                        "navigationType": "differentDocument",
                                    }),
                                ),
                                event(
                                    "Network.requestWillBeSent",
                                    json!({
                                        "requestId": "loader-egress-refused",
                                        "loaderId": "loader-egress-refused",
                                        "documentURL": url,
                                        "request": { "url": url, "method": "GET", "headers": {} },
                                        "timestamp": 1.0,
                                        "wallTime": 1.0,
                                        "initiator": { "type": "other" },
                                        "type": "Document",
                                        "frameId": FRAME,
                                    }),
                                ),
                                event(
                                    "Network.loadingFailed",
                                    json!({
                                        "requestId": "loader-egress-refused",
                                        "timestamp": 1.1,
                                        "type": "Document",
                                        "errorText": "net::ERR_BLOCKED_BY_CLIENT",
                                        "canceled": false,
                                    }),
                                ),
                                event(
                                    "Page.frameStoppedLoading",
                                    json!({ "frameId": FRAME }),
                                ),
                            ])
                            .await
                    );

                    let stop = played.command().await;
                    assert_eq!(stop["method"], "Page.stopLoading");
                    assert!(played.send(&[answer(&stop, json!({}))]).await);

                    let restore = played.command().await;
                    assert_eq!(restore["method"], "Page.navigate");
                    assert_eq!(restore["params"]["url"], json!(url));
                    assert!(
                        played
                            .send(&[answer(
                                &restore,
                                json!({ "frameId": FRAME, "loaderId": "loader-restored-egress" }),
                            )])
                            .await
                    );
                    assert!(
                        played
                            .send(&replay_document_events(
                                FRAME,
                                "loader-restored-egress",
                                url,
                                200,
                                &[],
                                2.0
                            ))
                            .await
                    );
                }
            );

            assert!(live.run.walls.is_stopped("egress-302.test"));
            assert!(
                owner.take_left_failure().is_none(),
                "refused Wall refetch must clear PageState.failure instead of leaking egress_refused to the next page call"
            );
            task_owner.stop().await;
        };

        tokio::select! {
            biased;
            () = body => {}
            () = &mut engine => panic!("the engine ended before the test"),
            () = &mut connection => panic!("the page's connection ended before the test"),
        }
        drop(live);
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}
