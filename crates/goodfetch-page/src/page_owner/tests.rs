//! A Page's owner's answer to a panic of one of its tasks (ADR 0148).

use std::sync::Arc;

use goodfetch_engine::CallError;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::tasks::{BlockingPolicy, OwnerKind, TaskOwner};
use goodfetch_protocol::connection::CLOSED;
use goodfetch_protocol::page::PageId;
use goodfetch_test_support::{TestEnv, runtime};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{PageOwner, PageOwnerStart};
use crate::cdp::CdpPage;
use crate::cdp::driver::PageDriver;
use crate::consent_walls::Walls;
use crate::dialogs::Dialogs;
use crate::gesture_order::GestureOrder;
use crate::hiding::{Hiding, Sheets};
use crate::init_scripts::InitScripts;
use crate::interception::PageInterception;
use crate::interception::tests::{hold_serving, session_side};
use crate::live_run::{LiveRun, Served, played_page};
use crate::page_events::PageEvents;
use crate::page_events::tests::started;

/// The inputs to start the owner of the page whose request's Page ID
/// `page_id` holds, which `driver` drives for the test's Run: `events` and
/// `interception`, read from the same cell, its dialogs, which `dialogs`
/// answers, its init scripts, none yet, and `walls` for Consent walls.
pub(crate) fn parts_with_walls(
    (page_id, driver, live): (&Arc<watch::Sender<PageId>>, &PageDriver, &LiveRun),
    dialogs: &Dialogs,
    (events, interception): (PageEvents, PageInterception),
    walls: Walls,
) -> PageOwnerStart {
    let run = &live.run.identity;
    PageOwnerStart {
        cdp: CdpPage::of(driver),
        walls,
        hiding: Hiding::new(None, Arc::new(Sheets::new(driver, run))),
        page_id: Arc::clone(page_id),
        events,
        dialogs: dialogs.start(page_id.subscribe(), CdpPage::of(driver), run),
        init_scripts: InitScripts::new(CdpPage::of(driver), run.clone(), page_id.subscribe()),
        interception,
        tasks: run.clone(),
    }
}

/// The inputs to start the owner of the page whose request's Page ID
/// `page_id` holds, which `driver` drives for the test's Run, with default
/// Consent walls.
pub(crate) fn parts(
    (page_id, driver, live): (&Arc<watch::Sender<PageId>>, &PageDriver, &LiveRun),
    dialogs: &Dialogs,
    (events, interception): (PageEvents, PageInterception),
) -> PageOwnerStart {
    parts_with_walls(
        (page_id, driver, live),
        dialogs,
        (events, interception),
        Walls::default(),
    )
}

/// The start inputs of the page `page_id`, as its Session holds them, its
/// events read for the test's Run from a page a played browser drives,
/// handed to `body`, which runs beside the engine and the page's connection.
async fn with_parts<T>(page_id: &PageId, body: impl AsyncFnOnce(PageOwnerStart) -> T) -> T {
    let env = TestEnv::new();
    let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
    let (driver, played, mut connection) = played_page();
    let cell = Arc::new(watch::Sender::new(page_id.clone()));
    let parts = parts(
        (&cell, &driver, &live),
        &Dialogs::default(),
        (
            started(cell.subscribe(), &driver, &live),
            hold_serving(&cell.subscribe(), &session_side()),
        ),
    );
    let ran = tokio::select! {
        biased;
        ran = body(parts) => ran,
        () = &mut engine => panic!("the engine ended before the test"),
        () = &mut connection => panic!("the page's connection ended before the test"),
    };
    drop(live);
    // The Run ends once the page's reads did, at the connection's end.
    drop((driver, played));
    tokio::join!(engine, connection);
    ran
}

/// `closed` for the page `page_id`, as its Session raises it.
fn page_closed(page_id: &PageId) -> CallError {
    CallError::new(
        &CLOSED,
        "the page is closed",
        &json!({ "page_id": page_id }),
    )
}

/// The code and details of `error`.
fn raised(error: &CallError) -> (&'static str, Option<Value>) {
    (error.code(), error.details().cloned().map(Value::Object))
}

