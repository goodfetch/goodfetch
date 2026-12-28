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

use super::{BrowserPagePart, PageOwner, PageParts, RequestPart};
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

/// The parts of the page whose request's Page ID `page_id` holds, which
/// `driver` drives for the test's Run: `events` and `interception`, read
/// from the same cell, its dialogs, which `dialogs` answers, its init
/// scripts, none yet, and no wall nor live hiding.
pub(crate) fn parts(
    (page_id, driver, live): (&Arc<watch::Sender<PageId>>, &PageDriver, &LiveRun),
    dialogs: &Dialogs,
    (events, interception): (PageEvents, PageInterception),
) -> PageParts {
    let run = &live.run.identity;
    PageParts {
        browser: BrowserPagePart {
            walls: Walls::default(),
            hiding: Hiding::new(None, Arc::new(Sheets::new(driver, run))),
            worlds: driver.worlds().clone(),
        },
        request: RequestPart {
            page_id: Arc::clone(page_id),
            events,
            dialogs: dialogs.start(page_id.subscribe(), CdpPage::of(driver), run),
            init_scripts: InitScripts::new(CdpPage::of(driver), run.clone(), page_id.subscribe()),
            interception,
            recovery: crate::page_owner::PageRecovery::default(),
            challenge: crate::page_owner::PageChallenge::default(),
            wall_ask: crate::wall_state::WallAskSlot::default(),
            observed_document: crate::page_owner::ObservedDocument::default(),
        },
        tasks: run.clone(),
    }
}

/// The parts of the page `page_id`, as its Session holds them, its events
/// read for the test's Run from a page a played browser drives, handed to
/// `body`, which runs beside the engine and the page's connection.
async fn with_parts<T>(page_id: &PageId, body: impl AsyncFnOnce(PageParts) -> T) -> T {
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

/// Closing a page through the one teardown (`PageOwners::close`) clears any
/// Consent wall left on the page and closes its events, dialogs and
/// interception (#2181).
#[test]
fn closing_a_page_clears_its_consent_wall_and_tears_down_events_dialogs_and_routes() {
    let page_id = PageId("page-wall".to_owned());

    let (wall_after, pending_after, owner_removed) =
        runtime().block_on(with_parts(&page_id, async |parts| {
            let session = TaskOwner::root(BlockingPolicy::Inline);
            let page = PageOwner::start(
                (&session, session.child()),
                &tracing::Span::none(),
                (parts, GestureOrder::new().0),
                page_closed(&page_id),
                &Metrics::default(),
            );
            let walls = page.consent_walls().clone();
            walls.detected();
            walls.put(crate::consent_walls::Wall {
                loader: "loader-1".to_owned(),
                rule: "pay-or-accept",
            });
            assert!(walls.pending());

            let owners = super::PageOwners::default();
            owners.kept(page_id.clone(), page);
            owners.close(std::slice::from_ref(&page_id));

            let wall_after = walls.take();
            let pending_after = walls.pending();
            let owner_removed = owners.get(&page_id).is_none();
            session.stop().await;
            (wall_after, pending_after, owner_removed)
        }));

    assert!(
        wall_after.is_none(),
        "closed page must leave no Consent wall behind"
    );
    assert!(
        !pending_after,
        "closed page must clear pending Consent first-pass state"
    );
    assert!(owner_removed, "closed page must be removed from PageOwners");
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
            if page.events().document_loader().as_deref() == Some(expected) {
                return;
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!(
            "timed out waiting for document_loader={expected}, got {:?}",
            page.events().document_loader()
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

        let walls = page.consent_walls().clone();
        walls.attach_runner();
        walls.navigated("loader-first");
        walls.detected();
        walls.put(crate::consent_walls::Wall {
            loader: "loader-first".to_owned(),
            rule: "pay-or-accept",
        });
        let challenge_guard = page
            .challenge()
            .enter()
            .expect("challenge gate should be idle before enter");
        assert!(page.challenge().is_active());
        assert_eq!(page.recovery().record_attempt(3), Some(1));
        page.put_wall_ask(crate::wall_state::WallAsk {
            domain: "example.test".to_owned(),
            kind: WallKind::Paywall,
            url: "https://example.test/article".to_owned(),
        });

        page.clear_for_release();
        assert!(
            !page.challenge().is_active(),
            "clear_for_release must reset active Challenge gate"
        );
        drop(challenge_guard);
        assert_eq!(page.recovery().count(), 0);
        assert!(page.take_wall_ask().is_none());
        assert!(!walls.pending());
        assert!(walls.take().is_none());
        assert!(!walls.accepts_navigation_loader("loader-first"));
        assert!(!walls.accepts_navigation_loader("loader-next"));

        let next_owner = page.activate_for_request(next_id.clone(), None);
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
