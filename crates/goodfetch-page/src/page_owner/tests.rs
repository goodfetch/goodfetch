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
        init_scripts: InitScripts::new_with_counter(
            CdpPage::of(driver),
            run.clone(),
            page_id.subscribe(),
            Arc::new(crate::sync::AtomicU64::new(0)),
        ),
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
            // Subsequent `judge_unjudged_once` record for `loader-2` is idempotent.
            page.record_navigation_observation(&clock, Some("loader-2"));
            assert_eq!(page.observed_at(&clock), None);

            // 4. Unsent navigation to a second dated page (`T2`, `loader-3`) recorded by `judge_unjudged_once`.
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

            // 2. `owner.guard_turn(...)` counts 1 C3 round trip and returns a usable Turn.
            let turn = owner
                .guard_turn("locator.click")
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
                .guard_turn("locator.click")
                .await
                .err()
                .expect("panicked owner must refuse guard_turn");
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
            .guard_turn("locator.click")
            .await
            .err()
            .expect("closed owner must refuse guard_turn");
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
                .arm_route_pending(
                    &UrlMatcher::Glob {
                        pattern: "https://example.test/*".to_owned(),
                    },
                    &live.client,
                    &RequestId::Number(1),
                )
                .expect("route inserts synchronously")
                .activate()
                .expect("route activates synchronously");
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

/// While a Challenge ladder holds the page active, authorizing Step 4's
/// solver [`Client`] lets that exact Connection pass through `Pages::opened`
/// without deadlocking while keeping re-entrant `enter_challenge()` refused,
/// blocking unrelated Connections, and clearing authorization on drop or
/// `clear_for_release` (ADR 0033; #4400).
#[test]
fn challenge_solver_scope_authorizes_solver_connection_without_allowing_reentry() {
    let page_id = PageId("page-solver-scope".to_owned());

    runtime().block_on(async {
        let env1 = TestEnv::new();
        let env2 = TestEnv::new();
        let (live1, mut engine1): (LiveRun, Served) = LiveRun::start(&env1).await;
        let (live2, mut engine2): (LiveRun, Served) = LiveRun::start(&env2).await;
        let (driver, played, mut connection) = played_page();
        let cell = Arc::new(watch::Sender::new(page_id.clone()));
        let start = parts(
            (&cell, &driver, &live1),
            &Dialogs::default(),
            (
                started(cell.subscribe(), &driver, &live1),
                hold_serving(&cell.subscribe(), &session_side()),
            ),
        );

        let body = async {
            let session = TaskOwner::root(BlockingPolicy::Inline);
            let owner = PageOwner::start(
                (&session, session.child()),
                &tracing::Span::none(),
                (start, GestureOrder::new().0),
                page_closed(&page_id),
                &Metrics::default(),
            );

            assert!(!owner.is_challenge_active());
            assert!(!owner.is_authorized_challenge_solver(&live1.client));
            assert!(!owner.is_authorized_challenge_solver(&live2.client));

            let ladder_guard = owner
                .enter_challenge()
                .expect("challenge gate should be idle");
            assert!(owner.is_challenge_active());
            assert!(!owner.is_authorized_challenge_solver(&live1.client));

            // Authorize live1 as the active Step 4 solver.
            let solver_guard = owner.authorize_challenge_solver(live1.client.clone());
            assert!(owner.is_challenge_active());
            assert!(
                owner.enter_challenge().is_none(),
                "re-entrant enter_challenge must still be refused while Step 4 solver is authorized"
            );
            assert!(owner.is_authorized_challenge_solver(&live1.client));
            assert!(
                !owner.is_authorized_challenge_solver(&live2.client),
                "unrelated Connection must remain unauthorized during Step 4"
            );

            // Dropping the Step 4 solver guard revokes authorization immediately
            // while keeping the Challenge ladder gate active for post-step work.
            drop(solver_guard);
            assert!(owner.is_challenge_active());
            assert!(!owner.is_authorized_challenge_solver(&live1.client));

            // `clear_for_release` clears both active gate and solver authorization.
            let solver_guard2 = owner.authorize_challenge_solver(live1.client.clone());
            assert!(owner.is_authorized_challenge_solver(&live1.client));
            owner.clear_for_release();
            assert!(!owner.is_challenge_active());
            assert!(!owner.is_authorized_challenge_solver(&live1.client));
            drop(solver_guard2);
            drop(ladder_guard);

            session.stop().await;
        };

        tokio::select! {
            biased;
            () = body => {}
            () = &mut engine1 => panic!("engine1 ended before test"),
            () = &mut engine2 => panic!("engine2 ended before test"),
            () = &mut connection => panic!("connection ended before test"),
        }
        drop(live1);
        drop(live2);
        drop((driver, played));
        tokio::join!(engine1, engine2, connection);
    });
}