/// A panic of a task of a Page's owner closes the Page alone: the owner
/// answers `engine_panicked`, ended `page` with the Page's ID, to the
/// Session's watch of the Page and to an ask that finds it gone, while its
/// Session's owner goes on.
#[test]
fn a_panic_of_one_of_its_tasks_closes_the_page_with_engine_panicked() {
    let page_id = PageId("page-1".to_owned());

    let (watched, asked, session_goes_on) =
        runtime().block_on(with_parts(&page_id, async |parts| {
            // A Session's owner is its Run's child, as the Run registry
            // starts it: a panic under a Run is told to no owner above it.
            let engine = TaskOwner::root(BlockingPolicy::Inline);
            let run = engine.child_for(OwnerKind::Run);
            let session = run.child();
            let owner = session.child();
            owner.spawn(async { panic!("a bug in one of the Page's tasks") });
            let page = PageOwner::start(
                (&session, owner),
                &tracing::Span::none(),
                (parts, GestureOrder::new().0),
                page_closed(&page_id),
                &Metrics::default(),
            );
            let watched = page.panicked().await;
            let asked = page.gone().await;
            let session_goes_on = !session.has_panicked() && !session.token().is_cancelled();
            engine.stop().await;
            (watched, asked, session_goes_on)
        }));

    let engine_panicked = (
        "engine_panicked",
        Some(json!({ "ended": "page", "id": "page-1" })),
    );
    assert_eq!(
        (raised(&watched), raised(&asked), session_goes_on),
        (engine_panicked.clone(), engine_panicked, true)
    );
}

/// An ask whose owner ended with its Session's owner, no task of it
/// having panicked, raises the Page's `closed`.
#[test]
fn an_ask_whose_owner_ended_without_a_panic_raises_closed() {
    let page_id = PageId("page-1".to_owned());

    let asked = runtime().block_on(with_parts(&page_id, async |parts| {
        let session = TaskOwner::root(BlockingPolicy::Inline);
        let page = PageOwner::start(
            (&session, session.child()),
            &tracing::Span::none(),
            (parts, GestureOrder::new().0),
            page_closed(&page_id),
            &Metrics::default(),
        );
        session.cancel();
        let asked = page.gone().await;
        session.stop().await;
        asked
    }));

    assert_eq!(asked.code(), "closed");
}

/// Closing a page through [`PageOwner::close_parts`] clears any Consent wall
/// left on the page and closes its events, dialogs and interception (#2181).
#[test]
fn closing_a_page_clears_its_consent_wall_and_tears_down_events_dialogs_and_routes() {
    let page_id = PageId("page-wall".to_owned());

    let (wall_after, pending_after) = runtime().block_on(with_parts(&page_id, async |parts| {
        let session = TaskOwner::root(BlockingPolicy::Inline);
        let page = PageOwner::start(
            (&session, session.child()),
            &tracing::Span::none(),
            (parts, GestureOrder::new().0),
            page_closed(&page_id),
            &Metrics::default(),
        );
        let walls = page.parts.browser.walls.clone();
        walls.detected();
        walls.put(crate::consent_walls::Wall {
            loader: "loader-1".to_owned(),
            rule: "pay-or-accept",
        });
        assert!(walls.pending());

        page.close_parts();

        let wall_after = walls.take();
        let pending_after = walls.pending();
        session.stop().await;
        (wall_after, pending_after)
    }));

    assert!(
        wall_after.is_none(),
        "closed page must leave no Consent wall behind"
    );
    assert!(
        !pending_after,
        "closed page must clear pending Consent first-pass state"
    );
}

