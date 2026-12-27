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