/// Dropping `ChallengeSolverGuard` (`solver_scope`) clears solver authorization
/// and revokes every page-scoped and Session-scoped route owned by the solver's
/// Connection while leaving unrelated Connections' routes intact (ADR 0033; #4400).
#[test]
fn dropping_challenge_solver_guard_revokes_solver_page_and_session_routes_only() {
    use futures_util::FutureExt as _;
    use goodfetch_protocol::jsonrpc::RequestId;
    use goodfetch_protocol::page::route::{RouteEnded, UrlMatcher};

    use crate::interception::{Interception, Scope};

    let page_id = PageId("page-solver-route-revoke".to_owned());

    runtime().block_on(async {
        let env1 = TestEnv::new();
        let env2 = TestEnv::new();
        let (solver, mut engine1): (LiveRun, Served) = LiveRun::start(&env1).await;
        let (other, mut engine2): (LiveRun, Served) = LiveRun::start(&env2).await;
        let (driver, played, mut connection) = played_page();
        let cell = Arc::new(watch::Sender::new(page_id.clone()));
        let session_interception = session_side();
        let start = parts(
            (&cell, &driver, &solver),
            &Dialogs::default(),
            (
                started(cell.subscribe(), &driver, &solver),
                hold_serving(&cell.subscribe(), &session_interception),
            ),
        );

        let body = async {
            let session = TaskOwner::root(BlockingPolicy::Inline);
            let owner = PageOwner::start(
                (&session, session.child()),
                &tracing::Span::none(),
                (start, GestureOrder::new().0),
                page_closed(&page_id),
                &Metrics::default(),
            );
            let matcher = UrlMatcher::Glob {
                pattern: "**/*".to_owned(),
            };
            let _ladder_guard = owner.enter_challenge().expect("challenge enters");
            let solver_guard = owner.authorize_challenge_solver(solver.client.clone());
            let revoked = solver_guard.revoked_routes_counter();

            let solver_page_route = owner
                .arm_route_pending(&matcher, &solver.client, &RequestId::Number(1))
                .expect("solver page route inserts")
                .activate()
                .expect("solver page route activates");
            let solver_session_route = Interception::arm_pending(
                Scope::Session(&session_interception),
                &matcher,
                &solver.client,
                &RequestId::Number(2),
            )
            .expect("solver session route inserts")
            .activate()
            .expect("solver session route activates");
            let other_session_route = Interception::arm_pending(
                Scope::Session(&session_interception),
                &matcher,
                &other.client,
                &RequestId::Number(3),
            )
            .expect("unrelated session route inserts")
            .activate()
            .expect("unrelated session route activates");

            assert!(owner.has_routes_for_client(&solver.client));
            assert!(owner.has_routes_for_client(&other.client));

            drop(solver_guard);

            assert!(!owner.is_authorized_challenge_solver(&solver.client));
            assert_eq!(revoked.load(std::sync::atomic::Ordering::Acquire), 2);
            assert!(!owner.has_routes_for_client(&solver.client));
            assert!(owner.has_routes_for_client(&other.client));
            assert!(matches!(
                solver_page_route.ended().now_or_never(),
                Some(Ok(RouteEnded {}))
            ));
            assert!(matches!(
                solver_session_route.ended().now_or_never(),
                Some(Ok(RouteEnded {}))
            ));
            let mut other_ended = Box::pin(other_session_route.ended());
            assert!(other_ended.as_mut().now_or_never().is_none());
            drop(other_ended);

            session.stop().await;
        };

        tokio::select! {
            biased;
            () = body => {}
            () = &mut engine1 => panic!("engine1 ended before test"),
            () = &mut engine2 => panic!("engine2 ended before test"),
            () = &mut connection => panic!("connection ended before test"),
        }
        drop(solver);
        drop(other);
        drop((driver, played));
        tokio::join!(engine1, engine2, connection);
    });
}