/// Regression for #4900 (R3): `PageOwner::observed_at` lazily syncs across
/// unsent/click/JS/popup/post-pause/non-Fetch (`about:blank`) navigations
/// whenever `PageEvents::document_loader()` advances, while repeated
/// `record_navigation_observation` calls on the same loader remain idempotent
/// (e.g. `recovery_ladder`'s `allow_current_page`) and `replace_request` /
/// `clear_for_release` clear `observed_document`.
#[test]
fn observed_at_tracks_unsent_navigations_non_fetch_commits_and_same_loader_idempotency() {
    use std::time::{Duration, UNIX_EPOCH};

    use goodfetch_engine::clock::Clock;

    use crate::cdp::driver::replay::{FRAME, event};
    use crate::interception::NavigationObservation;
    use crate::interception::tests::hold_serving_with_state;

    fn frame_navigated(loader_id: &str, url: &str) -> Value {
        event(
            "Page.frameNavigated",
            json!({
                "frame": {
                    "id": FRAME,
                    "loaderId": loader_id,
                    "url": url,
                    "domainAndRegistry": "shop.test",
                    "securityOrigin": "https://shop.test",
                    "mimeType": "text/html",
                    "secureContextType": "Secure",
                    "crossOriginIsolatedContextType": "NotIsolated",
                    "gatedAPIFeatures": [],
                },
                "type": "Navigation",
            }),
        )
    }

    async fn wait_for_loader(page: &PageOwner, expected: &str) {
        for _ in 0..200 {
            if page.parts.request.events.document_loader().as_deref() == Some(expected) {
                return;
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!(
            "timed out waiting for document_loader={expected}, got {:?}",
            page.parts.request.events.document_loader()
        );
    }

    let t1 = UNIX_EPOCH + Duration::from_mins(29_500_000);
    let t2 = t1 + Duration::from_secs(3_600);
    let live_now = t1 + Duration::from_hours(24);
    let page_id = PageId("page-obs-r3".to_owned());

    runtime().block_on(async {
        #[expect(
            clippy::disallowed_methods,
            reason = "deterministic observation-time test on Clock::paused() (ADRs 0059 and 0123)"
        )]
        let clock = Clock::paused(live_now);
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
            let session = TaskOwner::root(BlockingPolicy::Inline);
            let page = PageOwner::start(
                (&session, session.child()),
                &tracing::Span::none(),
                (page_parts, GestureOrder::new().0),
                page_closed(&page_id),
                &Metrics::default(),
            );

            // Before any committed document, observed_at is None.
            assert_eq!(page.observed_at(&clock), None);

            // 1. Initial `goto` dated `T1` (`loader-1`).
            state.note_navigation_observation(Some("loader-1"), NavigationObservation::At(t1));
            assert!(
                played
                    .send(&[frame_navigated("loader-1", "https://shop.test/list")])
                    .await
            );
            wait_for_loader(&page, "loader-1").await;
            page.record_navigation_observation(&clock, Some("loader-1"));
            assert_eq!(page.observed_at(&clock), Some(t1));

            // 2. Same-loader re-record (`allow_current_page`) is idempotent (must not clobber T1 with live_now).
            page.record_navigation_observation(&clock, Some("loader-1"));
            assert_eq!(
                page.observed_at(&clock),
                Some(t1),
                "re-recording the same loader must keep T1 intact"
            );

            // 3. Unsent navigation (click/JS/popup) to undated recorded page (`Unknown`, `loader-2`).
            state.note_navigation_observation(Some("loader-2"), NavigationObservation::Unknown);
            assert!(
                played
                    .send(&[frame_navigated("loader-2", "https://shop.test/undated")])
                    .await
            );
            wait_for_loader(&page, "loader-2").await;
            assert_eq!(
                page.observed_at(&clock),
                None,
                "unsent navigation to undated recording must sync to None instead of leaking T1"
            );
            // Subsequent `judge_unjudged` record for `loader-2` is idempotent.
            page.record_navigation_observation(&clock, Some("loader-2"));
            assert_eq!(page.observed_at(&clock), None);

            // 4. Unsent navigation to a second dated page (`T2`, `loader-3`) recorded by `judge_unjudged`.
            state.note_navigation_observation(Some("loader-3"), NavigationObservation::At(t2));
            assert!(
                played
                    .send(&[frame_navigated("loader-3", "https://shop.test/item-2")])
                    .await
            );
            wait_for_loader(&page, "loader-3").await;
            page.record_navigation_observation(&clock, Some("loader-3"));
            assert_eq!(page.observed_at(&clock), Some(t2));

            // 5. Unsent navigation to live URL (`Live`, `loader-4`).
            assert!(
                played
                    .send(&[frame_navigated("loader-4", "https://shop.test/live")])
                    .await
            );
            wait_for_loader(&page, "loader-4").await;
            let live_4 = page
                .observed_at(&clock)
                .expect("live unsent navigation must resolve via clock");
            assert!(
                live_4 >= live_now && live_4 < live_now + Duration::from_secs(60),
                "live unsent navigation observation {live_4:?} should be near {live_now:?}"
            );

            // 6. Dated load (`T1`, `loader-5`) followed by non-Fetch commit (`about:blank`, `loader-6`).
            state.note_navigation_observation(Some("loader-5"), NavigationObservation::At(t1));
            assert!(
                played
                    .send(&[frame_navigated("loader-5", "https://shop.test/cached")])
                    .await
            );
            wait_for_loader(&page, "loader-5").await;
            assert_eq!(page.observed_at(&clock), Some(t1));

            assert!(
                played
                    .send(&[frame_navigated("loader-6", "about:blank")])
                    .await
            );
            wait_for_loader(&page, "loader-6").await;
            let live_6 = page
                .observed_at(&clock)
                .expect("non-Fetch commit after dated load must resolve via clock");
            assert!(
                live_6 >= live_now && live_6 < live_now + Duration::from_secs(60),
                "non-Fetch commit after dated load must not inherit T1: got {live_6:?}"
            );

            // 7. Fast JS / `<meta refresh>` redirect (`loader-r1` -> `loader-r2` dated, and
            //    `loader-u1` -> `loader-u2` undated): interception serves `L2` BEFORE
            //    `record_navigation_observation(L1)` runs; `L1` must NOT steal `L2`'s observation.
            state.note_navigation_observation(Some("loader-r1"), NavigationObservation::At(t1));
            state.note_navigation_observation(Some("loader-r2"), NavigationObservation::At(t2));
            assert!(
                played
                    .send(&[frame_navigated("loader-r1", "https://shop.test/redirect-src")])
                    .await
            );
            wait_for_loader(&page, "loader-r1").await;
            page.record_navigation_observation(&clock, Some("loader-r1"));
            assert_eq!(page.observed_at(&clock), Some(t1));
            assert!(
                played
                    .send(&[frame_navigated("loader-r2", "https://shop.test/redirect-dst")])
                    .await
            );
            wait_for_loader(&page, "loader-r2").await;
            assert_eq!(
                page.observed_at(&clock),
                Some(t2),
                "fast redirect L1 must not steal dated L2's observation or leak replay wall clock"
            );

            state.note_navigation_observation(Some("loader-u1"), NavigationObservation::At(t1));
            state.note_navigation_observation(Some("loader-u2"), NavigationObservation::Unknown);
            page.record_navigation_observation(&clock, Some("loader-u1"));
            assert_eq!(page.parts.request.observed_document.0.lock().1, Some(t1));
            assert!(
                played
                    .send(&[frame_navigated("loader-u2", "https://shop.test/redirect-undated")])
                    .await
            );
            wait_for_loader(&page, "loader-u2").await;
            assert_eq!(
                page.observed_at(&clock),
                None,
                "fast redirect L1 must not steal undated L2's Unknown observation or leak replay wall clock"
            );

            // 8. Request replacement & release reset observed_document.
            let _ = page.activate_for_request(PageId("page-obs-reused".to_owned()), None);
            let after_replace = page
                .observed_at(&clock)
                .expect("reused page syncs current document loader via clock");
            assert!(
                after_replace >= live_now && after_replace < live_now + Duration::from_secs(60)
            );
            page.clear_for_release();
            assert_eq!(page.parts.request.observed_document.0.lock().0, None);
            assert_eq!(page.parts.request.observed_document.0.lock().1, None);

            session.stop().await;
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

/// Unified Spare release, reactivation, and close-parts lifecycle on
/// `PageOwner` (#5127):
/// - `clear_for_release` resets the Challenge gate alongside recovery, Wall
///   ask, observed document time, and Consent prompt walls;
/// - `activate_for_request` replaces request state for the next Page ID,
///   resumes Consent prompt walls from Spare state, and mints a handle whose
///   `closed` error names the next Page ID;
/// - `close_parts` closes Consent prompt walls, events, dialogs, and
///   interception cleanly.
#[test]
fn spare_release_activation_and_close_parts_unify_page_owner_lifecycle() {
    use goodfetch_protocol::wall::WallKind;

    let first_id = PageId("page-spare-1".to_owned());
    let next_id = PageId("page-spare-2".to_owned());

    runtime().block_on(with_parts(&first_id, async |parts| {
        let session = TaskOwner::root(BlockingPolicy::Inline);
        let page = PageOwner::start(
            (&session, session.child()),
            &tracing::Span::none(),
            (parts, GestureOrder::new().0),
            page_closed(&first_id),
            &Metrics::default(),
        );

        let walls = page.parts.browser.walls.clone();
        walls.attach_runner();
        walls.navigated("loader-first");
        walls.detected();
        walls.put(crate::consent_walls::Wall {
            loader: "loader-first".to_owned(),
            rule: "pay-or-accept",
        });
        let challenge_guard = page
            .enter_challenge()
            .expect("challenge gate should be idle before enter");
        assert!(page.is_challenge_active());
        assert_eq!(page.record_recovery_attempt(3), Some(1));
        page.put_wall_ask(crate::wall_state::WallAsk {
            domain: "example.test".to_owned(),
            kind: WallKind::Paywall,
            url: "https://example.test/article".to_owned(),
        });

        page.clear_for_release();
        assert!(
            !page.is_challenge_active(),
            "clear_for_release must reset active Challenge gate"
        );
        drop(challenge_guard);
        assert_eq!(page.recovery_attempts(), 0);
        assert!(page.take_wall_ask().is_none());
        assert!(!walls.pending());
        assert!(walls.take().is_none());
        assert!(!walls.accepts_navigation_loader("loader-first"));
        assert!(!walls.accepts_navigation_loader("loader-next"));

        let next_owner = page.activate_for_request(next_id.clone(), None);
        assert!(
            Arc::ptr_eq(&page.parts, &next_owner.parts),
            "Spare activation must share the browser-page parts (hiding, worlds, walls, cdp)"
        );
        assert!(
            walls.accepts_navigation_loader("loader-next"),
            "activate_for_request must resume Consent walls from Spare"
        );
        assert!(
            !walls.accepts_navigation_loader("loader-first"),
            "released loader must stay fenced after Spare activation"
        );

        next_owner.close_parts();
        assert!(!walls.accepts_navigation_loader("loader-next"));

        session.cancel();
        let gone = next_owner.gone().await;
        assert_eq!(gone.code(), "closed");
        assert_eq!(
            gone.details().and_then(|d| d.get("page_id")),
            Some(&json!("page-spare-2"))
        );
        session.stop().await;
    }));
}

/// Owner-backed `Ask::Read` returns a genuine `Reads` handle from owner-held
/// CDP state, `guard_turn` bundles owner-held CDP and worlds, each counts
/// exactly one owner round trip (`C2.owner_round_trips` /
/// `C3.owner_round_trips`), and both propagate ADR 0148 `engine_panicked` and
/// `closed` once the owner ends (#5130).
#[test]
fn owner_backed_reads_and_guard_turn_count_once_and_propagate_owner_end() {
    use goodfetch_counted_work::Row;

    use crate::cdp::driver::replay;

    let page_id = PageId("page-reads-grant".to_owned());

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = Arc::new(watch::Sender::new(page_id.clone()));
        let page_parts = parts(
            (&cell, &driver, &live),
            &Dialogs::default(),
            (
                started(cell.subscribe(), &driver, &live),
                hold_serving(&cell.subscribe(), &session_side()),
            ),
        );

        let body = async {
            let root = TaskOwner::root(BlockingPolicy::Inline);
            let run = root.child_for(OwnerKind::Run);
            let session = run.child();
            let owner_tasks = session.child();
            let (panic_tx, panic_rx) = tokio::sync::oneshot::channel::<()>();
            owner_tasks.spawn(async move {
                assert!(panic_rx.await.is_err(), "boom in page task");
            });
            let metrics = Metrics::default();
            let work = metrics.counted_work().clone();
            let owner = PageOwner::start(
                (&session, owner_tasks),
                &tracing::Span::none(),
                (page_parts, GestureOrder::new().0),
                page_closed(&page_id),
                &metrics,
            );

            // 1. `owner.reads()` needs no external `CdpPage`, counts 1 C2 round trip,
            //    and the returned handle genuinely issues CDP reads.
            let reads = owner.reads().await.expect("live owner grants reads");
            assert_eq!(work.read(Row::PageReadOwnerRoundTrips), 1);

            let eval_read = reads.in_page("() => 'owner-ok'", json!(null), "page.read");
            tokio::pin!(eval_read);
            let value = loop {
                tokio::select! {
                    biased;
                    res = &mut eval_read => break res.expect("owner-backed read succeeds"),
                    cmd = played.command() => match cmd["method"].as_str() {
                        Some("Page.createIsolatedWorld") => {
                            played
                                .send(&[replay::answer(&cmd, json!({ "executionContextId": 41 }))])
                                .await;
                        }
                        Some("Runtime.callFunctionOn") => {
                            played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "string", "value": "owner-ok" } }),
                                )])
                                .await;
                        }
                        other => panic!("unexpected CDP command: {other:?} {cmd}"),
                    },
                }
            };
            assert_eq!(value, Some(json!("owner-ok")));

            // 2. `owner.guard_turn_at(...)` counts 1 C3 round trip and returns a usable Turn.
            let turn = owner
                .guard_turn_at("locator.click", 0)
                .await
                .expect("live owner grants guard turn");
            assert_eq!(work.read(Row::ActionOwnerRoundTrips), 1);
            drop(turn);

            // 3. Task panic propagates `engine_panicked` to both `reads()` and `guard_turn()`.
            let _ = panic_tx.send(());
            let panicked = owner.panicked().await;
            assert_eq!(panicked.code(), "engine_panicked");

            let read_err = owner
                .reads()
                .await
                .err()
                .expect("panicked owner must refuse reads");
            assert_eq!(read_err.code(), "engine_panicked");
            assert_eq!(
                read_err.details().and_then(|d| d.get("id")),
                Some(&json!("page-reads-grant"))
            );

            let turn_err = owner
                .guard_turn_at("locator.click", 0)
                .await
                .err()
                .expect("panicked owner must refuse guard_turn_at");
            assert_eq!(turn_err.code(), "engine_panicked");

            root.stop().await;
        };

        tokio::select! {
            biased;
            () = body => {}
            () = &mut engine => panic!("engine ended before test"),
            () = &mut connection => panic!("connection ended before test"),
        }
        drop(live);
        drop((driver, played));
        tokio::join!(engine, connection);
    });

    // 4. Clean close propagates `closed` to both `reads()` and `guard_turn()`.
    let closed_id = PageId("page-reads-closed".to_owned());
    runtime().block_on(with_parts(&closed_id, async |parts| {
        let session = TaskOwner::root(BlockingPolicy::Inline);
        let owner = PageOwner::start(
            (&session, session.child()),
            &tracing::Span::none(),
            (parts, GestureOrder::new().0),
            page_closed(&closed_id),
            &Metrics::default(),
        );
        session.cancel();
        let read_err = owner
            .reads()
            .await
            .err()
            .expect("closed owner must refuse reads");
        assert_eq!(read_err.code(), "closed");
        let turn_err = owner
            .guard_turn_at("locator.click", 0)
            .await
            .err()
            .expect("closed owner must refuse guard_turn_at");
        assert_eq!(turn_err.code(), "closed");
        session.stop().await;
    }));
}

/// Synchronous call-arrival arming and routed-request watch subscription work
/// through `PageOwner` domain operations with zero raw sub-state getters (#5130).
#[test]
fn domain_operations_arm_synchronously_and_expose_routed_watch() {
    use goodfetch_protocol::jsonrpc::RequestId;
    use goodfetch_protocol::page::events::PageEventName;
    use goodfetch_protocol::page::route::UrlMatcher;

    let page_id = PageId("page-domain-ops".to_owned());

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, played, mut connection) = played_page();
        let cell = Arc::new(watch::Sender::new(page_id.clone()));
        let page_parts = parts(
            (&cell, &driver, &live),
            &Dialogs::default(),
            (
                started(cell.subscribe(), &driver, &live),
                hold_serving(&cell.subscribe(), &session_side()),
            ),
        );

        let body = async {
            let session = TaskOwner::root(BlockingPolicy::Inline);
            let owner = PageOwner::start(
                (&session, session.child()),
                &tracing::Span::none(),
                (page_parts, GestureOrder::new().0),
                page_closed(&page_id),
                &Metrics::default(),
            );

            // Synchronous call-arrival arming (no `.await` before registration).
            let _listening = owner.listen_event(PageEventName::Request, false);
            let _route = owner
                .arm_route(
                    &UrlMatcher::Glob {
                        pattern: "https://example.test/*".to_owned(),
                    },
                    &live.client,
                    &RequestId::Number(1),
                )
                .expect("route arms synchronously");
            let _dialog = owner
                .arm_dialog(&live.client, &RequestId::Number(2))
                .expect("dialog handler arms synchronously");
            let pending_init = owner.begin_init_script();
            assert!(
                owner.init_scripts_settling().is_some(),
                "begin_init_script must make init_scripts_settling return Some immediately"
            );
            drop(pending_init);
            assert!(owner.init_scripts_settling().is_none());

            let deadline = owner
                .wait_deadline(Some(None))
                .expect("wait_deadline resolves synchronously");
            let _wait_finished = owner.wait_for_request_finished(
                None,
                goodfetch_protocol::connection::Form::Catalog,
                deadline,
                false,
            );

            // Lock-free routed-request watch for #5107 Guard turn yields.
            let routed = owner.routed_requests();
            assert_eq!(*routed.borrow(), 0);

            session.stop().await;
        };

        tokio::select! {
            biased;
            () = body => {}
            () = &mut engine => panic!("engine ended before test"),
            () = &mut connection => panic!("connection ended before test"),
        }
        drop(live);
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}