/// Dekker `arm_route_pending` racing `ChallengeSolverGuard::drop`:
/// - `A1 < D2`: a solver pending route inserted before `solver_scope` drops is
///   removed and retired by `Drop` (`revoked_routes == 1`) and `activate()`
///   fails with zero epoch bump;
/// - `D1 < D2 < A1 < A2`: a post-drop pending route sees `!is_authorized_solver`
///   during active challenge, aborts cleanly with zero epoch bump, and never
///   activates;
/// - an unrelated client's aborted pending route leaves `route_generation()`
///   unchanged (zero spurious epoch bump) (ADR 0033; #4400).
#[test]
fn arm_route_pending_racing_challenge_solver_guard_drop_never_activates_post_drop_route() {
    use goodfetch_protocol::jsonrpc::RequestId;
    use goodfetch_protocol::page::route::UrlMatcher;

    let page_id = PageId("page-dekker-route-race".to_owned());

    runtime().block_on(async {
        let env1 = TestEnv::new();
        let env2 = TestEnv::new();
        let (solver, mut engine1): (LiveRun, Served) = LiveRun::start(&env1).await;
        let (other, mut engine2): (LiveRun, Served) = LiveRun::start(&env2).await;
        let (driver, played, mut connection) = played_page();
        let cell = Arc::new(watch::Sender::new(page_id.clone()));
        let session_interception = session_side();
        let start = parts(
            (&cell, &driver, &solver),
            &Dialogs::default(),
            (
                started(cell.subscribe(), &driver, &solver),
                hold_serving(&cell.subscribe(), &session_interception),
            ),
        );

        let body = async {
            let session = TaskOwner::root(BlockingPolicy::Inline);
            let owner = PageOwner::start(
                (&session, session.child()),
                &tracing::Span::none(),
                (start, GestureOrder::new().0),
                page_closed(&page_id),
                &Metrics::default(),
            );
            let matcher = UrlMatcher::Glob {
                pattern: "**/*".to_owned(),
            };
            let _ladder_guard = owner.enter_challenge().expect("challenge enters");
            let solver_guard = owner.authorize_challenge_solver(solver.client.clone());
            let revoked = solver_guard.revoked_routes_counter();
            let epoch0 = owner.route_generation();

            // Case A (A1 < D2): solver inserts pending route before guard drop.
            let pending_pre = owner
                .arm_route_pending(&matcher, &solver.client, &RequestId::Number(1))
                .expect("pre-drop pending route inserts");
            assert_eq!(owner.route_generation(), epoch0);

            drop(solver_guard);

            assert!(!owner.is_authorized_challenge_solver(&solver.client));
            assert!(owner.is_challenge_active());
            assert_eq!(revoked.load(std::sync::atomic::Ordering::Acquire), 1);
            assert!(
                pending_pre.activate().is_err(),
                "pre-drop pending route revoked by guard drop must fail activate()"
            );
            assert_eq!(owner.route_generation(), epoch0);
            assert!(!owner.has_routes_for_client(&solver.client));

            // Case B (D1 < D2 < A1 < A2): post-drop route sees blocker on recheck and aborts.
            let pending_post = owner
                .arm_route_pending(&matcher, &solver.client, &RequestId::Number(2))
                .expect("post-drop pending route inserts");
            assert!(
                owner.is_challenge_active()
                    && !owner.is_authorized_challenge_solver(&solver.client),
                "post-insert Dekker recheck must observe cleared solver authorization"
            );
            pending_post.abort();
            assert_eq!(owner.route_generation(), epoch0);
            assert!(!owner.has_routes_for_client(&solver.client));

            // Unrelated client aborting on recheck leaves epoch untouched.
            let pending_other = owner
                .arm_route_pending(&matcher, &other.client, &RequestId::Number(3))
                .expect("unrelated pending route inserts");
            assert!(
                owner.is_challenge_active() && !owner.is_authorized_challenge_solver(&other.client)
            );
            pending_other.abort();
            assert_eq!(owner.route_generation(), epoch0);
            assert!(!owner.has_routes_for_client(&other.client));

            session.stop().await;
        };

        tokio::select! {
            biased;
            () = body => {}
            () = &mut engine1 => panic!("engine1 ended before test"),
            () = &mut engine2 => panic!("engine2 ended before test"),
            () = &mut connection => panic!("connection ended before test"),
        }
        drop(solver);
        drop(other);
        drop((driver, played));
        tokio::join!(engine1, engine2, connection);
    });
}