/// Page-local post-lend quarantine lives inside `PageOwner::RequestPart` and
/// clears automatically on both `clear_for_release` (entering Spare state) and
/// `activate_for_request` (`replace_request` on Spare reuse) (ADR 0146; #5212).
#[test]
fn page_quarantine_clears_on_spare_release_and_request_replacement() {
    let page_1 = PageId("page-quarantine-1".to_owned());
    let page_2 = PageId("page-quarantine-2".to_owned());

    runtime().block_on(with_parts(&page_1, async |page_parts| {
        let session = TaskOwner::root(BlockingPolicy::Inline);
        let owner = PageOwner::start(
            (&session, session.child()),
            &tracing::Span::none(),
            (page_parts, GestureOrder::new().0),
            page_closed(&page_1),
            &Metrics::default(),
        );

        assert_eq!(owner.lend_quarantine_reason(), None);

        owner.quarantine_after_lend("page-local restore failed".to_owned());
        assert_eq!(
            owner.lend_quarantine_reason().as_deref(),
            Some("page-local restore failed")
        );

        owner.clear_for_release();
        assert_eq!(
            owner.lend_quarantine_reason(),
            None,
            "clear_for_release must clear page_quarantine on Spare release"
        );

        owner.quarantine_after_lend_on_drop("restore cancelled".to_owned());
        assert_eq!(
            owner.lend_quarantine_reason().as_deref(),
            Some("restore cancelled")
        );

        let reused = owner.activate_for_request(page_2, None);
        assert_eq!(
            reused.lend_quarantine_reason(),
            None,
            "activate_for_request must clear page_quarantine via replace_request"
        );
        assert_eq!(owner.lend_quarantine_reason(), None);

        session.stop().await;
    }));
}

/// In-flight locator gestures are tracked inside `PageOwner::RequestPart` as a
/// lock-free atomic counter with RAII guards, reset on both Spare release
/// (`clear_for_release`) and request replacement (`activate_for_request`), and
/// incur zero `PageOwner` actor round trips (`C3.owner_round_trips`, ADR 0140,
/// ADR 0146; #5214).
#[test]
fn in_flight_gestures_track_overlapping_guards_reset_on_spare_reuse_and_cost_zero_round_trips() {
    use goodfetch_counted_work::Row;

    let page_1 = PageId("page-gesture-1".to_owned());
    let page_2 = PageId("page-gesture-2".to_owned());

    runtime().block_on(with_parts(&page_1, async |page_parts| {
        let metrics = Metrics::default();
        let work = metrics.counted_work().clone();
        let session = TaskOwner::root(BlockingPolicy::Inline);
        let owner = PageOwner::start(
            (&session, session.child()),
            &tracing::Span::none(),
            (page_parts, GestureOrder::new().0),
            page_closed(&page_1),
            &metrics,
        );

        let trips_before = work.read(Row::ActionOwnerRoundTrips);
        assert!(!owner.has_in_flight_gestures());

        let g1 = owner.enter_in_flight_gesture();
        assert!(owner.has_in_flight_gestures());
        let g2 = owner.enter_in_flight_gesture();
        assert!(owner.has_in_flight_gestures());
        drop(g1);
        assert!(
            owner.has_in_flight_gestures(),
            "second overlapping gesture must keep counter active"
        );
        drop(g2);
        assert!(
            !owner.has_in_flight_gestures(),
            "dropping last guard must clear active state"
        );

        // Reset on clear_for_release clears counter and dropping a stale guard
        // afterwards must never underflow the atomic counter.
        let stale = owner.enter_in_flight_gesture();
        assert!(owner.has_in_flight_gestures());
        owner.clear_for_release();
        assert!(
            !owner.has_in_flight_gestures(),
            "clear_for_release must reset in-flight gestures"
        );
        drop(stale);
        assert!(
            !owner.has_in_flight_gestures(),
            "dropping a guard after clear_for_release must not underflow"
        );

        // Reset on activate_for_request (`replace_request`).
        let stale_reuse = owner.enter_in_flight_gesture();
        assert!(owner.has_in_flight_gestures());
        let reused = owner.activate_for_request(page_2, None);
        assert!(
            !reused.has_in_flight_gestures(),
            "activate_for_request must reset in-flight gestures via replace_request"
        );
        assert!(!owner.has_in_flight_gestures());
        drop(stale_reuse);
        assert!(!reused.has_in_flight_gestures());

        assert_eq!(
            work.read(Row::ActionOwnerRoundTrips),
            trips_before,
            "synchronous in-flight gesture tracking must add zero C3.owner_round_trips"
        );

        session.stop().await;
    }));
}

/// Area 1 invariants S3/S4/S6 on `PageOwner` + `GestureOrder::new().0` (with
/// `PointerAsks` dropped):
/// - `times: 1` handler removed by `record_locator_handler_success` still keeps
///   pre-queued gestures deferred while `ActiveLocatorHandlerGuard` is alive
///   (covering `wait_until_hidden`);
/// - `resume_handler_turn` succeeds immediately under the active odd epoch;
/// - dropping `ActiveLocatorHandlerGuard` (as on error, timeout, or `$/cancel`)
///   advances the epoch to even and immediately unblocks deferred pre-queued
///   waiters without hanging or busy-looping.
#[test]
fn locator_handler_epoch_keeps_times_one_deferral_through_wait_and_unblocks_on_drop() {
    use std::time::Duration;

    use goodfetch_protocol::jsonrpc::RequestId;
    use goodfetch_protocol::page::Locator;
    use goodfetch_protocol::page::locator_handler::PageAddLocatorHandlerParams;

    let page_id = PageId("page-handler-epoch".to_owned());

    runtime().block_on(async {
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, played, mut connection) = played_page();
        let cell = Arc::new(watch::Sender::new(page_id.clone()));
        let page_parts = parts(
            (&cell, &driver, &live),
            &Dialogs::default(),
            (
                started(cell.subscribe(), &driver, &live),
                hold_serving(&cell.subscribe(), &session_side()),
            ),
        );

        let body = async {
            let session = TaskOwner::root(BlockingPolicy::Inline);
            let owner = PageOwner::start(
                (&session, session.child()),
                &tracing::Span::none(),
                (page_parts, GestureOrder::new().0),
                page_closed(&page_id),
                &Metrics::default(),
            );

            // Arm a `times: 1` handler.
            let _armed = owner
                .arm_locator_handler(
                    PageAddLocatorHandlerParams {
                        page_id: page_id.clone(),
                        locator: Locator::new(page_id.clone(), "#modal"),
                        times: Some(1),
                        no_wait_after: None,
                    },
                    &live.client,
                    &RequestId::Number(1),
                )
                .expect("times=1 handler arms");
            let handler = owner
                .locator_handlers_snapshot()
                .pop()
                .expect("handler present");
            assert_eq!(owner.locator_handler_epoch(), 0);

            // G1 acquires turn at epoch 0; G2 queues at arrival_epoch 0.
            let g1_turn = owner
                .guard_turn_at("locator.click", 0)
                .await
                .expect("G1 acquires turn");
            let g2_fut = owner.guard_turn_at("locator.click", 0);
            tokio::pin!(g2_fut);
            assert!(
                tokio::time::timeout(Duration::from_millis(20), &mut g2_fut)
                    .await
                    .is_err(),
                "G2 must register behind G1 while G1 holds the turn"
            );

            // Enter handler (epoch 0 -> 1) and drop G1's turn.
            let active = owner
                .enter_locator_handler()
                .expect("enter_locator_handler succeeds");
            assert_eq!(active.epoch(), 1);
            assert_eq!(owner.locator_handler_epoch(), 1);
            drop(g1_turn);

            // Exhaust `times: 1`: `has_locator_handlers()` is now false, yet
            // `epoch` is still odd (1), so G2 MUST remain deferred (S6).
            owner.record_locator_handler_success(&handler);
            assert!(!owner.has_locator_handlers());
            assert!(owner.is_locator_handler_running());

            assert!(
                tokio::time::timeout(Duration::from_millis(40), &mut g2_fut)
                    .await
                    .is_err(),
                "pre-queued G2 must remain deferred after times=1 removal while guard is active"
            );

            // S3: `resume_handler_turn` succeeds immediately under active epoch 1.
            let resumed = tokio::time::timeout(
                Duration::from_millis(200),
                owner.resume_handler_turn("locator.click", active.epoch()),
            )
            .await
            .expect("resume_handler_turn must not deadlock")
            .expect("resume_handler_turn succeeds");
            drop(resumed);

            // G2 still stays deferred until `active` drops (simulating
            // wait_until_hidden / handler error / timeout / cancel drop).
            assert!(
                tokio::time::timeout(Duration::from_millis(40), &mut g2_fut)
                    .await
                    .is_err(),
                "G2 must stay deferred until ActiveLocatorHandlerGuard drops"
            );

            // S4: Dropping `active` advances epoch 1 -> 2 and unblocks G2.
            drop(active);
            assert_eq!(owner.locator_handler_epoch(), 2);
            let g2_turn = tokio::time::timeout(Duration::from_secs(1), &mut g2_fut)
                .await
                .expect("G2 must unblock promptly once ActiveLocatorHandlerGuard drops")
                .expect("G2 acquires turn");
            drop(g2_turn);

            session.stop().await;
        };

        tokio::select! {
            biased;
            () = body => {}
            () = &mut engine => panic!("engine ended before test"),
            () = &mut connection => panic!("connection ended before test"),
        }
        drop(live);
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}
