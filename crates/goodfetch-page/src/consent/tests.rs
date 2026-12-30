//! Deterministic CDP-ordering regression tests for the Consent prompt runner
//! and `recovery::detect` (`#4553`, ADR 0048, ADR 0064, ADR 0140 C4).

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::connection::CLOSED;
use goodfetch_protocol::page::{PageId, PageResponse, SessionId};
use goodfetch_test_support::{TestEnv, runtime};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::messages::BINDING;
use super::{Consent, RunPowers};
use crate::blocks::NoBlocks;
use crate::cdp::driver::PageDriver;
use crate::cdp::driver::replay::{self, FRAME, Played};
use crate::consent_walls::{ConsentAcceptedState, VerdictWait, Wall, Walls};
use crate::dialogs::Dialogs;
use crate::gesture_order::GestureOrder;
use crate::hiding::{Part, Sheets};
use crate::interception::tests::{hold_serving, session_side};
use crate::live_run::{LiveRun, Served, played_page};
use crate::page_events::tests::started as started_events;
use crate::page_owner::PageOwner;
use crate::recovery::{self, Checking, ConsentCheck, DetectionPlan, Judging, LoginState};
use crate::sync::AsyncMutex as Mutex;
use crate::wall_state::RefetchEligibility;

const WALL_URL: &str = "https://consent.test/hidden-wall";

/// Builds a main-frame `Page.frameNavigated` event naming `loader`.
fn frame_navigated(loader: &str, url: &str) -> Value {
    replay::event(
        "Page.frameNavigated",
        json!({
            "frame": {
                "id": FRAME,
                "loaderId": loader,
                "url": url,
                "domainAndRegistry": "consent.test",
                "securityOrigin": "https://consent.test",
                "mimeType": "text/html",
                "secureContextType": "Secure",
                "crossOriginIsolatedContextType": "NotIsolated",
                "gatedAPIFeatures": [],
            },
            "type": "Navigation",
        }),
    )
}

/// Builds a `Runtime.bindingCalled` event on the Consent binding in `context`.
fn binding_called(context: i64, payload: &Value) -> Value {
    replay::event(
        "Runtime.bindingCalled",
        json!({
            "name": BINDING,
            "payload": payload.to_string(),
            "executionContextId": context,
        }),
    )
}

fn wall_outcome(url: &str) -> Value {
    json!({
        "kind": "outcome",
        "url": url,
        "action": "wall",
        "rule": "heuristic",
        "reason": "covers",
    })
}

fn page_response(loader: &str, url: &str) -> PageResponse {
    PageResponse {
        url: url.to_owned(),
        status: 200,
        status_text: "OK".to_owned(),
        headers: BTreeMap::new(),
        encoding: None,
        from_service_worker: false,
        request_id: loader.to_owned(),
        redirect_chain: Vec::new(),
    }
}

struct Harness {
    page_id: PageId,
    session_id: SessionId,
    live: LiveRun,
    driver: PageDriver,
    owner: PageOwner,
    walls: Walls,
    sheets: Arc<Sheets>,
    accepted_consent: Arc<Mutex<ConsentAcceptedState>>,
    source_persisted: Arc<crate::sync::Mutex<usize>>,
    wall_cache_tags: Arc<crate::sync::Mutex<Vec<String>>>,
    played: Played,
    engine: Served,
    connection: Served,
    session_tasks: TaskOwner,
    on_child: crate::page_children::OnChild,
}

impl Harness {
    async fn start(env: &TestEnv) -> Self {
        Self::start_with_settings(env, serde_json::Map::new()).await
    }

    async fn start_with_settings(env: &TestEnv, settings: serde_json::Map<String, Value>) -> Self {
        Self::start_with(env, settings, watch::channel(None).1).await
    }

    async fn start_with_control_holder(
        env: &TestEnv,
        control_holder: watch::Receiver<Option<String>>,
    ) -> Self {
        Self::start_with(env, serde_json::Map::new(), control_holder).await
    }

    async fn start_with(
        env: &TestEnv,
        settings: serde_json::Map<String, Value>,
        control_holder: watch::Receiver<Option<String>>,
    ) -> Self {
        let page_id = PageId("page-consent-race".to_owned());
        let session_id = SessionId("session-consent-race".to_owned());
        let (live, mut engine) = LiveRun::start_with_settings(env, settings).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = Arc::new(watch::Sender::new(page_id.clone()));
        let (order, pointer) = GestureOrder::new();
        let walls = Walls::default();
        let parts = crate::page_owner::tests::parts_with_walls(
            (&cell, &driver, &live),
            &Dialogs::default(),
            (
                started_events(cell.subscribe(), &driver, &live),
                hold_serving(&cell.subscribe(), &session_side()),
            ),
            walls.clone(),
        );
        let session_tasks = TaskOwner::root(BlockingPolicy::Inline);
        let closed = CallError::new(
            &CLOSED,
            "the page is closed",
            &json!({ "page_id": &page_id }),
        );
        let owner = PageOwner::start(
            (&session_tasks, session_tasks.child()),
            &tracing::Span::none(),
            (parts, order),
            closed,
            &Metrics::default(),
        );
        let sheets = Arc::new(Sheets::new(&driver, &live.run.identity));
        let accepted_consent = Arc::new(Mutex::new(ConsentAcceptedState::default()));
        let source_persisted = Arc::new(crate::sync::Mutex::new(0));
        let persist_counter = Arc::clone(&source_persisted);
        let wall_cache_tags = Arc::new(crate::sync::Mutex::new(Vec::new()));
        let cache_tags = Arc::clone(&wall_cache_tags);
        let consent = Consent::default();
        let on_child = {
            let start_fut = consent.start(
                cell.subscribe(),
                (&driver, pointer),
                RunPowers {
                    identity: live.run.identity.clone(),
                    trace: live.run.trace.clone(),
                    run_index: live.run.engine.run_index().clone(),
                    audit: live.run.engine.audit().clone(),
                    session_id: session_id.clone(),
                    accepted_consent: Arc::clone(&accepted_consent),
                    on_source_changed: Some(Arc::new(move || {
                        *persist_counter.lock() += 1;
                        Box::pin(async {})
                    })),
                    navigation_provenance: live.run.navigation_provenance.clone(),
                    run_walls: live.run.walls.clone(),
                    on_wall_cache_tag: Some(Arc::new(move |domain: &str| {
                        cache_tags.lock().push(domain.to_owned());
                    })),
                    control_holder,
                },
                &sheets,
                &walls,
            );
            tokio::pin!(start_fut);
            loop {
                tokio::select! {
                    biased;
                    started = &mut start_fut => {
                        break started.expect("Consent::start succeeds against scripted browser");
                    }
                    command = played.command() => {
                        assert_eq!(command["method"], "Page.addScriptToEvaluateOnNewDocument");
                        played
                            .send(&[replay::answer(&command, json!({ "identifier": "1" }))])
                            .await;
                    }
                    () = &mut engine => panic!("engine ended during Consent::start"),
                    () = &mut connection => panic!("CDP connection ended during Consent::start"),
                }
            }
        };
        Self {
            page_id,
            session_id,
            live,
            driver,
            owner,
            walls,
            sheets,
            accepted_consent,
            source_persisted,
            wall_cache_tags,
            played,
            engine,
            connection,
            session_tasks,
            on_child,
        }
    }

    async fn read_command(
        played: &mut Played,
        engine: &mut Served,
        connection: &mut Served,
    ) -> Value {
        tokio::select! {
            biased;
            command = played.command() => command,
            () = &mut *engine => panic!("engine ended before expected CDP command"),
            () = &mut *connection => panic!("CDP connection ended before expected CDP command"),
        }
    }

    async fn next_command(&mut self) -> Value {
        Self::read_command(&mut self.played, &mut self.engine, &mut self.connection).await
    }

    /// Completes `Runtime.addBinding` and `START` after `create` returned `ctx`.
    async fn answer_bind_and_start(&mut self, create: &Value, ctx: i64) {
        self.played
            .send(&[replay::answer(create, json!({ "executionContextId": ctx }))])
            .await;
        let bind = self.next_command().await;
        assert_eq!(bind["method"], "Runtime.addBinding");
        self.played.send(&[replay::answer(&bind, json!({}))]).await;
        let start_cmd = self.next_command().await;
        assert_eq!(start_cmd["method"], "Runtime.callFunctionOn");
        self.played
            .send(&[replay::answer(
                &start_cmd,
                json!({ "result": { "type": "string", "value": "started" } }),
            )])
            .await;
    }

    /// Yields 16 runtime turns while asserting no CDP command is emitted.
    async fn assert_no_command(&mut self) {
        for _ in 0..16 {
            tokio::select! {
                biased;
                command = self.played.command() => panic!("unexpected CDP command: {command}"),
                () = &mut self.engine => panic!("engine ended unexpectedly"),
                () = &mut self.connection => panic!("CDP connection ended unexpectedly"),
                () = tokio::task::yield_now() => {}
            }
        }
    }

    /// Yields 16 runtime turns while polling `pending`, asserting neither
    /// `pending` resolves nor any CDP command is emitted.
    async fn assert_gated<T>(
        played: &mut Played,
        engine: &mut Served,
        connection: &mut Served,
        mut pending: Pin<&mut impl Future<Output = T>>,
        stage: &str,
    ) {
        for _ in 0..16 {
            tokio::select! {
                biased;
                _ = &mut pending => panic!("future finished prematurely during {stage}"),
                command = played.command() => panic!("unexpected CDP command during {stage}: {command}"),
                () = &mut *engine => panic!("engine ended unexpectedly during {stage}"),
                () = &mut *connection => panic!("CDP connection ended unexpectedly during {stage}"),
                () = tokio::task::yield_now() => {}
            }
        }
    }

    fn detection_reads(&self) -> u64 {
        self.live
            .run
            .identity
            .metrics()
            .counted_work()
            .read(Row::NavigationDetectionReads)
    }

    async fn await_verdict_after_wall(&mut self, ctx: i64, expected_loader: &str) {
        let clock = self.live.run.identity.clock();
        let verdict_fut =
            self.walls
                .verdict_until(None, clock.now() + Duration::from_secs(30), clock);
        tokio::pin!(verdict_fut);
        self.played
            .send(&[
                binding_called(ctx, &wall_outcome(WALL_URL)),
                binding_called(ctx, &json!({ "kind": "settled" })),
            ])
            .await;
        let ended = tokio::select! {
            biased;
            ended = &mut verdict_fut => ended,
            () = &mut self.engine => panic!("engine ended unexpectedly"),
            () = &mut self.connection => panic!("CDP connection ended unexpectedly"),
        };
        assert_eq!(ended, VerdictWait::Settled);
        assert_eq!(
            self.walls.take(),
            Some(Wall {
                loader: expected_loader.to_owned(),
                rule: "consent-wall-covers",
            })
        );
    }

    async fn finish(self) {
        let Self {
            live,
            driver,
            owner,
            played,
            engine,
            connection,
            session_tasks,
            ..
        } = self;
        drop(owner);
        session_tasks.stop().await;
        drop(live);
        drop((driver, played));
        tokio::join!(engine, connection);
    }
}

/// Race 1 (#4553): `recovery::detect` does not send `pageCheck` over CDP while
/// `consent::begin` is still awaiting `Navigated`, `Runtime.addBinding`, or
/// `START` for the committed loader; once `START` returns, `pageCheck` reuses
/// the same guard world and `C4.detection_reads` stays strictly 2.
#[test]
fn page_check_waits_for_consent_start_over_cdp_and_counts_two_reads() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        let checking = Checking {
            declared: None,
            login: Arc::new(LoginState::default()),
        };
        let response = page_response("loader-1", WALL_URL);
        let read = {
            let judging = Judging {
                run: &h.live.run,
                session: &h.session_id,
                page_id: &h.page_id,
                driver: &h.driver,
                owner: &h.owner,
                blocks: &NoBlocks,
                checking: &checking,
                refetch_eligibility: RefetchEligibility {
                    logged_in: false,
                    identified: false,
                    exit_kept: false,
                },
                requested: Some(WALL_URL),
                operation: Some("page.goto"),
            };
            let detect_fut = recovery::detect(
                &judging,
                &response,
                DetectionPlan {
                    markers: &[],
                    consent: ConsentCheck::On {
                        loader: Some("loader-1"),
                        wait_limit: Duration::from_secs(30),
                    },
                    read_encoding: false,
                    loader: Some("loader-1"),
                    pool_state: crate::recovery::PoolStateWatch::Off,
                },
            );
            tokio::pin!(detect_fut);

            let (played, engine, connection) = (&mut h.played, &mut h.engine, &mut h.connection);
            // Even before `Page.frameNavigated` arrives, `detect` stays gated.
            Harness::assert_gated(
                played,
                engine,
                connection,
                detect_fut.as_mut(),
                "before frameNavigated",
            )
            .await;

            played.send(&[frame_navigated("loader-1", WALL_URL)]).await;
            let create = Harness::read_command(played, engine, connection).await;
            assert_eq!(create["method"], "Page.createIsolatedWorld");
            played
                .send(&[replay::answer(&create, json!({ "executionContextId": 10 }))])
                .await;

            let bind = Harness::read_command(played, engine, connection).await;
            assert_eq!(bind["method"], "Runtime.addBinding");
            Harness::assert_gated(
                played,
                engine,
                connection,
                detect_fut.as_mut(),
                "pending Runtime.addBinding",
            )
            .await;
            played.send(&[replay::answer(&bind, json!({}))]).await;

            let start_cmd = Harness::read_command(played, engine, connection).await;
            assert!(
                start_cmd["params"]["functionDeclaration"]
                    .as_str()
                    .is_some_and(|src| src.starts_with("function start(")),
                "expected START before pageCheck, got {start_cmd}"
            );
            Harness::assert_gated(
                played,
                engine,
                connection,
                detect_fut.as_mut(),
                "pending START",
            )
            .await;
            played
                .send(&[replay::answer(
                    &start_cmd,
                    json!({ "result": { "type": "string", "value": "started" } }),
                )])
                .await;

            let check_cmd = tokio::select! {
                biased;
                command = played.command() => command,
                res = &mut detect_fut => panic!("detect finished before pageCheck reply: {}", res.is_ok()),
                () = &mut *engine => panic!("engine ended before pageCheck command"),
                () = &mut *connection => panic!("CDP connection ended before pageCheck command"),
            };
            assert_eq!(check_cmd["method"], "Runtime.callFunctionOn");
            assert_eq!(check_cmd["params"]["executionContextId"], 10);
            assert!(
                check_cmd["params"]["functionDeclaration"]
                    .as_str()
                    .is_some_and(|src| src.contains("function pageCheck(")),
                "expected pageCheck after START, got {check_cmd}"
            );
            let check_value = json!({
                "markers": [], "found": [], "password": false, "robots": [], "consent": "detecting"
            });
            played
                .send(&[replay::answer(
                    &check_cmd,
                    json!({ "result": { "type": "object", "value": check_value } }),
                )])
                .await;

            tokio::select! {
                biased;
                res = &mut detect_fut => res.expect("composed detection read succeeds"),
                () = &mut *engine => panic!("engine ended unexpectedly"),
                () = &mut *connection => panic!("CDP connection ended unexpectedly"),
            }
        };
        assert!(read.consent_detected());
        assert_eq!(h.detection_reads(), 2);

        h.walls.detected_for("loader-1");
        h.await_verdict_after_wall(10, "loader-1").await;
        h.finish().await;
    });
}

/// Race 2 (#4553): a late `Page.frameNavigated` for the same loader processed
/// by `consent::listen` after `walls.detected_for(loader)` does not wipe `pass`
/// or wake `walls.verdict()` prematurely.
#[test]
fn late_frame_navigated_for_same_loader_does_not_cancel_pending_verdict_over_cdp() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.walls.detected_for("loader-1");
        {
            let clock = h.live.run.identity.clock();
            let verdict_fut =
                h.walls
                    .verdict_until(None, clock.now() + Duration::from_secs(30), clock);
            tokio::pin!(verdict_fut);

            let (played, engine, connection) = (&mut h.played, &mut h.engine, &mut h.connection);
            played.send(&[frame_navigated("loader-1", WALL_URL)]).await;
            let create = Harness::read_command(played, engine, connection).await;
            assert_eq!(create["method"], "Page.createIsolatedWorld");
            played
                .send(&[replay::answer(&create, json!({ "executionContextId": 20 }))])
                .await;
            let bind = Harness::read_command(played, engine, connection).await;
            assert_eq!(bind["method"], "Runtime.addBinding");
            played.send(&[replay::answer(&bind, json!({}))]).await;
            let start_cmd = Harness::read_command(played, engine, connection).await;
            assert_eq!(start_cmd["method"], "Runtime.callFunctionOn");
            played
                .send(&[replay::answer(
                    &start_cmd,
                    json!({ "result": { "type": "string", "value": "started" } }),
                )])
                .await;

            Harness::assert_gated(
                played,
                engine,
                connection,
                verdict_fut.as_mut(),
                "after same-loader Navigated and START",
            )
            .await;
        }
        assert!(h.walls.pending());

        h.await_verdict_after_wall(20, "loader-1").await;
        h.finish().await;
    });
}

/// When `loader-2` commits while `begin("loader-1")` is still awaiting
/// `Page.createIsolatedWorld`, the late reply for `loader-1` neither sends a
/// stale `START` nor overwrites `loader-2`'s loader ID on its reported wall.
#[test]
fn superseded_begin_cannot_overwrite_newer_loader_or_drop_its_wall_over_cdp() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.played
            .send(&[frame_navigated("loader-1", "https://consent.test/wall")])
            .await;
        let stale_create = h.next_command().await;
        assert_eq!(stale_create["method"], "Page.createIsolatedWorld");

        h.played
            .send(&[frame_navigated("loader-2", WALL_URL)])
            .await;
        let fresh_create = h.next_command().await;
        assert_eq!(fresh_create["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&fresh_create, 31).await;

        // Release `loader-1`'s delayed reply even with the same context ID.
        h.played
            .send(&[replay::answer(
                &stale_create,
                json!({ "executionContextId": 31 }),
            )])
            .await;
        h.assert_no_command().await;

        h.walls.detected_for("loader-2");
        h.await_verdict_after_wall(31, "loader-2").await;
        assert_eq!(h.detection_reads(), 1);
        h.finish().await;
    });
}

/// A duplicate `Page.frameNavigated` for the current loader does not spawn a
/// second `begin` task, send a second `START`, or double-count
/// `C4.detection_reads`.
#[test]
fn duplicate_frame_navigated_for_same_loader_does_not_spawn_second_begin() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.played
            .send(&[frame_navigated("loader-1", WALL_URL)])
            .await;
        let create = h.next_command().await;
        assert_eq!(create["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create, 40).await;
        assert_eq!(h.detection_reads(), 1);

        // Send a duplicate `Page.frameNavigated` naming the same loader.
        h.played
            .send(&[frame_navigated("loader-1", WALL_URL)])
            .await;
        h.assert_no_command().await;
        assert_eq!(h.detection_reads(), 1);

        h.finish().await;
    });
}

/// `StartedGuard` unblocks `wait_started` immediately when `consent::begin`
/// fails with a CDP error (e.g. `Page.createIsolatedWorld` fails), so
/// `recovery::detect` never stalls for `action_timeout`.
#[test]
fn started_guard_unblocks_wait_started_when_begin_fails_with_cdp_error() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        let walls = h.walls.clone();
        let wait_fut = walls.wait_started(
            "loader-err",
            Duration::from_secs(30),
            h.live.run.identity.clock(),
        );
        tokio::pin!(wait_fut);

        h.played
            .send(&[frame_navigated("loader-err", WALL_URL)])
            .await;
        let create = h.next_command().await;
        assert_eq!(create["method"], "Page.createIsolatedWorld");

        h.played
            .send(&[json!({
                "id": create["id"],
                "sessionId": replay::SESSION,
                "error": { "code": -32000, "message": "No frame for given id found" },
            })])
            .await;

        let ready = tokio::select! {
            biased;
            ready = &mut wait_fut => ready,
            () = &mut h.engine => panic!("engine ended unexpectedly"),
            () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
        };
        assert!(ready, "CDP error in begin must still settle wait_started");
        h.finish().await;
    });
}

/// `RunnerGuard` unblocks `wait_started` immediately when the page's Run owner
/// cancels `consent::listen` and in-flight `begin` tasks.
#[test]
fn runner_guard_unblocks_wait_started_when_run_cancels() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        let clock = h.live.run.identity.clock();
        let walls = h.walls.clone();
        let wait_fut = walls.wait_started("loader-cancel", Duration::from_secs(30), clock);
        tokio::pin!(wait_fut);

        h.played
            .send(&[frame_navigated("loader-cancel", WALL_URL)])
            .await;
        let create = h.next_command().await;
        assert_eq!(create["method"], "Page.createIsolatedWorld");

        let Harness {
            live,
            driver,
            owner,
            played,
            mut engine,
            connection,
            session_tasks,
            ..
        } = h;
        // Dropping `live` releases the Run and cancels its owner token while
        // `begin` is awaiting `Page.createIsolatedWorld`. `owner` stays alive
        // until after `wait_fut` wakes so the wakeup must come from the
        // cancelled consent tasks (and `PageEvents` still holds a task on the
        // Run's owner, so `engine` only finishes after `owner` stops below).
        drop(live);
        let ready = tokio::select! {
            biased;
            ready = &mut wait_fut => ready,
            () = &mut engine => panic!("engine ended before wait_started woke"),
        };
        assert!(ready, "cancelling consent listener must wake wait_started");

        drop(owner);
        session_tasks.stop().await;
        drop((driver, played));
        tokio::join!(engine, connection);
    });
}

/// `RunnerGuard` unblocks `wait_started` immediately when the CDP connection
/// closes before `Page.frameNavigated` ever arrives.
#[test]
fn runner_guard_unblocks_wait_started_when_cdp_connection_ends() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let h = Harness::start(&env).await;
        let clock = h.live.run.identity.clock();
        let walls = h.walls.clone();
        let wait_fut = walls.wait_started("loader-gone", Duration::from_secs(30), clock);
        tokio::pin!(wait_fut);

        let Harness {
            live,
            driver,
            owner,
            played,
            mut engine,
            connection,
            session_tasks,
            ..
        } = h;
        // Closing the scripted browser side drops the CDP event stream once
        // `connection` drives the reader to EOF.
        drop(played);
        let (ready, ()) = tokio::join!(
            async {
                tokio::select! {
                    biased;
                    ready = &mut wait_fut => ready,
                    () = &mut engine => panic!("engine ended before wait_started woke"),
                }
            },
            connection,
        );
        assert!(
            ready,
            "CDP disconnect must drop RunnerGuard and wake wait_started"
        );

        drop(owner);
        session_tasks.stop().await;
        drop((live, driver));
        engine.await;
    });
}

/// A stale `Sheets::release` naming a superseded loader does not prematurely
/// release live hiding rules for the current loader, whereas settling the
/// current loader writes the held sheet.
#[test]
fn sheets_release_ignores_stale_loader_and_releases_current_loader_over_cdp() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.sheets.styled_main();
        h.played
            .send(&[frame_navigated("loader-1", "https://consent.test/wall")])
            .await;
        let create_1 = h.next_command().await;
        assert_eq!(create_1["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create_1, 51).await;

        h.played
            .send(&[frame_navigated("loader-2", WALL_URL)])
            .await;
        let create_2 = h.next_command().await;
        assert_eq!(create_2["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create_2, 52).await;

        h.sheets
            .set_in_page(
                &FRAME.to_owned(),
                Part::Hiding,
                ".ad { display: none; }".to_owned(),
                None,
            )
            .await
            .expect("held hiding rule queues cleanly");

        // Neither a direct stale `Sheets::release("loader-1")` nor a stale
        // `settled` binding from context 51 may release `loader-2`'s sheet.
        let (main_session, main_frame) = h.driver.main_document_key();
        h.sheets
            .release(&main_session, &main_frame, Some("loader-1"))
            .await
            .expect("stale release is a no-op");
        h.played
            .send(&[binding_called(51, &json!({ "kind": "settled" }))])
            .await;
        h.assert_no_command().await;

        // Settling `loader-2`'s own context releases its held hiding sheet.
        h.played
            .send(&[binding_called(52, &json!({ "kind": "settled" }))])
            .await;
        let create_sheet = h.next_command().await;
        assert_eq!(create_sheet["method"], "CSS.createStyleSheet");
        h.played
            .send(&[replay::answer(
                &create_sheet,
                json!({ "styleSheetId": "sheet-2" }),
            )])
            .await;
        let set_sheet = h.next_command().await;
        assert_eq!(set_sheet["method"], "CSS.setStyleSheetText");
        assert_eq!(set_sheet["params"]["text"], ".ad { display: none; }");
        h.played
            .send(&[replay::answer(&set_sheet, json!({}))])
            .await;

        h.finish().await;
    });
}

fn accepted_outcome(url: &str) -> Value {
    json!({
        "kind": "outcome",
        "url": url,
        "action": "accepted",
        "rule": "heuristic",
        "reason": "covers",
        "verified": true,
    })
}

fn consent_cookie(name: &str, domain: &str) -> Value {
    json!({
        "name": name,
        "value": "1",
        "domain": domain,
        "path": "/",
        "expires": -1.0,
        "size": name.len() + 1,
        "httpOnly": false,
        "secure": false,
        "session": true,
        "priority": "Medium",
        "sourceScheme": "Secure",
        "sourcePort": 443,
    })
}

/// Drives the `detected` -> `wall` -> `"accept"` handshake on context `ctx`
/// (including `location.href` read and pre-acceptance empty snapshot).
async fn approve_consent_wall(h: &mut Harness, ctx: i64, url: &str) {
    h.played
        .send(&[
            binding_called(ctx, &json!({ "kind": "detected" })),
            binding_called(ctx, &json!({ "kind": "wall", "id": 1, "reason": "covers" })),
        ])
        .await;
    let url_cmd = h.next_command().await;
    assert_eq!(url_cmd["method"], "Runtime.callFunctionOn");
    h.played
        .send(&[replay::answer(
            &url_cmd,
            json!({ "result": { "type": "string", "value": url } }),
        )])
        .await;
    let pre_cookies = h.next_command().await;
    assert_eq!(pre_cookies["method"], "Storage.getCookies");
    h.played
        .send(&[replay::answer(&pre_cookies, json!({ "cookies": [] }))])
        .await;
    let pre_storage = h.next_command().await;
    assert_eq!(pre_storage["method"], "Runtime.callFunctionOn");
    h.played
        .send(&[replay::answer(
            &pre_storage,
            json!({ "result": { "type": "object", "subtype": "null", "value": null } }),
        )])
        .await;
    let answer_cmd = h.next_command().await;
    assert_eq!(answer_cmd["method"], "Runtime.callFunctionOn");
    assert_eq!(
        answer_cmd["params"]["arguments"][0]["value"]["value"],
        "accept"
    );
    h.played
        .send(&[replay::answer(
            &answer_cmd,
            json!({ "result": { "type": "boolean", "value": true } }),
        )])
        .await;
}

/// When the Consent prompt runner accepts a consent wall on an approved domain
/// and sends `outcome` (`accepted`) followed immediately by `settled`,
/// `walls.verdict()` does not resolve until the acceptance's post-snapshot,
/// consent-item diff, Audit log entry (`consent_wall_accepted`), and Provenance
/// entry have all been recorded.
#[test]
fn settled_waits_for_accepted_outcome_audit_and_consent_items_before_verdict_resolves() {
    let env = TestEnv::new();
    env.user_configuration("[settings.consent]\ndomains = [\"consent.test\"]\n");
    let settings = json!({ "consent": { "handling": "answer" } })
        .as_object()
        .cloned()
        .unwrap();
    runtime().block_on(async {
        let mut h = Harness::start_with_settings(&env, settings).await;
        h.played
            .send(&[frame_navigated("loader-1", WALL_URL)])
            .await;
        let create = h.next_command().await;
        assert_eq!(create["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create, 60).await;
        approve_consent_wall(&mut h, 60, WALL_URL).await;

        // Runner clicks accept and emits `outcome` (`accepted`) immediately followed by `settled`.
        {
            let clock = h.live.run.identity.clock();
            let verdict_fut = h.walls.verdict_until(None, clock.now() + Duration::from_secs(30), clock);
            tokio::pin!(verdict_fut);
            h.played
                .send(&[
                    binding_called(60, &accepted_outcome(WALL_URL)),
                    binding_called(60, &json!({ "kind": "settled" })),
                ])
                .await;

            // Post-accept snapshot must run BEFORE `verdict()` wakes up.
            let post_cookies = tokio::select! {
                biased;
                command = h.played.command() => command,
                ended = &mut verdict_fut => panic!("verdict resolved ({ended:?}) before accepted outcome finished recording"),
                () = &mut h.engine => panic!("engine ended unexpectedly"),
                () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
            };
            assert_eq!(post_cookies["method"], "Storage.getCookies");
            Harness::assert_gated(
                &mut h.played,
                &mut h.engine,
                &mut h.connection,
                verdict_fut.as_mut(),
                "while accepted outcome post-snapshot is in flight",
            )
            .await;
            h.played
                .send(&[replay::answer(
                    &post_cookies,
                    json!({ "cookies": [consent_cookie("consent_ok", "consent.test")] }),
                )])
                .await;

            let post_storage = tokio::select! {
                biased;
                command = h.played.command() => command,
                ended = &mut verdict_fut => panic!("verdict resolved ({ended:?}) before localStorage snapshot finished"),
                () = &mut h.engine => panic!("engine ended unexpectedly"),
                () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
            };
            assert_eq!(post_storage["method"], "Runtime.callFunctionOn");
            h.played
                .send(&[replay::answer(
                    &post_storage,
                    json!({ "result": { "type": "object", "subtype": "null", "value": null } }),
                )])
                .await;

            let ended = tokio::select! {
                biased;
                ended = &mut verdict_fut => ended,
                () = &mut h.engine => panic!("engine ended unexpectedly"),
                () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
            };
            assert_eq!(ended, VerdictWait::Settled);
        }

        // Immediately on verdict completion, both the Audit log entry and the
        // consent-set cookie diff are already recorded.
        let entries = h.live.run.engine.audit().export().unwrap();
        assert!(
            entries.iter().any(|entry| {
                entry.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
                    && entry.entry.details["domain"] == json!("consent.test")
                    && entry.entry.details["session_id"] == json!(h.session_id.0)
                    && entry.entry.details["layer"] == json!("user_configuration")
            }),
            "expected session-scoped consent_wall_accepted Audit entry immediately after verdict: {entries:?}"
        );
        assert_eq!(
            *h.source_persisted.lock(),
            1,
            "consent.domains acceptance must persist updated source metadata"
        );
        let recorded_consent = h.accepted_consent.lock().await;
        assert!(
            !recorded_consent.is_empty(),
            "expected consent-set cookie diff to be recorded before verdict resolved"
        );
        assert!(
            !recorded_consent.has_unconfirmed_scope()
                && recorded_consent.is_verified("consent.test"),
            "expected verified consent scope after successful post-accept snapshot"
        );
        drop(recorded_consent);

        h.finish().await;
    });
}

/// When the post-acceptance `snapshot_consent_state` stalls (e.g. `READ_PAGE_STORAGE`
/// never answers over CDP), `recorded()` times out cleanly instead of hanging
/// `consent::listen`: it skips the consent-item diff while still recording the
/// `consent_wall_accepted` Audit entry and letting `Message::Settled` resolve
/// `walls.verdict()` well before the verdict deadline.
#[test]
fn settled_resolves_and_records_audit_when_accepted_outcome_snapshot_stalls() {
    let env = TestEnv::new();
    env.user_configuration("[settings.consent]\ndomains = [\"consent.test\"]\n");
    let settings = json!({ "consent": { "handling": "answer" } })
        .as_object()
        .cloned()
        .unwrap();
    runtime().block_on(async {
        let mut h = Harness::start_with_settings(&env, settings).await;
        h.played
            .send(&[frame_navigated("loader-1", WALL_URL)])
            .await;
        let create = h.next_command().await;
        assert_eq!(create["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create, 61).await;
        approve_consent_wall(&mut h, 61, WALL_URL).await;

        {
            let clock = h.live.run.identity.clock();
            let started = clock.now();
            let verdict_fut = h.walls.verdict_until(None, clock.now() + Duration::from_secs(30), clock);
            tokio::pin!(verdict_fut);
            h.played
                .send(&[
                    binding_called(61, &accepted_outcome(WALL_URL)),
                    binding_called(61, &json!({ "kind": "settled" })),
                ])
                .await;

            // Answer `Storage.getCookies`, then deliberately leave
            // `Runtime.callFunctionOn` (`READ_PAGE_STORAGE`) unanswered.
            let post_cookies = tokio::select! {
                biased;
                command = h.played.command() => command,
                ended = &mut verdict_fut => panic!("verdict resolved ({ended:?}) before post-accept snapshot started"),
                () = &mut h.engine => panic!("engine ended unexpectedly"),
                () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
            };
            assert_eq!(post_cookies["method"], "Storage.getCookies");
            h.played
                .send(&[replay::answer(
                    &post_cookies,
                    json!({ "cookies": [consent_cookie("consent_ok", "consent.test")] }),
                )])
                .await;

            let post_storage = tokio::select! {
                biased;
                command = h.played.command() => command,
                ended = &mut verdict_fut => panic!("verdict resolved ({ended:?}) before READ_PAGE_STORAGE was sent"),
                () = &mut h.engine => panic!("engine ended unexpectedly"),
                () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
            };
            assert_eq!(post_storage["method"], "Runtime.callFunctionOn");

            // Never answer `post_storage`: the paused clock advances to the
            // snapshot timeout, `recorded()` skips the diff, writes the Audit
            // entry, and `Message::Settled` resolves `verdict()` as `true`.
            let ended = tokio::select! {
                biased;
                ended = &mut verdict_fut => ended,
                () = &mut h.engine => panic!("engine ended unexpectedly"),
                () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
            };
            assert_eq!(
                ended,
                VerdictWait::Settled,
                "verdict must resolve as settled when post-accept snapshot times out"
            );
            assert!(
                clock.now().saturating_duration_since(started) < Duration::from_secs(30),
                "snapshot timeout must settle well before the 30s verdict deadline"
            );
        }

        let entries = h.live.run.engine.audit().export().unwrap();
        assert!(
            entries.iter().any(|entry| {
                entry.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
                    && entry.entry.details["domain"] == json!("consent.test")
                    && entry.entry.details["session_id"] == json!(h.session_id.0)
                    && entry.entry.details["layer"] == json!("user_configuration")
            }),
            "expected session-scoped consent_wall_accepted Audit entry despite snapshot timeout: {entries:?}"
        );
        assert_eq!(
            *h.source_persisted.lock(),
            1,
            "consent acceptance timeout must still persist updated source metadata"
        );
        let consent_state = h.accepted_consent.lock().await;
        assert!(
            consent_state.is_empty(),
            "expected consent-item diff to be skipped when post-accept snapshot times out"
        );
        assert!(
            !consent_state.is_verified("consent.test")
                && consent_state.has_unconfirmed_scope()
                && consent_state.unconfirmed_domains().contains("consent.test"),
            "expected consent scope to be marked unconfirmed when post-accept snapshot times out (#4785)"
        );
        drop(consent_state);

        h.finish().await;
    });
}

/// Regression for the `runner.js` fire-and-forget vs `Message::Outcome` race:
/// when `Message::Sheet` (final hide) is followed immediately in the same CDP
/// batch by `Message::Outcome(Hidden)` without awaiting `ANSWER`, `consent.rs`
/// drains the in-flight `Sheet` task before `recorded()` runs so
/// `EffectiveFinalHide` is witnessed and `ConsentExtra` is granted rather than
/// dropping `Hidden`.
#[test]
fn fire_and_forget_sheet_immediately_followed_by_outcome_waits_for_effective_final_hide() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.sheets.styled_main();
        h.played
            .send(&[frame_navigated("loader-race", WALL_URL)])
            .await;
        let create = h.next_command().await;
        assert_eq!(create["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create, 71).await;

        let nav = crate::navigation_provenance::NavigationKey::new(
            h.page_id.clone(),
            "loader-race",
        );
        // Pre-claim the Ordinary slot (e.g. late prompt after page_weakly_checked):
        // if `Outcome(Hidden)` raced ahead of `Sheet`, `Hidden` would see
        // `witnessed_intervention == false` and be dropped (`slot = None`).
        assert!(h.live.run.navigation_provenance.claim_ordinary(&nav).is_some());

        let clock = h.live.run.identity.clock();
        h.walls.detected_for("loader-race");
        {
            let verdict_fut = h.walls.verdict_until(None, clock.now() + Duration::from_secs(10), clock);
            tokio::pin!(verdict_fut);

            // Send fire-and-forget Sheet + Outcome + Settled back-to-back with no
            // wait for `ANSWER` in between.
            h.played
                .send(&[
                    binding_called(
                        71,
                        &json!({
                            "kind": "sheet",
                            "id": 1,
                            "text": "#notice { display: none !important; }",
                        }),
                    ),
                    binding_called(
                        71,
                        &json!({
                            "kind": "outcome",
                            "url": WALL_URL,
                            "action": "hidden",
                            "rule": "cosmetic-rule",
                        }),
                    ),
                    binding_called(71, &json!({ "kind": "settled" })),
                ])
                .await;

            loop {
                tokio::select! {
                    biased;
                    ended = &mut verdict_fut => {
                        assert_eq!(
                            ended,
                            VerdictWait::Settled,
                            "verdict must settle once Sheet and Outcome complete"
                        );
                        break;
                    }
                    command = h.played.command() => {
                        match command["method"].as_str() {
                            Some("CSS.createStyleSheet") => {
                                h.played
                                    .send(&[replay::answer(&command, json!({ "styleSheetId": "s-race" }))])
                                    .await;
                            }
                            Some("CSS.setStyleSheetText") => {
                                h.played
                                    .send(&[replay::answer(&command, json!({}))])
                                    .await;
                            }
                            Some("Runtime.callFunctionOn") => {
                                h.played
                                    .send(&[replay::answer(
                                        &command,
                                        json!({ "result": { "type": "boolean", "value": true } }),
                                    )])
                                    .await;
                            }
                            other => panic!("unexpected CDP command during fire-and-forget race test: {other:?} ({command})"),
                        }
                    }
                    () = &mut h.engine => panic!("engine ended unexpectedly"),
                    () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
                }
            }
        }

        let snap = h.live.run.navigation_provenance.snapshot();
        let record = &snap[&nav];
        assert!(
            record.consent_acted(),
            "in-flight Sheet must record EffectiveFinalHide before Outcome runs"
        );
        assert_eq!(record.ordinary_entries, 1);
        assert_eq!(
            record.consent_extra_entries, 1,
            "Hidden must claim ConsentExtra instead of racing and getting dropped"
        );
        assert!(!record.proves_visitor_choice());
        assert_eq!(record.outcomes.len(), 1);
        assert_eq!(
            record.outcomes[0].outcome,
            crate::navigation_provenance::ConsentOutcomeKind::Hidden
        );

        h.finish().await;
    });
}

/// Regression for the `runner.js` fire-and-forget `HTMLElement.prototype.click`
/// (`void trusted(this)`) vs `Message::Outcome(Refused)` race: when
/// `Message::Click` is followed immediately in the same CDP batch by
/// `Message::Outcome(Refused)` without awaiting `ANSWER`, `consent.rs` drains
/// the in-flight `Click` task before `recorded()` runs so `DeliveredInput` is
/// witnessed (`proves_visitor_choice == true`) and `ConsentExtra` is granted.
#[test]
fn fire_and_forget_click_immediately_followed_by_outcome_waits_for_delivered_input() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.played
            .send(&[frame_navigated("loader-click-race", WALL_URL)])
            .await;
        let create = h.next_command().await;
        assert_eq!(create["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create, 72).await;

        let nav = crate::navigation_provenance::NavigationKey::new(
            h.page_id.clone(),
            "loader-click-race",
        );
        assert!(h.live.run.navigation_provenance.claim_ordinary(&nav).is_some());

        let clock = h.live.run.identity.clock();
        h.walls.detected_for("loader-click-race");
        {
            let verdict_fut = h.walls.verdict_until(None, clock.now() + Duration::from_secs(10), clock);
            tokio::pin!(verdict_fut);

            h.played
                .send(&[
                    binding_called(72, &json!({ "kind": "click", "id": 1, "handle": 7 })),
                    binding_called(
                        72,
                        &json!({
                            "kind": "outcome",
                            "url": WALL_URL,
                            "action": "refused",
                            "rule": "Onetrust",
                            "verified": true,
                        }),
                    ),
                    binding_called(72, &json!({ "kind": "settled" })),
                ])
                .await;

            loop {
                tokio::select! {
                    biased;
                    ended = &mut verdict_fut => {
                        assert_eq!(
                            ended,
                            VerdictWait::Settled,
                            "verdict must settle once Click and Outcome complete"
                        );
                        break;
                    }
                    command = h.played.command() => {
                        match command["method"].as_str() {
                            Some("Runtime.evaluate") => {
                                h.played
                                    .send(&[replay::answer(
                                        &command,
                                        json!({ "result": { "type": "object", "objectId": "guard-handle-7" } }),
                                    )])
                                    .await;
                            }
                            Some("Runtime.callFunctionOn") => {
                                let fn_decl = command["params"]["functionDeclaration"]
                                    .as_str()
                                    .unwrap_or_default();
                                let value = if fn_decl.contains("function answer(") {
                                    json!({ "result": { "type": "boolean", "value": true } })
                                } else if fn_decl.contains("this.check(") {
                                    json!({ "result": { "type": "object", "value": { "state": "armed", "x": 120.0, "y": 240.0 } } })
                                } else if fn_decl.contains("this.disarm()") {
                                    json!({ "result": { "type": "object", "value": { "state": "landed" } } })
                                } else {
                                    json!({ "result": { "type": "boolean", "value": true } })
                                };
                                h.played.send(&[replay::answer(&command, value)]).await;
                            }
                            Some("Input.dispatchMouseEvent") => {
                                h.played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                            other => panic!("unexpected CDP command during click race test: {other:?} ({command})"),
                        }
                    }
                    () = &mut h.engine => panic!("engine ended unexpectedly"),
                    () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
                }
            }
        }

        let snap = h.live.run.navigation_provenance.snapshot();
        let record = &snap[&nav];
        assert!(
            record.consent_acted(),
            "in-flight Click must record DeliveredInput before Outcome runs"
        );
        assert!(
            record.proves_visitor_choice(),
            "DeliveredInput + Refused must prove visitor choice"
        );
        assert_eq!(record.ordinary_entries, 1);
        assert_eq!(
            record.consent_extra_entries, 1,
            "Refused must claim ConsentExtra instead of racing and getting dropped"
        );

        h.finish().await;
    });
}

async fn start_loader_after_draining_answers(h: &mut Harness, loader: &str, context: i64) {
    h.played.send(&[frame_navigated(loader, WALL_URL)]).await;
    let create = loop {
        let cmd = h.next_command().await;
        if cmd["method"] == "Runtime.callFunctionOn" {
            h.played
                .send(&[replay::answer(
                    &cmd,
                    json!({ "result": { "type": "boolean", "value": true } }),
                )])
                .await;
            continue;
        }
        break cmd;
    };
    assert_eq!(create["method"], "Page.createIsolatedWorld");
    h.answer_bind_and_start(&create, context).await;
}

async fn drive_sheet_verdict(
    h: &mut Harness,
    loader: &str,
    events: &[Value],
    sheet_id: Option<&str>,
) {
    let clock = h.live.run.identity.clock();
    h.walls.detected_for(loader);
    let verdict_fut = h
        .walls
        .verdict_until(None, clock.now() + Duration::from_secs(10), clock);
    tokio::pin!(verdict_fut);
    h.played.send(events).await;
    loop {
        tokio::select! {
            biased;
            ended = &mut verdict_fut => {
                assert_eq!(ended, VerdictWait::Settled, "verdict must settle on {loader}");
                break;
            }
            command = h.played.command() => {
                match command["method"].as_str() {
                    Some("CSS.createStyleSheet") => {
                        let id = sheet_id.expect("unexpected CSS.createStyleSheet on no-op lifted sheet");
                        h.played
                            .send(&[replay::answer(&command, json!({ "styleSheetId": id }))])
                            .await;
                    }
                    Some("CSS.setStyleSheetText") => {
                        assert!(sheet_id.is_some(), "unexpected CSS.setStyleSheetText on no-op lifted sheet");
                        h.played.send(&[replay::answer(&command, json!({}))]).await;
                    }
                    Some("Runtime.callFunctionOn") => {
                        h.played
                            .send(&[replay::answer(
                                &command,
                                json!({ "result": { "type": "boolean", "value": true } }),
                            )])
                            .await;
                    }
                    other => panic!("unexpected CDP command on {loader}: {other:?} ({command})"),
                }
            }
            () = &mut h.engine => panic!("engine ended unexpectedly"),
            () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
        }
    }
}

/// Regression for spoofable `EffectiveFinalHide`:
/// 1. A `Message::Sheet` whose selector was lifted (`consent_lifted`) sends no
///    CDP write and grants zero `EffectiveFinalHide` witness.
/// 2. Non-hiding CSS (`sourcepoint-top-scroll-unlock` `overflow: auto`) written
///    over CDP grants zero `EffectiveFinalHide` witness.
/// 3. Clearing a final-hide sheet via `Message::Sheet { text: "" }` revokes
///    the `EffectiveFinalHide` witness cleanly before `Outcome`.
#[test]
fn noop_lifted_sheet_scroll_unlock_and_empty_clear_grant_zero_final_hide_witness() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.sheets.styled_main();

        start_loader_after_draining_answers(&mut h, "loader-lifted", 81).await;
        h.sheets
            .lift_runner(vec!["#notice".to_owned()])
            .await
            .expect("lift_runner succeeds");
        drive_sheet_verdict(
            &mut h,
            "loader-lifted",
            &[
                binding_called(
                    81,
                    &json!({ "kind": "sheet", "id": 1, "text": "#notice { display: none !important; }" }),
                ),
                binding_called(
                    81,
                    &json!({ "kind": "outcome", "url": WALL_URL, "action": "hidden", "rule": "lifted-rule" }),
                ),
                binding_called(81, &json!({ "kind": "settled" })),
            ],
            None,
        )
        .await;
        let nav_lifted =
            crate::navigation_provenance::NavigationKey::new(h.page_id.clone(), "loader-lifted");
        let snap1 = h.live.run.navigation_provenance.snapshot();
        assert!(!snap1[&nav_lifted].consent_acted());
        assert_eq!(snap1[&nav_lifted].consent_extra_entries, 0);
        assert_eq!(snap1[&nav_lifted].ordinary_entries, 1);

        start_loader_after_draining_answers(&mut h, "loader-scroll", 82).await;
        drive_sheet_verdict(
            &mut h,
            "loader-scroll",
            &[
                binding_called(
                    82,
                    &json!({
                        "kind": "sheet",
                        "id": 1,
                        "text": "html.sp-message-open body { overflow: auto !important; position: static !important; }",
                    }),
                ),
                binding_called(
                    82,
                    &json!({ "kind": "outcome", "url": WALL_URL, "action": "left", "rule": "sourcepoint-top" }),
                ),
                binding_called(82, &json!({ "kind": "settled" })),
            ],
            Some("s-scroll"),
        )
        .await;
        let nav_scroll =
            crate::navigation_provenance::NavigationKey::new(h.page_id.clone(), "loader-scroll");
        let snap2 = h.live.run.navigation_provenance.snapshot();
        assert!(!snap2[&nav_scroll].consent_acted());
        assert_eq!(snap2[&nav_scroll].consent_extra_entries, 0);

        start_loader_after_draining_answers(&mut h, "loader-cleared", 83).await;
        drive_sheet_verdict(
            &mut h,
            "loader-cleared",
            &[
                binding_called(
                    83,
                    &json!({ "kind": "sheet", "id": 1, "text": "#notice { display: none !important; }" }),
                ),
                binding_called(83, &json!({ "kind": "sheet", "id": 2, "text": "" })),
                binding_called(
                    83,
                    &json!({ "kind": "outcome", "url": WALL_URL, "action": "left", "rule": "cleared-rule" }),
                ),
                binding_called(83, &json!({ "kind": "settled" })),
            ],
            Some("s-clear"),
        )
        .await;
        let nav_cleared =
            crate::navigation_provenance::NavigationKey::new(h.page_id.clone(), "loader-cleared");
        let snap3 = h.live.run.navigation_provenance.snapshot();
        assert!(!snap3[&nav_cleared].consent_acted());
        assert_eq!(snap3[&nav_cleared].consent_extra_entries, 0);
        assert_eq!(snap3[&nav_cleared].ordinary_entries, 1);

        h.finish().await;
    });
}

/// Regression for Finding 1b: when an iframe click holds `Sheets::lift` while
/// the main frame sends `Message::Sheet` with final-hide CSS, `EffectiveFinalHide`
/// is NOT recorded while lifted; once the iframe click calls `Sheets::restore()`
/// and writes the main frame's hiding sheet over CDP, `EffectiveFinalHide` IS
/// recorded so `consent_acted() == true` matches the live browser stylesheet.
#[test]
fn lift_then_deferred_final_hide_then_restore_records_effective_final_hide_over_cdp() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.sheets.styled_main();

        // 1. Navigate main frame and a same-process subframe.
        h.played
            .send(&[frame_navigated("loader-lift", WALL_URL)])
            .await;
        let create_main = h.next_command().await;
        assert_eq!(create_main["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create_main, 91).await;

        let subframe_nav = replay::event(
            "Page.frameNavigated",
            json!({
                "frame": {
                    "id": "subframe-1",
                    "parentId": FRAME,
                    "loaderId": "sub-loader-1",
                    "url": "https://consent.test/iframe",
                    "domainAndRegistry": "consent.test",
                    "securityOrigin": "https://consent.test",
                    "mimeType": "text/html",
                    "secureContextType": "Secure",
                    "crossOriginIsolatedContextType": "NotIsolated",
                    "gatedAPIFeatures": [],
                },
                "type": "Navigation",
            }),
        );
        h.played.send(&[subframe_nav]).await;
        let create_sub = h.next_command().await;
        assert_eq!(create_sub["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create_sub, 92).await;

        let nav = crate::navigation_provenance::NavigationKey::new(
            h.page_id.clone(),
            "loader-lift",
        );

        // 2. Start a click in subframe-1; pause right after `sheets.lift()` (when
        //    `reach` / `pointer_move` starts) so the lift is actively held.
        h.played
            .send(&[binding_called(
                92,
                &json!({ "kind": "click", "id": 1, "handle": 1 }),
            )])
            .await;

        let mut sent_deferred_sheet = false;
        let mut pending_pointer_cmd: Option<Value> = None;
        let mut saw_deferred_sheet_answer = false;
        let mut disarmed = false;
        let mut saw_restored_css = false;
        let mut answered_click = false;
        while !(answered_click && saw_deferred_sheet_answer) {
            if sent_deferred_sheet
                && pending_pointer_cmd.is_some()
                && !h.sheets.runner_hidden().is_empty()
            {
                assert!(
                    !saw_restored_css,
                    "deferred main-frame sheet must not write CSS over CDP while lifted"
                );
                assert!(
                    !saw_deferred_sheet_answer,
                    "deferred main-frame sheet must not reply ANSWER(id=2) while lifted"
                );
                let lifted_snap = h.live.run.navigation_provenance.snapshot();
                assert!(
                    lifted_snap.get(&nav).is_none_or(|r| !r.consent_acted()),
                    "EffectiveFinalHide must NOT be recorded while sheet is lifted"
                );
                if let Some(pointer_cmd) = pending_pointer_cmd.take() {
                    h.played
                        .send(&[replay::answer(
                            &pointer_cmd,
                            json!({ "result": { "type": "string", "value": "over" } }),
                        )])
                        .await;
                }
            }
            let cmd = tokio::select! {
                biased;
                cmd = h.played.command() => cmd,
                () = tokio::task::yield_now(), if sent_deferred_sheet && pending_pointer_cmd.is_some() => continue,
                () = &mut h.engine => panic!("engine ended unexpectedly"),
                () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
            };
            match cmd["method"].as_str() {
                Some("Runtime.evaluate") => {
                    h.played
                        .send(&[replay::answer(
                            &cmd,
                            json!({ "result": { "type": "object", "objectId": "sub-handle-1" } }),
                        )])
                        .await;
                }
                Some("DOM.getFrameOwner") => {
                    h.played
                        .send(&[replay::answer(&cmd, json!({ "backendNodeId": 42 }))])
                        .await;
                }
                Some("DOM.scrollIntoViewIfNeeded" | "Input.dispatchMouseEvent") => {
                    h.played.send(&[replay::answer(&cmd, json!({}))]).await;
                }
                Some("DOM.getBoxModel") => {
                    h.played
                        .send(&[replay::answer(
                            &cmd,
                            json!({
                                "model": {
                                    "content": [10.0, 20.0, 110.0, 20.0, 110.0, 120.0, 10.0, 120.0],
                                    "padding": [10.0, 20.0, 110.0, 20.0, 110.0, 120.0, 10.0, 120.0],
                                    "border": [10.0, 20.0, 110.0, 20.0, 110.0, 120.0, 10.0, 120.0],
                                    "margin": [10.0, 20.0, 110.0, 20.0, 110.0, 120.0, 10.0, 120.0],
                                    "width": 100,
                                    "height": 100,
                                }
                            }),
                        )])
                        .await;
                }
                Some("Runtime.callFunctionOn") => {
                    let fn_decl = cmd["params"]["functionDeclaration"]
                        .as_str()
                        .unwrap_or_default();
                    if fn_decl.contains("this.check(") {
                        let value = if disarmed {
                            json!({ "result": { "type": "object", "value": { "state": "done" } } })
                        } else {
                            json!({ "result": { "type": "object", "value": { "state": "armed", "x": 20.0, "y": 30.0 } } })
                        };
                        h.played.send(&[replay::answer(&cmd, value)]).await;
                    } else if fn_decl.contains("function pointer(") {
                        // `sheets.lift()` has already run before `reach()` calls `pointer()`.
                        if sent_deferred_sheet {
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "string", "value": "over" } }),
                                )])
                                .await;
                        } else {
                            sent_deferred_sheet = true;
                            pending_pointer_cmd = Some(cmd);
                            h.played
                                .send(&[binding_called(
                                    91,
                                    &json!({
                                        "kind": "sheet",
                                        "id": 2,
                                        "text": "#notice { display: none !important; }",
                                    }),
                                )])
                                .await;
                        }
                    } else if fn_decl.contains("this.disarm()") {
                        // Report the click as intercepted so no `DeliveredInput`
                        // witness is recorded; the subsequent `sheets.restore()`
                        // must be the sole source of `EffectiveFinalHide`.
                        disarmed = true;
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({ "result": { "type": "object", "value": { "state": "intercepted", "observed": "overlay" } } }),
                            )])
                            .await;
                    } else if fn_decl.contains("function answer(") {
                        let answer_id = cmd["params"]["arguments"][0]["value"]["id"].as_u64();
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({ "result": { "type": "boolean", "value": true } }),
                            )])
                            .await;
                        if answer_id == Some(2) {
                            saw_deferred_sheet_answer = true;
                            assert!(
                                saw_restored_css,
                                "deferred main-frame sheet must reply ANSWER(id=2) only after restore() writes CSS"
                            );
                        } else if answer_id == Some(1) {
                            answered_click = true;
                        }
                    } else {
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({ "result": { "type": "boolean", "value": true } }),
                            )])
                            .await;
                    }
                }
                Some("CSS.createStyleSheet") => {
                    h.played
                        .send(&[replay::answer(
                            &cmd,
                            json!({ "styleSheetId": "s-restored" }),
                        )])
                        .await;
                }
                Some("CSS.setStyleSheetText") => {
                    if cmd["params"]["text"] == "#notice { display: none !important; }" {
                        saw_restored_css = true;
                    }
                    h.played.send(&[replay::answer(&cmd, json!({}))]).await;
                }
                other => panic!("unexpected CDP command during lift/restore test: {other:?} ({cmd})"),
            }
        }

        assert!(saw_deferred_sheet_answer, "deferred main-frame sheet must settle while lifted");
        assert!(saw_restored_css, "restore() must write deferred main-frame final-hide CSS over CDP");
        let snap = h.live.run.navigation_provenance.snapshot();
        let record = &snap[&nav];
        assert!(
            !record.witnesses.iter().any(|w| matches!(
                w,
                crate::navigation_provenance::RunnerInterventionWitness::DeliveredInput { .. }
            )),
            "intercepted click must not record DeliveredInput: {:?}",
            record.witnesses
        );
        assert!(
            record.witnesses.iter().any(|w| matches!(
                w,
                crate::navigation_provenance::RunnerInterventionWitness::EffectiveFinalHide { frame_id }
                if frame_id == FRAME
            )),
            "restore() writing deferred main-frame hiding sheet must record EffectiveFinalHide: {:?}",
            record.witnesses
        );
        assert!(record.consent_acted());

        h.finish().await;
    });
}

/// Regression for Finding 4: `recovery::detect` with `ConsentCheck::Off`
/// (used by `judge_unjudged_once` / `judge_waited` / `judge_after_pause`)
/// must NEVER defer `pending_ordinary` in `by_built_in` even while
/// `consent_walls().pending()` is true, because no `consent_verdict` consumer
/// will flush it.
#[test]
fn consent_check_off_does_not_defer_ordinary_while_wall_pending() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let h = Harness::start(&env).await;
        h.walls.detected_for("loader-off");
        assert!(h.walls.pending());

        let checking = Checking {
            declared: None,
            login: Arc::new(LoginState::default()),
        };
        let response = page_response("loader-off", WALL_URL);
        let judging = Judging {
            run: &h.live.run,
            session: &h.session_id,
            page_id: &h.page_id,
            driver: &h.driver,
            owner: &h.owner,
            blocks: &NoBlocks,
            checking: &checking,
            refetch_eligibility: RefetchEligibility {
                logged_in: false,
                identified: false,
                exit_kept: false,
            },
            requested: Some(WALL_URL),
            operation: Some("page.wait_for_url"),
        };
        let detected = recovery::detect(
            &judging,
            &response,
            DetectionPlan {
                markers: &[],
                consent: ConsentCheck::Off,
                read_encoding: false,
                loader: Some("loader-off"),
                pool_state: crate::recovery::PoolStateWatch::Off,
            },
        )
        .await
        .expect("ConsentCheck::Off detect succeeds without CDP");
        recovery::judge_with_read(&judging, &response, detected)
            .await
            .expect("judge_with_read succeeds");

        let nav = crate::navigation_provenance::NavigationKey::new(h.page_id.clone(), "loader-off");
        let snap = h.live.run.navigation_provenance.snapshot();
        assert_eq!(
            snap[&nav].ordinary_entries, 1,
            "ConsentCheck::Off must claim ordinary immediately instead of leaking pending_ordinary"
        );
        assert!(
            h.live
                .run
                .navigation_provenance
                .flush_deferred_ordinary(&nav)
                .is_none(),
            "no pending_ordinary may remain leaked after ConsentCheck::Off judgement"
        );

        h.finish().await;
    });
}

/// Regression for Bug 2: on a multi-frame navigation where `Ordinary` is
/// already claimed and the main frame emitted a witnessed `Action::Failed`
/// while running its heuristic fallback, a sibling/subframe `Message::Settled`
/// MUST NOT prematurely flush the main frame's `pending_failed_extra` into
/// `ConsentExtra` and starve the real `[Failed, Hidden]` fallback.
#[test]
fn subframe_settled_does_not_flush_main_frame_pending_failed_extra() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.sheets.styled_main();
        let run_id = h.live.run.identity.id().clone();

        // 1. Main frame + subframe on the same navigation `loader-mf`.
        start_main_frame(&mut h, "loader-mf", WALL_URL, 201).await;
        start_subframe(
            &mut h,
            "subframe-fast",
            "sub-loader-fast",
            "https://consent.test/sub",
            202,
        )
        .await;

        let nav = crate::navigation_provenance::NavigationKey::new(h.page_id.clone(), "loader-mf");
        assert!(
            h.live
                .run
                .navigation_provenance
                .claim_ordinary(&nav)
                .is_some()
        );
        h.live.run.navigation_provenance.record_witness(
            &nav,
            crate::navigation_provenance::RunnerInterventionWitness::DeliveredInput {
                frame_id: FRAME.to_owned(),
            },
        );
        h.played
            .send(&[binding_called(
                201,
                &json!({
                    "kind": "outcome",
                    "url": WALL_URL,
                    "action": "failed",
                    "rule": "Onetrust",
                    "verified": false,
                }),
            )])
            .await;

        // Fast/empty subframe settles while main frame is mid-fallback; probe
        // sheet on subframe-fast synchronizes until Settled is processed.
        h.played
            .send(&[
                binding_called(202, &json!({ "kind": "settled" })),
                binding_called(202, &json!({ "kind": "sheet", "id": 99, "text": "" })),
            ])
            .await;
        await_probe_sheet_answer(&mut h, 99).await;

        // Subframe Settled MUST NOT have consumed ConsentExtra!
        let mid_snap = h.live.run.navigation_provenance.snapshot();
        assert_eq!(
            mid_snap[&nav].consent_extra_entries, 0,
            "sibling subframe Settled must not steal main frame's pending_failed_extra"
        );

        // Now main frame finishes fallback with Hidden + Settled.
        settle_and_await_verdict(
            &mut h,
            "loader-mf",
            &[
                binding_called(
                    201,
                    &json!({
                        "kind": "outcome",
                        "url": WALL_URL,
                        "action": "hidden",
                        "rule": "heuristic",
                    }),
                ),
                binding_called(201, &json!({ "kind": "settled" })),
            ],
        )
        .await;

        let final_snap = h.live.run.navigation_provenance.snapshot();
        assert_eq!(final_snap[&nav].ordinary_entries, 1);
        assert_eq!(final_snap[&nav].consent_extra_entries, 1);
        assert_eq!(final_snap[&nav].outcomes.len(), 2);
        assert!(h.live.run.navigation_provenance.verify_q4().is_ok());

        h.finish().await;

        let entries = read_provenance_entries(&env, &run_id);
        let consent_entries: Vec<Value> = entries
            .into_iter()
            .filter(|entry| {
                entry["action"] == json!("consent") && entry["loader_id"] == json!("loader-mf")
            })
            .collect();
        assert_eq!(consent_entries.len(), 1, "{consent_entries:?}");
        assert_eq!(
            consent_entries[0]["answer"],
            json!("hidden"),
            "{consent_entries:?}"
        );
        assert_eq!(consent_entries[0]["slot"], json!("consent_extra"));
        assert_eq!(
            consent_entries[0]["outcomes"].as_array().map(Vec::len),
            Some(2),
            "ordered outcomes must retain [Failed, Hidden]: {consent_entries:?}"
        );
    });
}

/// Regression for Bug 1: when `Message::Sheet` returns `DeferredWhileLifted`
/// while another frame's `click()` holds `Sheets::lift`, `answer()` must NOT
/// reply `ANSWER(id=2, true)` prematurely before `restore()` writes the sheet
/// over CDP and records `EffectiveFinalHide`. Sending `Message::Outcome(Hidden)`
/// immediately upon receiving `ANSWER(id=2, true)` must record `Hidden` as a
/// witnessed `ConsentExtra` intervention (never dropping it when `Ordinary` was
/// already claimed, and never burning an unwitnessed `Ordinary` slot).
#[test]
fn deferred_sheet_while_lifted_witnesses_hidden_outcome_without_burning_ordinary() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.sheets.styled_main();
        let run_id = h.live.run.identity.id().clone();

        h.played
            .send(&[frame_navigated("loader-lift-hidden", WALL_URL)])
            .await;
        let create_main = h.next_command().await;
        assert_eq!(create_main["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create_main, 211).await;

        let subframe_nav = replay::event(
            "Page.frameNavigated",
            json!({
                "frame": {
                    "id": "subframe-lift",
                    "parentId": FRAME,
                    "loaderId": "sub-loader-lift",
                    "url": "https://consent.test/iframe",
                    "domainAndRegistry": "consent.test",
                    "securityOrigin": "https://consent.test",
                    "mimeType": "text/html",
                    "secureContextType": "Secure",
                    "crossOriginIsolatedContextType": "NotIsolated",
                    "gatedAPIFeatures": [],
                },
                "type": "Navigation",
            }),
        );
        h.played.send(&[subframe_nav]).await;
        let create_sub = h.next_command().await;
        assert_eq!(create_sub["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create_sub, 212).await;

        let nav = crate::navigation_provenance::NavigationKey::new(
            h.page_id.clone(),
            "loader-lift-hidden",
        );
        // Leave Ordinary deferred (not yet claimed): if Outcome(Hidden) ran
        // before restore() witnessed EffectiveFinalHide, it would burn Ordinary
        // with `witnessed_intervention: false` instead of claiming ConsentExtra.
        h.live.run.navigation_provenance.defer_ordinary(
            &nav,
            crate::navigation_provenance::DeferredOrdinary {
                session_id: h.session_id.0.clone(),
                url: WALL_URL.to_owned(),
                verdict: "passed",
            },
        );

        // Start a click in subframe-lift; hold `pointer()` right after `sheets.lift()`.
        h.played
            .send(&[binding_called(
                212,
                &json!({ "kind": "click", "id": 1, "handle": 1 }),
            )])
            .await;

        let mut sent_deferred_sheet = false;
        let mut pending_pointer_cmd: Option<Value> = None;
        let mut saw_restored_css = false;
        let mut saw_sheet_answer = false;
        let mut sent_hidden_outcome = false;
        let mut disarmed = false;
        let mut answered_click = false;

        while !(answered_click && saw_sheet_answer) {
            if sent_deferred_sheet
                && pending_pointer_cmd.is_some()
                && !h.sheets.runner_hidden().is_empty()
            {
                // `Documents::set` already processed the deferred main-frame
                // sheet while lifted. Verify no CSS write, no EffectiveFinalHide
                // witness, and no premature ANSWER(id=2) occurred while lifted,
                // then release `pointer()` so the click finishes and restores.
                assert!(
                    !saw_restored_css,
                    "deferred sheet must not write CSS while lifted"
                );
                assert!(
                    !saw_sheet_answer,
                    "ANSWER(id=2) must not be sent while sheet write is still deferred under lift"
                );
                let lifted_snap = h.live.run.navigation_provenance.snapshot();
                assert!(
                    !lifted_snap[&nav].consent_acted(),
                    "EffectiveFinalHide must NOT be recorded while sheet is lifted"
                );
                if let Some(pointer_cmd) = pending_pointer_cmd.take() {
                    h.played
                        .send(&[replay::answer(
                            &pointer_cmd,
                            json!({ "result": { "type": "string", "value": "over" } }),
                        )])
                        .await;
                }
            }

            let cmd = tokio::select! {
                biased;
                cmd = h.played.command() => cmd,
                () = tokio::task::yield_now(), if sent_deferred_sheet && pending_pointer_cmd.is_some() => continue,
                () = &mut h.engine => panic!("engine ended unexpectedly"),
                () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
            };

            match cmd["method"].as_str() {
                Some("Runtime.evaluate") => {
                    h.played
                        .send(&[replay::answer(
                            &cmd,
                            json!({ "result": { "type": "object", "objectId": "sub-handle-lift" } }),
                        )])
                        .await;
                }
                Some("DOM.getFrameOwner") => {
                    h.played
                        .send(&[replay::answer(&cmd, json!({ "backendNodeId": 42 }))])
                        .await;
                }
                Some("DOM.scrollIntoViewIfNeeded" | "Input.dispatchMouseEvent") => {
                    h.played.send(&[replay::answer(&cmd, json!({}))]).await;
                }
                Some("DOM.getBoxModel") => {
                    h.played
                        .send(&[replay::answer(
                            &cmd,
                            json!({
                                "model": {
                                    "content": [10.0, 20.0, 110.0, 20.0, 110.0, 120.0, 10.0, 120.0],
                                    "padding": [10.0, 20.0, 110.0, 20.0, 110.0, 120.0, 10.0, 120.0],
                                    "border": [10.0, 20.0, 110.0, 20.0, 110.0, 120.0, 10.0, 120.0],
                                    "margin": [10.0, 20.0, 110.0, 20.0, 110.0, 120.0, 10.0, 120.0],
                                    "width": 100,
                                    "height": 100,
                                }
                            }),
                        )])
                        .await;
                }
                Some("Runtime.callFunctionOn") => {
                    let fn_decl = cmd["params"]["functionDeclaration"]
                        .as_str()
                        .unwrap_or_default();
                    if fn_decl.contains("this.check(") {
                        let value = if disarmed {
                            json!({ "result": { "type": "object", "value": { "state": "done" } } })
                        } else {
                            json!({ "result": { "type": "object", "value": { "state": "armed", "x": 20.0, "y": 30.0 } } })
                        };
                        h.played.send(&[replay::answer(&cmd, value)]).await;
                    } else if fn_decl.contains("function pointer(") {
                        if sent_deferred_sheet {
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "string", "value": "over" } }),
                                )])
                                .await;
                        } else {
                            sent_deferred_sheet = true;
                            pending_pointer_cmd = Some(cmd);
                            h.played
                                .send(&[binding_called(
                                    211,
                                    &json!({
                                        "kind": "sheet",
                                        "id": 2,
                                        "text": "#notice { display: none !important; }",
                                    }),
                                )])
                                .await;
                        }
                    } else if fn_decl.contains("this.disarm()") {
                        // Intercepted click so no DeliveredInput is recorded;
                        // restore() is the sole source of EffectiveFinalHide.
                        disarmed = true;
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({ "result": { "type": "object", "value": { "state": "intercepted", "observed": "overlay" } } }),
                            )])
                            .await;
                    } else if fn_decl.contains("function answer(") {
                        let answer_id = cmd["params"]["arguments"][0]["value"]["id"].as_u64();
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({ "result": { "type": "boolean", "value": true } }),
                            )])
                            .await;
                        if answer_id == Some(2) {
                            saw_sheet_answer = true;
                            // Immediately emit Outcome(Hidden) right after ANSWER(id=2),
                            // matching runner.js:610-611.
                            sent_hidden_outcome = true;
                            h.played
                                .send(&[binding_called(
                                    211,
                                    &json!({
                                        "kind": "outcome",
                                        "url": WALL_URL,
                                        "action": "hidden",
                                        "rule": "heuristic",
                                    }),
                                )])
                                .await;
                            if let Some(pointer_cmd) = pending_pointer_cmd.take() {
                                h.played
                                    .send(&[replay::answer(
                                        &pointer_cmd,
                                        json!({ "result": { "type": "string", "value": "over" } }),
                                    )])
                                    .await;
                            }
                        } else if answer_id == Some(1) {
                            answered_click = true;
                        }
                    } else {
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({ "result": { "type": "boolean", "value": true } }),
                            )])
                            .await;
                    }
                }
                Some("CSS.createStyleSheet") => {
                    h.played
                        .send(&[replay::answer(
                            &cmd,
                            json!({ "styleSheetId": "s-lift-hidden" }),
                        )])
                        .await;
                }
                Some("CSS.setStyleSheetText") => {
                    if cmd["params"]["text"] == "#notice { display: none !important; }" {
                        saw_restored_css = true;
                    }
                    h.played.send(&[replay::answer(&cmd, json!({}))]).await;
                }
                other => panic!("unexpected CDP command: {other:?} ({cmd})"),
            }
        }

        assert!(saw_restored_css);
        assert!(sent_hidden_outcome);

        // Settle main frame so Outcome(Hidden) is guaranteed to have finished recording.
        h.walls.detected_for("loader-lift-hidden");
        let clock = h.live.run.identity.clock();
        {
            let verdict_fut = h.walls.verdict_until(None, clock.now() + Duration::from_secs(10), clock);
            tokio::pin!(verdict_fut);
            h.played
                .send(&[binding_called(211, &json!({ "kind": "settled" }))])
                .await;
            let ended = tokio::select! {
                biased;
                ended = &mut verdict_fut => ended,
                () = &mut h.engine => panic!("engine ended unexpectedly"),
                () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
            };
            assert_eq!(ended, VerdictWait::Settled);
        }

        let snap = h.live.run.navigation_provenance.snapshot();
        let record = &snap[&nav];
        assert!(record.consent_acted());
        assert_eq!(
            record.ordinary_entries, 0,
            "witnessed Hidden must NOT burn the deferred Ordinary slot"
        );
        assert_eq!(
            record.consent_extra_entries, 1,
            "witnessed Hidden must claim ConsentExtra after restore() writes CSS"
        );
        assert!(!record.proves_visitor_choice());
        assert!(
            h.live
                .run
                .navigation_provenance
                .flush_deferred_ordinary(&nav)
                .is_some(),
            "deferred Ordinary must remain intact for built-in detector verdict"
        );
        assert!(h.live.run.navigation_provenance.verify_q4().is_ok());

        h.finish().await;

        let entries = read_provenance_entries(&env, &run_id);
        let hidden_entries: Vec<Value> = entries
            .into_iter()
            .filter(|entry| {
                entry["action"] == json!("consent")
                    && entry["loader_id"] == json!("loader-lift-hidden")
            })
            .collect();
        assert_eq!(hidden_entries.len(), 1);
        assert_eq!(hidden_entries[0]["answer"], json!("hidden"));
        assert_eq!(hidden_entries[0]["slot"], json!("consent_extra"));
        assert_eq!(hidden_entries[0]["witnessed_intervention"], json!(true));
        assert_eq!(hidden_entries[0]["proves_visitor_choice"], json!(false));
    });
}

async fn start_main_frame(h: &mut Harness, loader: &str, url: &str, context: i64) {
    h.played.send(&[frame_navigated(loader, url)]).await;
    let create = h.next_command().await;
    assert_eq!(create["method"], "Page.createIsolatedWorld");
    h.answer_bind_and_start(&create, context).await;
}

async fn start_subframe(h: &mut Harness, frame_id: &str, loader: &str, url: &str, context: i64) {
    let nav = replay::event(
        "Page.frameNavigated",
        json!({
            "frame": {
                "id": frame_id,
                "parentId": FRAME,
                "loaderId": loader,
                "url": url,
                "domainAndRegistry": "consent.test",
                "securityOrigin": "https://consent.test",
                "mimeType": "text/html",
                "secureContextType": "Secure",
                "crossOriginIsolatedContextType": "NotIsolated",
                "gatedAPIFeatures": [],
            },
            "type": "Navigation",
        }),
    );
    h.played.send(&[nav]).await;
    let create = h.next_command().await;
    assert_eq!(create["method"], "Page.createIsolatedWorld");
    h.answer_bind_and_start(&create, context).await;
}

async fn await_probe_sheet_answer(h: &mut Harness, id: i64) {
    loop {
        let cmd = h.next_command().await;
        if cmd["method"] == "Runtime.callFunctionOn"
            && cmd["params"]["arguments"][0]["value"]["id"] == json!(id)
        {
            h.played
                .send(&[replay::answer(
                    &cmd,
                    json!({ "result": { "type": "boolean", "value": true } }),
                )])
                .await;
            break;
        }
        h.played.send(&[replay::answer(&cmd, json!({}))]).await;
    }
}

async fn settle_and_await_verdict(h: &mut Harness, loader: &str, events: &[Value]) {
    h.walls.detected_for(loader);
    let clock = h.live.run.identity.clock();
    let verdict_fut = h
        .walls
        .verdict_until(None, clock.now() + Duration::from_secs(10), clock);
    tokio::pin!(verdict_fut);
    h.played.send(events).await;
    let ended = tokio::select! {
        biased;
        ended = &mut verdict_fut => ended,
        () = &mut h.engine => panic!("engine ended unexpectedly"),
        () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
    };
    assert_eq!(ended, VerdictWait::Settled);
}

#[expect(
    clippy::disallowed_methods,
    reason = "test fixture reads provenance.jsonl after h.finish()"
)]
fn read_provenance_entries(env: &TestEnv, run_id: &goodfetch_protocol::run::RunId) -> Vec<Value> {
    let version = goodfetch_protocol::connection::ProductVersion::parse(env!("CARGO_PKG_VERSION"))
        .expect("invariant: package version parses");
    let prov_path = goodfetch_engine::home::Home::new(env.home().to_owned())
        .runs(&version)
        .join(run_id.as_str())
        .join(goodfetch_protocol::home::RUN_TRACE_PROVENANCE);
    let text = std::fs::read_to_string(&prov_path)
        .unwrap_or_else(|err| panic!("provenance.jsonl missing at {}: {err}", prov_path.display()));
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

/// Regression for Bug 3: a late `recheck()`/`restart()` pass after the first
/// `Message::Settled` flushes witnessed `Failed` into `ConsentExtra` when a
/// post-pass `Message::Settled` arrives (emitted by `runner.js` when
/// `pendingFailed` is unresolved).
#[test]
fn late_recheck_failed_flushes_on_second_settled() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.sheets.styled_main();
        let run_id = h.live.run.identity.id().clone();

        start_main_frame(&mut h, "loader-late-settle", WALL_URL, 221).await;
        let nav = crate::navigation_provenance::NavigationKey::new(
            h.page_id.clone(),
            "loader-late-settle",
        );
        assert!(
            h.live
                .run
                .navigation_provenance
                .claim_ordinary(&nav)
                .is_some()
        );

        settle_and_await_verdict(
            &mut h,
            "loader-late-settle",
            &[binding_called(221, &json!({ "kind": "settled" }))],
        )
        .await;

        h.live.run.navigation_provenance.record_witness(
            &nav,
            crate::navigation_provenance::RunnerInterventionWitness::DeliveredInput {
                frame_id: FRAME.to_owned(),
            },
        );
        h.played
            .send(&[
                binding_called(
                    221,
                    &json!({
                        "kind": "outcome",
                        "url": WALL_URL,
                        "action": "failed",
                        "rule": "Onetrust",
                        "verified": false,
                    }),
                ),
                binding_called(221, &json!({ "kind": "settled" })),
                binding_called(221, &json!({ "kind": "sheet", "id": 77, "text": "" })),
            ])
            .await;
        await_probe_sheet_answer(&mut h, 77).await;

        assert_eq!(
            h.live.run.navigation_provenance.snapshot()[&nav].consent_extra_entries,
            1
        );
        assert!(h.live.run.navigation_provenance.verify_q4().is_ok());

        h.finish().await;

        let entries = read_provenance_entries(&env, &run_id);
        let matches: Vec<&Value> = entries
            .iter()
            .filter(|entry| {
                entry["action"] == json!("consent")
                    && entry["loader_id"] == json!("loader-late-settle")
                    && entry["answer"] == json!("failed")
            })
            .collect();
        assert_eq!(matches.len(), 1, "{entries:?}");
        assert_eq!(matches[0]["slot"], json!("consent_extra"));
        assert_eq!(matches[0]["witnessed_intervention"], json!(true));
    });
}

/// Regression for Bug 3: navigating away to a new main-frame document before
/// `Settled` flushes any pending witnessed `Failed` outcome from the replaced
/// navigation into `ConsentExtra`.
#[test]
fn late_recheck_failed_flushes_on_next_navigation() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.sheets.styled_main();
        let run_id = h.live.run.identity.id().clone();

        start_main_frame(&mut h, "loader-late-nav-away", WALL_URL, 222).await;
        let nav = crate::navigation_provenance::NavigationKey::new(
            h.page_id.clone(),
            "loader-late-nav-away",
        );
        assert!(
            h.live
                .run
                .navigation_provenance
                .claim_ordinary(&nav)
                .is_some()
        );
        h.live.run.navigation_provenance.record_witness(
            &nav,
            crate::navigation_provenance::RunnerInterventionWitness::DeliveredInput {
                frame_id: FRAME.to_owned(),
            },
        );
        h.played
            .send(&[
                binding_called(
                    222,
                    &json!({
                        "kind": "outcome",
                        "url": WALL_URL,
                        "action": "failed",
                        "rule": "Cookiebot",
                        "verified": false,
                    }),
                ),
                frame_navigated("loader-next", WALL_URL),
            ])
            .await;
        let create = h.next_command().await;
        assert_eq!(create["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create, 223).await;

        assert_eq!(
            h.live.run.navigation_provenance.snapshot()[&nav].consent_extra_entries,
            1,
            "navigating main frame away must flush previous navigation's pending Failed"
        );
        assert!(h.live.run.navigation_provenance.verify_q4().is_ok());

        h.finish().await;

        let entries = read_provenance_entries(&env, &run_id);
        let matches: Vec<&Value> = entries
            .iter()
            .filter(|entry| {
                entry["action"] == json!("consent")
                    && entry["loader_id"] == json!("loader-late-nav-away")
                    && entry["answer"] == json!("failed")
            })
            .collect();
        assert_eq!(matches.len(), 1, "{entries:?}");
        assert_eq!(matches[0]["slot"], json!("consent_extra"));
        assert_eq!(matches[0]["witnessed_intervention"], json!(true));
    });
}

/// Regression for Bug 4: releasing a page to the Spare pool under
/// `SparePageMode::Live` (where `consent::listen` remains alive on the old
/// document) fences late `Message::Outcome` calls on the released navigation
/// so they can NEVER emit a 2nd `Ordinary` C4 entry for the pruned
/// `NavigationKey`, while reusing the page for a new `PageId` and navigation
/// still records cleanly.
#[test]
fn spare_live_release_fences_late_consent_outcome_from_second_ordinary() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.sheets.styled_main();
        let run_id = h.live.run.identity.id().clone();
        let old_page_id = h.page_id.clone();

        start_main_frame(&mut h, "loader-live-spare", WALL_URL, 231).await;
        let old_nav = crate::navigation_provenance::NavigationKey::new(
            old_page_id.clone(),
            "loader-live-spare",
        );
        assert!(h.live.run.navigation_provenance.claim_ordinary(&old_nav).is_some());

        // Release page into Spare pool (`SparePageMode::Live` keeps `consent::listen` running).
        h.owner.clear_for_release();
        let drained = h
            .live
            .run
            .navigation_provenance
            .drain_and_prune_page(&old_page_id);
        assert!(drained.is_empty());

        let stale_outcome = binding_called(
            231,
            &json!({
                "kind": "outcome",
                "url": WALL_URL,
                "action": "left",
                "rule": "heuristic",
            }),
        );
        // Late outcome arrives on the still-loaded old document while parked in Spare.
        h.played.send(std::slice::from_ref(&stale_outcome)).await;

        // Reuse Spare page for a fresh PageId (`page-reused-2`) and send one
        // more stale message from ctx 231 before navigating to `loader-reused-2`.
        let next_page_id = PageId("page-reused-2".to_owned());
        let _ = h.owner.activate_for_request(next_page_id.clone(), None);
        h.played
            .send(&[stale_outcome, frame_navigated("loader-reused-2", WALL_URL)])
            .await;
        let create2 = h.next_command().await;
        assert_eq!(create2["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create2, 232).await;

        settle_and_await_verdict(
            &mut h,
            "loader-reused-2",
            &[
                binding_called(
                    232,
                    &json!({
                        "kind": "outcome",
                        "url": WALL_URL,
                        "action": "left",
                        "rule": "heuristic",
                    }),
                ),
                binding_called(232, &json!({ "kind": "settled" })),
            ],
        )
        .await;

        let snap = h.live.run.navigation_provenance.snapshot();
        assert!(
            !snap.contains_key(&old_nav),
            "pruned old navigation must not be resurrected by late SparePageMode::Live outcomes"
        );
        let new_nav = crate::navigation_provenance::NavigationKey::new(
            next_page_id,
            "loader-reused-2",
        );
        assert_eq!(snap[&new_nav].ordinary_entries, 1);
        assert!(h.live.run.navigation_provenance.verify_q4().is_ok());

        h.finish().await;

        let entries = read_provenance_entries(&env, &run_id);
        assert!(
            entries
                .iter()
                .all(|entry| entry["loader_id"] != json!("loader-live-spare")),
            "late outcome after SparePageMode::Live release must emit zero Provenance entries: {entries:?}"
        );
        let fresh_entries: Vec<&Value> = entries
            .iter()
            .filter(|entry| {
                entry["action"] == json!("consent") && entry["loader_id"] == json!("loader-reused-2")
            })
            .collect();
        assert_eq!(fresh_entries.len(), 1);
        assert_eq!(fresh_entries[0]["slot"], json!("ordinary"));
    });
}

fn session_event(session_id: &str, method: &str, params: &Value) -> Value {
    json!({
        "method": method,
        "sessionId": session_id,
        "params": params,
    })
}

fn session_answer(command: &Value, result: &Value) -> Value {
    let mut answer = json!({
        "id": command["id"],
        "result": result,
    });
    if let Some(session_id) = command.get("sessionId") {
        answer["sessionId"] = session_id.clone();
    }
    answer
}

async fn attach_and_start_oopif(
    h: &mut Harness,
    child_session: &str,
    frame_id: &str,
    loader: &str,
    url: &str,
    context: i64,
) {
    let child = crate::page_children::Child {
        kind: crate::page_children::ChildKind::Frame,
        parent: crate::cdp::TargetSession(replay::SESSION.to_owned()),
        session: crate::cdp::TargetSession(child_session.to_owned()),
        target: frame_id.to_owned(),
        url: url.to_owned(),
        gone: tokio_util::sync::CancellationToken::new(),
    };
    {
        let attach_fut = (h.on_child)(&child);
        tokio::pin!(attach_fut);
        loop {
            tokio::select! {
                biased;
                ok = &mut attach_fut => {
                    assert!(ok);
                    break;
                }
                cmd = h.played.command() => {
                    let result = if cmd["method"] == "Page.addScriptToEvaluateOnNewDocument" {
                        json!({ "identifier": "child-1" })
                    } else {
                        json!({})
                    };
                    h.played.send(&[session_answer(&cmd, &result)]).await;
                }
                () = &mut h.engine => panic!("engine ended during OOPIF attach"),
                () = &mut h.connection => panic!("CDP connection ended during OOPIF attach"),
            }
        }
    }
    let nav = session_event(
        child_session,
        "Page.frameNavigated",
        &json!({
            "frame": {
                "id": frame_id,
                "loaderId": loader,
                "url": url,
                "domainAndRegistry": "consent.test",
                "securityOrigin": "https://consent.test",
                "mimeType": "text/html",
                "secureContextType": "Secure",
                "crossOriginIsolatedContextType": "NotIsolated",
                "gatedAPIFeatures": [],
            },
            "type": "Navigation",
        }),
    );
    h.played.send(&[nav]).await;
    let create = h.next_command().await;
    assert_eq!(create["method"], "Page.createIsolatedWorld");
    h.played
        .send(&[session_answer(
            &create,
            &json!({ "executionContextId": context }),
        )])
        .await;
    let bind = h.next_command().await;
    assert_eq!(bind["method"], "Runtime.addBinding");
    h.played.send(&[session_answer(&bind, &json!({}))]).await;
    let start_cmd = h.next_command().await;
    assert_eq!(start_cmd["method"], "Runtime.callFunctionOn");
    h.played
        .send(&[session_answer(
            &start_cmd,
            &json!({ "result": { "type": "string", "value": "started" } }),
        )])
        .await;
}

async fn send_oopif_failed_and_await_probe(
    h: &mut Harness,
    child_session: &str,
    context: i64,
    url: &str,
    probe_id: i64,
    extra_events: &[Value],
) {
    let mut events = extra_events.to_vec();
    events.push(session_event(
        child_session,
        "Runtime.bindingCalled",
        &json!({
            "name": BINDING,
            "payload": json!({
                "kind": "outcome",
                "url": url,
                "action": "failed",
                "rule": "Sourcepoint",
                "verified": false,
            }).to_string(),
            "executionContextId": context,
        }),
    ));
    events.push(session_event(
        child_session,
        "Runtime.bindingCalled",
        &json!({
            "name": BINDING,
            "payload": json!({ "kind": "sheet", "id": probe_id, "text": "" }).to_string(),
            "executionContextId": context,
        }),
    ));
    h.played.send(&events).await;
    loop {
        let cmd = h.next_command().await;
        let is_probe = cmd["method"] == "Runtime.callFunctionOn"
            && cmd["params"]["arguments"][0]["value"]["id"] == json!(probe_id);
        h.played
            .send(&[session_answer(
                &cmd,
                &json!({ "result": { "type": "boolean", "value": true } }),
            )])
            .await;
        if is_probe {
            break;
        }
    }
}

/// Regression for R4 Bug 2a: when an OOPIF records a witnessed `Failed`
/// (`pending_failed_extra[oopif_frame]`) and detaches via
/// `Target.detachedFromTarget` (`ConsentEvent::Detached`), `react` must flush
/// `pending_failed_extra` for all frames of that detached session BEFORE
/// `forget_session` so the entry is never orphaned and cannot block a sibling
/// frame's `Message::Settled` flush.
#[test]
fn oopif_detached_session_flushes_pending_failed_and_unblocks_sibling_settled() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.sheets.styled_main();
        let run_id = h.live.run.identity.id().clone();

        start_main_frame(&mut h, "loader-oopif-detach", WALL_URL, 241).await;
        let nav = crate::navigation_provenance::NavigationKey::new(
            h.page_id.clone(),
            "loader-oopif-detach",
        );
        assert!(h.live.run.navigation_provenance.claim_ordinary(&nav).is_some());

        attach_and_start_oopif(
            &mut h,
            "oopif-session-1",
            "oopif-frame-1",
            "loader-oopif-1",
            "https://cmp.consent.test/iframe",
            242,
        )
        .await;

        // Both main frame and OOPIF record witnessed Failed outcomes.
        h.live.run.navigation_provenance.record_witness(
            &nav,
            crate::navigation_provenance::RunnerInterventionWitness::DeliveredInput {
                frame_id: FRAME.to_owned(),
            },
        );
        h.live.run.navigation_provenance.record_witness(
            &nav,
            crate::navigation_provenance::RunnerInterventionWitness::DeliveredInput {
                frame_id: "oopif-frame-1".to_owned(),
            },
        );
        let main_failed = binding_called(
            241,
            &json!({
                "kind": "outcome",
                "url": WALL_URL,
                "action": "failed",
                "rule": "Onetrust",
                "verified": false,
            }),
        );
        send_oopif_failed_and_await_probe(
            &mut h,
            "oopif-session-1",
            242,
            "https://cmp.consent.test/iframe",
            81,
            &[main_failed],
        )
        .await;

        // OOPIF detaches (`Target.detachedFromTarget`, then `Page.frameDetached`
        // on main session), then main frame settles.
        settle_and_await_verdict(
            &mut h,
            "loader-oopif-detach",
            &[
                replay::event(
                    "Target.detachedFromTarget",
                    json!({ "sessionId": "oopif-session-1" }),
                ),
                replay::event(
                    "Page.frameDetached",
                    json!({ "frameId": "oopif-frame-1", "reason": "remove" }),
                ),
                binding_called(241, &json!({ "kind": "settled" })),
            ],
        )
        .await;

        assert_eq!(
            h.live.run.navigation_provenance.snapshot()[&nav].consent_extra_entries,
            1,
            "detaching OOPIF must flush its pending_failed_extra so sibling main frame Settled emits ConsentExtra"
        );
        assert!(h.live.run.navigation_provenance.verify_q4().is_ok());

        h.finish().await;

        let entries = read_provenance_entries(&env, &run_id);
        let matches: Vec<&Value> = entries
            .iter()
            .filter(|entry| {
                entry["action"] == json!("consent")
                    && entry["loader_id"] == json!("loader-oopif-detach")
                    && entry["answer"] == json!("failed")
            })
            .collect();
        assert_eq!(matches.len(), 1, "{entries:?}");
        assert_eq!(matches[0]["slot"], json!("consent_extra"));
    });
}

/// Regression for R4 Bug 2b: when `Page.frameDetached` arrives on the main
/// session for an OOPIF BEFORE `Target.detachedFromTarget`, `react` must still
/// locate and flush `pending_failed_extra[oopif_frame]` so it is not orphaned.
#[test]
fn oopif_frame_detached_before_target_detached_flushes_pending_failed() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.sheets.styled_main();
        let run_id = h.live.run.identity.id().clone();

        start_main_frame(&mut h, "loader-oopif-frame-first", WALL_URL, 251).await;
        let nav = crate::navigation_provenance::NavigationKey::new(
            h.page_id.clone(),
            "loader-oopif-frame-first",
        );
        assert!(
            h.live
                .run
                .navigation_provenance
                .claim_ordinary(&nav)
                .is_some()
        );

        settle_and_await_verdict(
            &mut h,
            "loader-oopif-frame-first",
            &[binding_called(251, &json!({ "kind": "settled" }))],
        )
        .await;

        attach_and_start_oopif(
            &mut h,
            "oopif-session-2",
            "oopif-frame-2",
            "loader-oopif-2",
            "https://cmp.consent.test/iframe2",
            252,
        )
        .await;

        h.live.run.navigation_provenance.record_witness(
            &nav,
            crate::navigation_provenance::RunnerInterventionWitness::DeliveredInput {
                frame_id: "oopif-frame-2".to_owned(),
            },
        );
        send_oopif_failed_and_await_probe(
            &mut h,
            "oopif-session-2",
            252,
            "https://cmp.consent.test/iframe2",
            82,
            &[],
        )
        .await;

        // Send ONLY `Page.frameDetached` on main session BEFORE `Target.detachedFromTarget`.
        h.played
            .send(&[
                replay::event(
                    "Page.frameDetached",
                    json!({ "frameId": "oopif-frame-2", "reason": "remove" }),
                ),
                binding_called(251, &json!({ "kind": "sheet", "id": 83, "text": "" })),
            ])
            .await;
        await_probe_sheet_answer(&mut h, 83).await;

        assert_eq!(
            h.live.run.navigation_provenance.snapshot()[&nav].consent_extra_entries,
            1,
            "FrameDetached on main session for OOPIF must flush pending_failed_extra immediately"
        );
        assert!(h.live.run.navigation_provenance.verify_q4().is_ok());

        // Subsequent Target.detachedFromTarget must be an idempotent no-op.
        h.played
            .send(&[
                replay::event(
                    "Target.detachedFromTarget",
                    json!({ "sessionId": "oopif-session-2" }),
                ),
                binding_called(251, &json!({ "kind": "sheet", "id": 84, "text": "" })),
            ])
            .await;
        await_probe_sheet_answer(&mut h, 84).await;
        assert_eq!(
            h.live.run.navigation_provenance.snapshot()[&nav].consent_extra_entries,
            1
        );

        h.finish().await;

        let entries = read_provenance_entries(&env, &run_id);
        let matches: Vec<&Value> = entries
            .iter()
            .filter(|entry| {
                entry["action"] == json!("consent")
                    && entry["loader_id"] == json!("loader-oopif-frame-first")
                    && entry["answer"] == json!("failed")
            })
            .collect();
        assert_eq!(matches.len(), 1, "{entries:?}");
        assert_eq!(matches[0]["slot"], json!("consent_extra"));
    });
}

/// Regression for R4 Bug 2c: navigating a child frame (`!is_main`) to a new
/// document flushes the replaced document's `pending_failed_extra[frame]`
/// instead of stranding it.
#[test]
fn child_frame_navigation_flushes_replaced_document_pending_failed() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.sheets.styled_main();
        let run_id = h.live.run.identity.id().clone();

        start_main_frame(&mut h, "loader-child-nav", WALL_URL, 261).await;
        let nav =
            crate::navigation_provenance::NavigationKey::new(h.page_id.clone(), "loader-child-nav");
        assert!(
            h.live
                .run
                .navigation_provenance
                .claim_ordinary(&nav)
                .is_some()
        );

        settle_and_await_verdict(
            &mut h,
            "loader-child-nav",
            &[binding_called(261, &json!({ "kind": "settled" }))],
        )
        .await;

        start_subframe(
            &mut h,
            "child-nav-frame",
            "loader-sub-1",
            "https://consent.test/sub-1",
            262,
        )
        .await;

        h.live.run.navigation_provenance.record_witness(
            &nav,
            crate::navigation_provenance::RunnerInterventionWitness::DeliveredInput {
                frame_id: "child-nav-frame".to_owned(),
            },
        );
        h.played
            .send(&[binding_called(
                262,
                &json!({
                    "kind": "outcome",
                    "url": "https://consent.test/sub-1",
                    "action": "failed",
                    "rule": "Cookiebot",
                    "verified": false,
                }),
            )])
            .await;

        // Navigate the child frame to a new document without settling `loader-sub-1`.
        start_subframe(
            &mut h,
            "child-nav-frame",
            "loader-sub-2",
            "https://consent.test/sub-2",
            263,
        )
        .await;

        assert_eq!(
            h.live.run.navigation_provenance.snapshot()[&nav].consent_extra_entries,
            1,
            "child-frame navigation must flush replaced document's pending_failed_extra"
        );
        assert!(h.live.run.navigation_provenance.verify_q4().is_ok());

        h.finish().await;

        let entries = read_provenance_entries(&env, &run_id);
        let matches: Vec<&Value> = entries
            .iter()
            .filter(|entry| {
                entry["action"] == json!("consent")
                    && entry["loader_id"] == json!("loader-child-nav")
                    && entry["answer"] == json!("failed")
            })
            .collect();
        assert_eq!(matches.len(), 1, "{entries:?}");
        assert_eq!(matches[0]["slot"], json!("consent_extra"));
    });
}

/// Sends an in-flight `Message::Eval` followed by `Message::Outcome(Failed)` on
/// `child_session`, holds the spawned `Runtime.evaluate` command so
/// `oopif_session`'s `listen` task passes `frames.frame_of` and parks inside
/// `drain_in_flight`, and returns the held CDP command for later release.
async fn park_oopif_failed_in_flight(
    h: &mut Harness,
    child_session: &str,
    context: i64,
    url: &str,
    eval_id: u64,
) -> Value {
    h.played
        .send(&[
            session_event(
                child_session,
                "Runtime.bindingCalled",
                &json!({
                    "name": BINDING,
                    "payload": json!({
                        "kind": "eval",
                        "id": eval_id,
                        "snippet": "EVAL_ONETRUST_1",
                        "code": "true",
                    })
                    .to_string(),
                    "executionContextId": context,
                }),
            ),
            session_event(
                child_session,
                "Runtime.bindingCalled",
                &json!({
                    "name": BINDING,
                    "payload": json!({
                        "kind": "outcome",
                        "url": url,
                        "action": "failed",
                        "rule": "Sourcepoint",
                        "verified": false,
                    })
                    .to_string(),
                    "executionContextId": context,
                }),
            ),
        ])
        .await;
    let eval_cmd = h.next_command().await;
    assert_eq!(eval_cmd["method"], "Runtime.evaluate");
    assert_eq!(eval_cmd["sessionId"], child_session);
    // Let the current-thread runtime poll `child_session`'s `listen` loop past
    // `frames.frame_of` into `drain_in_flight` before the caller detaches it.
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    eval_cmd
}

/// Drives the test harness's `connection` and `engine` futures while yielding
/// until `condition` becomes `true`, failing if it never holds within 128 polls.
async fn pump_until(h: &mut Harness, mut condition: impl FnMut(&Harness) -> bool, what: &str) {
    for _ in 0..128 {
        if condition(h) {
            return;
        }
        tokio::select! {
            biased;
            () = &mut h.engine => panic!("engine ended unexpectedly while waiting for {what}"),
            () = &mut h.connection => panic!("CDP connection ended unexpectedly while waiting for {what}"),
            () = tokio::task::yield_now() => {}
        }
    }
    assert!(condition(h), "timed out waiting for {what}");
}

/// Releases the held `Runtime.evaluate` command from `park_oopif_failed_in_flight`,
/// answers the resulting `ANSWER` callback, and pumps until `outcomes` reaches
/// `expected_outcomes` (proving `recorded()` actually ran after detach).
async fn release_parked_oopif_eval(
    h: &mut Harness,
    eval_cmd: &Value,
    nav: &crate::navigation_provenance::NavigationKey,
    expected_outcomes: usize,
) {
    h.played
        .send(&[session_answer(
            eval_cmd,
            &json!({ "result": { "type": "undefined" } }),
        )])
        .await;
    let answer_cmd = h.next_command().await;
    assert_eq!(answer_cmd["method"], "Runtime.callFunctionOn");
    h.played
        .send(&[session_answer(
            &answer_cmd,
            &json!({ "result": { "type": "boolean", "value": true } }),
        )])
        .await;
    pump_until(
        h,
        |h| {
            h.live.run.navigation_provenance.snapshot()[nav]
                .outcomes
                .len()
                >= expected_outcomes
        },
        "OOPIF in-flight Failed to reach recorded() after detach",
    )
    .await;
}

fn assert_single_failed_consent_extra(
    env: &TestEnv,
    run_id: &goodfetch_protocol::run::RunId,
    loader_id: &str,
    expected_outcomes: Option<usize>,
) {
    let entries = read_provenance_entries(env, run_id);
    let matches: Vec<&Value> = entries
        .iter()
        .filter(|entry| {
            entry["action"] == json!("consent")
                && entry["loader_id"] == json!(loader_id)
                && entry["answer"] == json!("failed")
        })
        .collect();
    assert_eq!(matches.len(), 1, "{entries:?}");
    assert_eq!(matches[0]["slot"], json!("consent_extra"));
    if let Some(count) = expected_outcomes {
        assert_eq!(
            matches[0]["outcomes"].as_array().map(Vec::len),
            Some(count),
            "ordered outcomes must match: {matches:?}"
        );
    }
}

/// Sends an in-flight `Message::Click` followed by `Message::Outcome(Failed)`
/// on `child_session`, answers `guard::check_element` so `click()` advances to
/// `DOM.getFrameOwner` on the parent (main) session, and returns that held
/// main-session command. Because `DOM.getFrameOwner` runs on the main session,
/// `Target.detachedFromTarget(child_session)` cannot abort it, keeping
/// `child_session` deterministically parked in `drain_in_flight` until after
/// `react_detached` finishes.
async fn park_oopif_failed_behind_parent_owner_lookup(
    h: &mut Harness,
    child_session: &str,
    context: i64,
    url: &str,
    click_id: u64,
) -> Value {
    h.played
        .send(&[
            session_event(
                child_session,
                "Runtime.bindingCalled",
                &json!({
                    "name": BINDING,
                    "payload": json!({ "kind": "click", "id": click_id, "handle": 1 }).to_string(),
                    "executionContextId": context,
                }),
            ),
            session_event(
                child_session,
                "Runtime.bindingCalled",
                &json!({
                    "name": BINDING,
                    "payload": json!({
                        "kind": "outcome",
                        "url": url,
                        "action": "failed",
                        "rule": "Sourcepoint",
                        "verified": false,
                    })
                    .to_string(),
                    "executionContextId": context,
                }),
            ),
        ])
        .await;
    let eval_cmd = h.next_command().await;
    assert_eq!(eval_cmd["method"], "Runtime.evaluate");
    h.played
        .send(&[session_answer(
            &eval_cmd,
            &json!({ "result": { "type": "object", "objectId": "oopif-click-handle" } }),
        )])
        .await;
    let check_cmd = h.next_command().await;
    assert_eq!(check_cmd["method"], "Runtime.callFunctionOn");
    h.played
        .send(&[session_answer(
            &check_cmd,
            &json!({ "result": { "type": "object", "value": { "state": "armed", "x": 10.0, "y": 10.0 } } }),
        )])
        .await;
    let owner_cmd = h.next_command().await;
    assert_eq!(owner_cmd["method"], "DOM.getFrameOwner");
    // Let the current-thread runtime poll `child_session`'s `listen` loop past
    // `frames.frame_of` into `drain_in_flight` before the caller detaches it.
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    owner_cmd
}

fn record_delivered_input(
    h: &Harness,
    nav: &crate::navigation_provenance::NavigationKey,
    frame_id: &str,
) {
    h.live.run.navigation_provenance.record_witness(
        nav,
        crate::navigation_provenance::RunnerInterventionWitness::DeliveredInput {
            frame_id: frame_id.to_owned(),
        },
    );
}

/// Regression for R5 OOPIF detach vs in-flight `Failed` race: when `main_session`
/// processes `Target.detachedFromTarget` and `Page.frameDetached` while
/// `oopif_session` is parked in `drain_in_flight` (after `frames.frame_of` and
/// before `recorded()`), `recorded()` must see the frame is no longer tracked
/// and flush `pending_failed_extra[oopif_frame]` immediately so no zombie entry
/// starves the still-live main frame's `Message::Settled`.
#[test]
fn oopif_in_flight_failed_after_target_detached_does_not_starve_main_settled() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.sheets.styled_main();
        let run_id = h.live.run.identity.id().clone();
        start_main_frame(&mut h, "loader-oopif-r5-race", WALL_URL, 271).await;
        let nav = crate::navigation_provenance::NavigationKey::new(
            h.page_id.clone(),
            "loader-oopif-r5-race",
        );
        assert!(h.live.run.navigation_provenance.claim_ordinary(&nav).is_some());
        attach_and_start_oopif(
            &mut h,
            "oopif-session-r5",
            "oopif-frame-r5",
            "loader-oopif-r5",
            "https://cmp.consent.test/iframe-r5",
            272,
        )
        .await;

        record_delivered_input(&h, &nav, FRAME);
        record_delivered_input(&h, &nav, "oopif-frame-r5");
        h.played
            .send(&[
                binding_called(
                    271,
                    &json!({
                        "kind": "outcome",
                        "url": WALL_URL,
                        "action": "failed",
                        "rule": "Onetrust",
                        "verified": false,
                    }),
                ),
                binding_called(271, &json!({ "kind": "sheet", "id": 91, "text": "" })),
            ])
            .await;
        await_probe_sheet_answer(&mut h, 91).await;

        let held_owner = park_oopif_failed_behind_parent_owner_lookup(
            &mut h,
            "oopif-session-r5",
            272,
            "https://cmp.consent.test/iframe-r5",
            92,
        )
        .await;

        // Main session detaches the OOPIF while its Outcome(Failed) is parked.
        h.played
            .send(&[
                replay::event(
                    "Target.detachedFromTarget",
                    json!({ "sessionId": "oopif-session-r5" }),
                ),
                replay::event(
                    "Page.frameDetached",
                    json!({ "frameId": "oopif-frame-r5", "reason": "remove" }),
                ),
                binding_called(271, &json!({ "kind": "sheet", "id": 93, "text": "" })),
            ])
            .await;
        await_probe_sheet_answer(&mut h, 93).await;
        assert_eq!(
            h.live.run.navigation_provenance.snapshot()[&nav].outcomes.len(),
            1,
            "OOPIF Failed must still be parked until held owner lookup finishes"
        );

        // Fail the held `DOM.getFrameOwner` (frame gone), dropping InFlightGuard
        // and resuming OOPIF's parked Failed AFTER detach completed on main_session.
        h.played
            .send(&[json!({
                "id": held_owner["id"],
                "sessionId": held_owner["sessionId"],
                "error": { "code": -32000, "message": "Frame detached" },
            })])
            .await;
        pump_until(
            &mut h,
            |h| h.live.run.navigation_provenance.snapshot()[&nav].outcomes.len() >= 2,
            "OOPIF in-flight Failed to reach recorded() after detach",
        )
        .await;

        settle_and_await_verdict(
            &mut h,
            "loader-oopif-r5-race",
            &[binding_called(271, &json!({ "kind": "settled" }))],
        )
        .await;
        assert_eq!(
            h.live.run.navigation_provenance.snapshot()[&nav].consent_extra_entries,
            1,
            "in-flight OOPIF Failed after detach must not leave a zombie entry that starves main frame Settled"
        );
        assert!(h.live.run.navigation_provenance.verify_q4().is_ok());

        h.finish().await;
        assert_single_failed_consent_extra(&env, &run_id, "loader-oopif-r5-race", Some(2));
    });
}

/// Regression for R5 OOPIF `Page.frameDetached(reason: "remove")` vs in-flight
/// `Failed` race: when the main frame already settled and `main_session`
/// processes `Page.frameDetached(reason: "remove")` for an OOPIF BEFORE
/// `Target.detachedFromTarget` while `oopif_session` is parked in
/// `drain_in_flight`, resuming `recorded()` must flush the OOPIF's witnessed
/// `Failed` into `ConsentExtra` immediately rather than stranding it.
#[test]
fn oopif_in_flight_failed_after_frame_detached_remove_flushes_immediately() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.sheets.styled_main();
        let run_id = h.live.run.identity.id().clone();

        start_main_frame(&mut h, "loader-oopif-r5-remove", WALL_URL, 281).await;
        let nav = crate::navigation_provenance::NavigationKey::new(
            h.page_id.clone(),
            "loader-oopif-r5-remove",
        );
        assert!(
            h.live
                .run
                .navigation_provenance
                .claim_ordinary(&nav)
                .is_some()
        );
        settle_and_await_verdict(
            &mut h,
            "loader-oopif-r5-remove",
            &[binding_called(281, &json!({ "kind": "settled" }))],
        )
        .await;

        attach_and_start_oopif(
            &mut h,
            "oopif-session-r5-2",
            "oopif-frame-r5-2",
            "loader-oopif-r5-2",
            "https://cmp.consent.test/iframe-r5-2",
            282,
        )
        .await;

        h.live.run.navigation_provenance.record_witness(
            &nav,
            crate::navigation_provenance::RunnerInterventionWitness::DeliveredInput {
                frame_id: "oopif-frame-r5-2".to_owned(),
            },
        );
        let held_eval = park_oopif_failed_in_flight(
            &mut h,
            "oopif-session-r5-2",
            282,
            "https://cmp.consent.test/iframe-r5-2",
            94,
        )
        .await;

        // Send ONLY `Page.frameDetached(reason: "remove")` on main_session before
        // `Target.detachedFromTarget` while OOPIF is parked in `drain_in_flight`.
        h.played
            .send(&[
                replay::event(
                    "Page.frameDetached",
                    json!({ "frameId": "oopif-frame-r5-2", "reason": "remove" }),
                ),
                binding_called(281, &json!({ "kind": "sheet", "id": 95, "text": "" })),
            ])
            .await;
        await_probe_sheet_answer(&mut h, 95).await;

        release_parked_oopif_eval(&mut h, &held_eval, &nav, 1).await;
        // Let `emit_flushed_failed` run to completion on the current-thread runtime.
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }

        assert_eq!(
            h.live.run.navigation_provenance.snapshot()[&nav].consent_extra_entries,
            1,
            "in-flight OOPIF Failed after FrameDetached(remove) must flush immediately instead of stranding"
        );
        assert!(h.live.run.navigation_provenance.verify_q4().is_ok());

        // Subsequent Target.detachedFromTarget must remain an idempotent no-op.
        h.played
            .send(&[
                replay::event(
                    "Target.detachedFromTarget",
                    json!({ "sessionId": "oopif-session-r5-2" }),
                ),
                binding_called(281, &json!({ "kind": "sheet", "id": 96, "text": "" })),
            ])
            .await;
        await_probe_sheet_answer(&mut h, 96).await;
        assert_eq!(
            h.live.run.navigation_provenance.snapshot()[&nav].consent_extra_entries,
            1
        );

        h.finish().await;
        assert_single_failed_consent_extra(&env, &run_id, "loader-oopif-r5-remove", None);
    });
}

/// End-to-end CDP proof for #4924: `Message::Detected` marks both `Walls` and
/// `Sheets`, so the 5 s cosmetic fallback (`release_fallback_in_page`) leaves
/// live hiding held even after a duplicate `Message::Detected`, while a
/// shorter deadline returns `VerdictWait::TimedOut` without losing the pending
/// check and `Message::Outcome(Wall)` + `Message::Settled` at 8 s both
/// releases live hiding and surfaces the Wall once on the same loader.
#[test]
fn detected_binding_blocks_cosmetic_fallback_and_preserves_late_wall_after_timeout() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.sheets.styled_main();
        h.played
            .send(&[frame_navigated("loader-4924", WALL_URL)])
            .await;
        let create = h.next_command().await;
        assert_eq!(create["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create, 290).await;

        // Queue a live-hiding rule; it must remain held until first pass settles.
        h.sheets
            .set_in_page(
                &FRAME.to_owned(),
                Part::Hiding,
                ".consent-banner { display: none; }".to_owned(),
                None,
            )
            .await
            .expect("held hiding rule queues cleanly");

        // Runner reports detection twice (duplicate notification). Poll engine
        // and CDP connection futures so `consent::listen` processes both events.
        h.played
            .send(&[
                binding_called(290, &json!({ "kind": "detected" })),
                binding_called(290, &json!({ "kind": "detected" })),
            ])
            .await;
        for _ in 0..32 {
            tokio::select! {
                biased;
                () = &mut h.engine => panic!("engine ended unexpectedly"),
                () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
                () = tokio::task::yield_now() => {}
            }
            if h.walls.pending() {
                break;
            }
        }
        assert!(h.walls.pending());
        // Let the second (duplicate) `detected` binding drain as well.
        h.assert_no_command().await;
        assert!(h.walls.pending());

        // 5 s cosmetic fallback fires while prompt is still pending: MUST NOT write CSS.
        h.sheets
            .release_fallback_in_page(&FRAME.to_owned(), "loader-4924")
            .await
            .expect("fallback check completes");
        h.assert_no_command().await;

        // Shorter 4 s deadline times out without clearing pending or inventing a Wall.
        let clock = h.live.run.identity.clock();
        let start = clock.now();
        let short = h
            .walls
            .verdict_until(None, start + Duration::from_secs(4), clock)
            .await;
        assert_eq!(short, VerdictWait::TimedOut);
        assert_eq!(clock.now() - start, Duration::from_secs(4));
        assert!(h.walls.pending());
        assert_eq!(h.walls.take(), None);

        // Late Wall + Settled arrives at 8 s: releases held live hiding and settles verdict.
        let mut saw_hiding_write = false;
        {
            let verdict_fut = h
                .walls
                .verdict_until(None, clock.now() + Duration::from_secs(10), clock);
            tokio::pin!(verdict_fut);
            h.played
                .send(&[
                    binding_called(290, &wall_outcome(WALL_URL)),
                    binding_called(290, &json!({ "kind": "settled" })),
                ])
                .await;

            loop {
                tokio::select! {
                    biased;
                    ended = &mut verdict_fut => {
                        assert_eq!(ended, VerdictWait::Settled);
                        break;
                    }
                    cmd = h.played.command() => {
                        match cmd["method"].as_str() {
                            Some("CSS.createStyleSheet") => {
                                h.played
                                    .send(&[replay::answer(&cmd, json!({ "styleSheetId": "s-4924" }))])
                                    .await;
                            }
                            Some("CSS.setStyleSheetText") => {
                                assert_eq!(cmd["params"]["text"], ".consent-banner { display: none; }");
                                saw_hiding_write = true;
                                h.played.send(&[replay::answer(&cmd, json!({}))]).await;
                            }
                            other => panic!("unexpected CDP command: {other:?} ({cmd})"),
                        }
                    }
                    () = &mut h.engine => panic!("engine ended unexpectedly"),
                    () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
                }
            }
        }
        if !saw_hiding_write {
            let create_sheet = h.next_command().await;
            assert_eq!(create_sheet["method"], "CSS.createStyleSheet");
            h.played
                .send(&[replay::answer(
                    &create_sheet,
                    json!({ "styleSheetId": "s-4924" }),
                )])
                .await;
            let set_sheet = h.next_command().await;
            assert_eq!(set_sheet["method"], "CSS.setStyleSheetText");
            assert_eq!(
                set_sheet["params"]["text"],
                ".consent-banner { display: none; }"
            );
            h.played
                .send(&[replay::answer(&set_sheet, json!({}))])
                .await;
            saw_hiding_write = true;
        }
        assert!(saw_hiding_write, "settlement must release held live hiding");
        assert_eq!(
            h.walls.take(),
            Some(Wall {
                loader: "loader-4924".to_owned(),
                rule: "consent-wall-covers",
            })
        );
        assert_eq!(h.walls.take(), None, "late wall must surface only once");

        h.finish().await;
    });
}

/// When both `wall.domains` and `consent.domains` cover a domain, the engine
/// tries authorized reading first: when served content is not withheld, it
/// hides the overlay via `Sheets` (keeping extraction exclusion), lifts scroll
/// locks via `UNLOCK_WALL`, tags the cache, records `wall_allowance`
/// Provenance + one `WALL_ALLOWANCE_USED` Audit per `(run, domain)`, replies
/// `"read"` without accepting or blocking, and skips duplicate Audit on a
/// second page of the same domain (#4925, ADRs 0048 & 0052).
#[test]
fn wall_allowance_reads_served_content_before_consent_domains_accept() {
    let env = TestEnv::new();
    env.user_configuration(
        "[settings.wall]\ndomains = [\"consent.test\"]\n\
         [settings.consent]\ndomains = [\"consent.test\"]\n",
    );
    let settings = json!({ "consent": { "handling": "answer" } })
        .as_object()
        .cloned()
        .unwrap();
    runtime().block_on(async {
        let mut h = Harness::start_with_settings(&env, settings).await;
        h.sheets.styled_main();
        let run_id = h.live.run.identity.id().clone();
        start_main_frame(&mut h, "loader-read-1", WALL_URL, 310).await;

        h.played
            .send(&[
                binding_called(310, &json!({ "kind": "detected" })),
                binding_called(
                    310,
                    &json!({ "kind": "wall", "id": 1, "reason": "covers", "selector": "#cmp-wall" }),
                ),
            ])
            .await;

        // 1. Engine reads top-doc URL, then served content (220 words, not withheld).
        let url_cmd = h.next_command().await;
        assert_eq!(url_cmd["method"], "Runtime.callFunctionOn");
        h.played
            .send(&[replay::answer(
                &url_cmd,
                json!({ "result": { "type": "string", "value": WALL_URL } }),
            )])
            .await;
        let served_cmd = h.next_command().await;
        assert_eq!(served_cmd["method"], "Runtime.callFunctionOn");
        assert!(
            served_cmd["params"]["functionDeclaration"]
                .as_str()
                .is_some_and(|src| src.contains("function servedContent("))
        );
        h.played
            .send(&[replay::answer(
                &served_cmd,
                json!({
                    "result": {
                        "type": "object",
                        "value": { "paid_section_empty": false, "main_words": 220 }
                    }
                }),
            )])
            .await;

        // 2. Engine hides overlay via `Sheets` and lifts scroll lock via `UNLOCK_WALL`.
        let create_sheet = h.next_command().await;
        assert_eq!(create_sheet["method"], "CSS.createStyleSheet");
        h.played
            .send(&[replay::answer(
                &create_sheet,
                json!({ "styleSheetId": "s-wall-1" }),
            )])
            .await;
        let set_sheet = h.next_command().await;
        assert_eq!(set_sheet["method"], "CSS.setStyleSheetText");
        assert!(
            set_sheet["params"]["text"]
                .as_str()
                .is_some_and(|css| css.contains("#cmp-wall") && css.contains("display: none"))
        );
        h.played
            .send(&[replay::answer(&set_sheet, json!({}))])
            .await;

        let unlock_cmd = h.next_command().await;
        assert_eq!(unlock_cmd["method"], "Runtime.callFunctionOn");
        assert!(
            unlock_cmd["params"]["arguments"][0]["value"].is_null(),
            "UNLOCK_WALL lifts scroll lock without mutating inline display when Sheets hid overlay"
        );
        h.played
            .send(&[replay::answer(
                &unlock_cmd,
                json!({ "result": { "type": "boolean", "value": true } }),
            )])
            .await;

        // 3. Engine replies `"read"` (NOT `"accept"` and NOT `"block"`).
        let answer_cmd = h.next_command().await;
        assert_eq!(answer_cmd["method"], "Runtime.callFunctionOn");
        assert_eq!(
            answer_cmd["params"]["arguments"][0]["value"]["value"],
            "read"
        );
        h.played
            .send(&[replay::answer(
                &answer_cmd,
                json!({ "result": { "type": "boolean", "value": true } }),
            )])
            .await;

        // Extraction retains the hidden wall overlay; cache was tagged; no wall queued.
        assert_eq!(h.sheets.runner_hidden(), vec!["#cmp-wall"]);
        assert_eq!(*h.wall_cache_tags.lock(), vec!["consent.test"]);
        assert_eq!(h.walls.take(), None);

        // Second page on the same domain still reads past without duplicating Audit.
        start_main_frame(&mut h, "loader-read-2", "https://consent.test/second", 311).await;
        h.played
            .send(&[binding_called(
                311,
                &json!({ "kind": "wall", "id": 2, "reason": "covers", "selector": "#cmp-wall" }),
            )])
            .await;
        let url2 = h.next_command().await;
        h.played
            .send(&[replay::answer(
                &url2,
                json!({ "result": { "type": "string", "value": "https://consent.test/second" } }),
            )])
            .await;
        let served2 = h.next_command().await;
        h.played
            .send(&[replay::answer(
                &served2,
                json!({
                    "result": {
                        "type": "object",
                        "value": { "paid_section_empty": false, "main_words": 200 }
                    }
                }),
            )])
            .await;
        let cs2 = h.next_command().await;
        h.played
            .send(&[replay::answer(&cs2, json!({ "styleSheetId": "s-wall-2" }))])
            .await;
        let ss2 = h.next_command().await;
        h.played.send(&[replay::answer(&ss2, json!({}))]).await;
        let unlock2 = h.next_command().await;
        h.played
            .send(&[replay::answer(
                &unlock2,
                json!({ "result": { "type": "boolean", "value": true } }),
            )])
            .await;
        let ans2 = h.next_command().await;
        assert_eq!(ans2["params"]["arguments"][0]["value"]["value"], "read");
        h.played
            .send(&[replay::answer(
                &ans2,
                json!({ "result": { "type": "boolean", "value": true } }),
            )])
            .await;

        let audit_entries = h.live.run.engine.audit().export().unwrap();
        let wall_audits: Vec<_> = audit_entries
            .iter()
            .filter(|e| e.entry.kind == goodfetch_protocol::needs_you::WALL_ALLOWANCE_USED.name)
            .collect();
        assert_eq!(
            wall_audits.len(),
            1,
            "WALL_ALLOWANCE_USED must fire once per (run, domain): {wall_audits:?}"
        );
        assert_eq!(wall_audits[0].entry.details["domain"], json!("consent.test"));
        assert_eq!(wall_audits[0].entry.details["kind"], json!("consent_wall"));
        assert!(
            !audit_entries
                .iter()
                .any(|e| e.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name),
            "reading past must not record CONSENT_WALL_ACCEPTED"
        );

        h.finish().await;

        let entries = read_provenance_entries(&env, &run_id);
        assert!(
            entries.iter().any(|e| {
                e["action"] == "wall_allowance"
                    && e["domain"] == "consent.test"
                    && e["wall"]["kind"] == "consent_wall"
            }),
            "expected wall_allowance provenance entry: {entries:?}"
        );
    });
}

/// Lists every `consent_wall` domain currently surfaced by `needs_you.list`
/// from `env`'s persisted Run index via the real in-process `Engine` RPC.
async fn needs_you_consent_wall_domains(env: &TestEnv) -> Vec<String> {
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::tasks::BlockingPolicy;
    use goodfetch_engine::transport::{self, Network};
    use goodfetch_engine::{Channel, Composition, Dependencies, Engine, Identity};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    let engine = Engine::new(
        Identity {
            product: Product::Collie,
            product_version: ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap(),
            channel: Channel::CratesIo,
        },
        &Composition::default().with(goodfetch_engine::contribution()),
    )
    .unwrap();
    #[expect(
        clippy::disallowed_methods,
        reason = "unit test builds an in-process Engine on the test Clock and Entropy (ADR 0059)"
    )]
    let deps = Dependencies {
        environment: BTreeMap::new(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(env.home().to_owned()),
        clock: Clock::paused(env.start_time()),
        entropy: Entropy::seeded(env.seed()),
        blocking: BlockingPolicy::Inline,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions::default(),
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
    };
    let (network, dialer) = transport::in_memory();
    let client = async {
        let (reader, mut writer) = dialer.connect().await.unwrap().split();
        let mut lines = BufReader::new(reader).lines();
        let mut call = async |id: i64, method: &str, params: Value| {
            let mut line = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            }))
            .unwrap();
            line.push(b'\n');
            writer.write_all(&line).await.unwrap();
            loop {
                let raw = lines.next_line().await.unwrap().unwrap();
                let msg: Value = serde_json::from_str(&raw).unwrap();
                if msg.get("id") == Some(&json!(id)) {
                    return msg;
                }
            }
        };
        let hello = call(
            1,
            "hello",
            json!({
                "protocol_version": "0.1",
                "surface": "cli",
                "needs": "collie",
                "product_version": env!("CARGO_PKG_VERSION"),
            }),
        )
        .await;
        assert!(hello.get("result").is_some(), "hello failed: {hello}");
        let listed = call(2, "needs_you.list", json!({})).await;
        writer.shutdown().await.unwrap();
        listed["result"]["items"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|item| item["kind"] == "consent_wall")
            .filter_map(|item| {
                item["id"]
                    .as_str()
                    .and_then(|id| id.strip_prefix("consent_wall:"))
                    .map(str::to_owned)
            })
            .collect::<Vec<_>>()
    };
    let (ran, domains) = tokio::join!(
        engine.run_attached(Network::InMemory(network), deps),
        client
    );
    ran.unwrap();
    domains
}

/// When `wall.domains` allows reading but served content IS withheld, `answer`
/// mode falls back to `consent.domains` (`"accept"`), while `detect` mode
/// never accepts (`"block"`) and `wall.denied_domains` denies reading even
/// under `*` (#4925, ADRs 0048 & 0052).
#[test]
fn wall_allowance_withheld_accepts_only_in_answer_mode_and_respects_denied_domains() {
    // Case A: answer mode + both permissions + withheld (< 150 words) => "accept".
    {
        let env = TestEnv::new();
        env.user_configuration(
            "[settings.wall]\ndomains = [\"consent.test\"]\n\
             [settings.consent]\ndomains = [\"consent.test\"]\n",
        );
        let settings = json!({ "consent": { "handling": "answer" } })
            .as_object()
            .cloned()
            .unwrap();
        runtime().block_on(async {
            let mut h = Harness::start_with_settings(&env, settings).await;
            start_main_frame(&mut h, "loader-withheld-1", WALL_URL, 320).await;
            h.played
                .send(&[binding_called(
                    320,
                    &json!({ "kind": "wall", "id": 1, "reason": "covers", "selector": "#wall" }),
                )])
                .await;
            let url_cmd = h.next_command().await;
            h.played
                .send(&[replay::answer(
                    &url_cmd,
                    json!({ "result": { "type": "string", "value": WALL_URL } }),
                )])
                .await;
            let served_cmd = h.next_command().await;
            h.played
                .send(&[replay::answer(
                    &served_cmd,
                    json!({
                        "result": {
                            "type": "object",
                            "value": { "paid_section_empty": false, "main_words": 40 }
                        }
                    }),
                )])
                .await;
            // Falls back to consent acceptance snapshot + "accept".
            let cookies = h.next_command().await;
            assert_eq!(cookies["method"], "Storage.getCookies");
            h.played
                .send(&[replay::answer(&cookies, json!({ "cookies": [] }))])
                .await;
            let storage = h.next_command().await;
            h.played
                .send(&[replay::answer(
                    &storage,
                    json!({ "result": { "type": "object", "subtype": "null", "value": null } }),
                )])
                .await;
            let ans = h.next_command().await;
            assert_eq!(ans["params"]["arguments"][0]["value"]["value"], "accept");
            h.played
                .send(&[replay::answer(
                    &ans,
                    json!({ "result": { "type": "boolean", "value": true } }),
                )])
                .await;
            h.finish().await;
        });
    }

    // Case B: detect mode + both permissions + withheld (paid_section_empty) => "block".
    {
        let env = TestEnv::new();
        env.user_configuration(
            "[settings.wall]\ndomains = [\"consent.test\"]\n\
             [settings.consent]\ndomains = [\"consent.test\"]\n",
        );
        let settings = json!({ "consent": { "handling": "detect" } })
            .as_object()
            .cloned()
            .unwrap();
        runtime().block_on(async {
            let mut h = Harness::start_with_settings(&env, settings).await;
            start_main_frame(&mut h, "loader-detect-1", WALL_URL, 321).await;
            h.played
                .send(&[binding_called(
                    321,
                    &json!({ "kind": "wall", "id": 1, "reason": "pays", "selector": "#wall" }),
                )])
                .await;
            let url_cmd = h.next_command().await;
            h.played
                .send(&[replay::answer(
                    &url_cmd,
                    json!({ "result": { "type": "string", "value": WALL_URL } }),
                )])
                .await;
            let served_cmd = h.next_command().await;
            h.played
                .send(&[replay::answer(
                    &served_cmd,
                    json!({
                        "result": {
                            "type": "object",
                            "value": { "paid_section_empty": true, "main_words": 300 }
                        }
                    }),
                )])
                .await;
            let ans = h.next_command().await;
            assert_eq!(
                ans["params"]["arguments"][0]["value"]["value"], "block",
                "detect mode must never accept even when consent.domains covers the domain"
            );
            h.played
                .send(&[replay::answer(
                    &ans,
                    json!({ "result": { "type": "boolean", "value": true } }),
                )])
                .await;
            h.finish().await;
        });
    }

    // Case C: wall.denied_domains wins over wall.domains = ["*"] => skips read and blocks.
    {
        let env = TestEnv::new();
        let policy_path = goodfetch_test_client::HomeLayout::of(env.home()).operator_policy();
        #[expect(
            clippy::disallowed_methods,
            reason = "test writes temporary Operator policy fixture"
        )]
        {
            std::fs::create_dir_all(policy_path.parent().expect("policy parent"))
                .expect("create policy dir");
            let v = goodfetch_protocol::formats::OPERATOR_POLICY.version;
            std::fs::write(
                &policy_path,
                format!(
                    "version = \"{}.{}\"\n[settings.wall]\ndenied_domains = [\"consent.test\"]\n",
                    v.major, v.minor
                ),
            )
            .expect("write operator policy");
        }
        env.user_configuration("[settings.wall]\ndomains = [\"*\"]\n");
        let settings = json!({ "consent": { "handling": "answer" } })
            .as_object()
            .cloned()
            .unwrap();
        runtime().block_on(async {
            let mut h = Harness::start_with_settings(&env, settings).await;
            start_main_frame(&mut h, "loader-denied-1", WALL_URL, 322).await;
            h.played
                .send(&[binding_called(
                    322,
                    &json!({ "kind": "wall", "id": 1, "reason": "covers", "selector": "#wall" }),
                )])
                .await;
            let url_cmd = h.next_command().await;
            h.played
                .send(&[replay::answer(
                    &url_cmd,
                    json!({ "result": { "type": "string", "value": WALL_URL } }),
                )])
                .await;
            let ans = h.next_command().await;
            assert_eq!(
                ans["params"]["arguments"][0]["value"]["value"], "block",
                "denied_domains must block without calling servedContent"
            );
            h.played
                .send(&[replay::answer(
                    &ans,
                    json!({ "result": { "type": "boolean", "value": true } }),
                )])
                .await;
            h.finish().await;
        });
    }
}

/// Replies to a single `frame_owner_rect` hop (`DOM.getFrameOwner`,
/// `DOM.resolveNode`, `Runtime.callFunctionOn`, `Runtime.releaseObject`) on
/// `expected_context`, returning the `(inner_rect, is_top)` arguments sent to
/// `frameOwnerRect` so multi-hop tests can assert hop-by-hop projection.
async fn answer_frame_rect_on(
    h: &mut Harness,
    expected_context: i64,
    rect_value: Value,
) -> (Value, Value) {
    let owner = h.next_command().await;
    assert_eq!(owner["method"], "DOM.getFrameOwner");
    h.played
        .send(&[replay::answer(&owner, json!({ "backendNodeId": 77 }))])
        .await;
    let resolve = h.next_command().await;
    assert_eq!(resolve["method"], "DOM.resolveNode");
    assert_eq!(resolve["params"]["executionContextId"], expected_context);
    h.played
        .send(&[replay::answer(
            &resolve,
            json!({ "object": { "type": "object", "objectId": "obj-iframe-1" } }),
        )])
        .await;
    let measure = h.next_command().await;
    assert_eq!(measure["method"], "Runtime.callFunctionOn");
    assert_eq!(measure["params"]["objectId"], "obj-iframe-1");
    let inner_arg = measure["params"]["arguments"][0]["value"].clone();
    let is_top_arg = measure["params"]["arguments"][1]["value"].clone();
    h.played
        .send(&[replay::answer(
            &measure,
            json!({ "result": { "type": "object", "value": rect_value } }),
        )])
        .await;
    let release = h.next_command().await;
    assert_eq!(release["method"], "Runtime.releaseObject");
    h.played.send(&[replay::answer(&release, json!({}))]).await;
    (inner_arg, is_top_arg)
}

async fn answer_frame_rect(h: &mut Harness, rect_value: Value) {
    let (inner_arg, is_top_arg) = answer_frame_rect_on(h, 330, rect_value).await;
    assert_eq!(inner_arg, Value::Null);
    assert_eq!(is_top_arg, json!(true));
}

/// Child-frame prompts with no refusal are judged against the top document's
/// clipped viewport geometry and payment rule, and unverified subframes stay
/// ignored in `Walls` and `RunIndex` (#4925, #4927).
#[test]
fn child_frame_prompt_tests_top_document_obstruction_and_payment_alternatives() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        start_main_frame(&mut h, "loader-child-top", WALL_URL, 330).await;
        attach_and_start_oopif(
            &mut h,
            "oopif-session-4925",
            "oopif-frame-4925",
            "loader-oopif-4925",
            "https://cmp.thirdparty.test/prompt",
            331,
        )
        .await;

        // 1. Large child frame clipped to small 240x120 corner region, pays=false => "hide".
        h.played
            .send(&[session_event(
                "oopif-session-4925",
                "Runtime.bindingCalled",
                &json!({
                    "name": BINDING,
                    "payload": json!({
                        "kind": "frame_prompt",
                        "id": 10,
                        "pays": false,
                        "selector": "body:nth-of-type(1)",
                    })
                    .to_string(),
                    "executionContextId": 331,
                }),
            )])
            .await;
        answer_frame_rect(
            &mut h,
            json!({
                "visible": true,
                "left": 1024.0,
                "top": 584.0,
                "right": 1264.0,
                "bottom": 704.0,
                "viewport_w": 1280.0,
                "viewport_h": 720.0,
                "center_hit": false,
                "selector": "#small-slot > iframe:nth-of-type(1)",
            }),
        )
        .await;
        let hide_ans = h.next_command().await;
        assert_eq!(hide_ans["params"]["arguments"][0]["value"]["value"], "hide");
        h.played
            .send(&[replay::answer(
                &hide_ans,
                json!({ "result": { "type": "boolean", "value": true } }),
            )])
            .await;
        assert_eq!(h.walls.take(), None);

        // 2. Unverified subframe `Outcome(Wall)` without FramePrompt stays ignored.
        h.played
            .send(&[session_event(
                "oopif-session-4925",
                "Runtime.bindingCalled",
                &json!({
                    "name": BINDING,
                    "payload": json!({
                        "kind": "outcome",
                        "url": "https://cmp.thirdparty.test/prompt",
                        "action": "wall",
                        "rule": "heuristic",
                        "reason": "covers",
                    })
                    .to_string(),
                    "executionContextId": 331,
                }),
            )])
            .await;
        h.assert_no_command().await;
        assert_eq!(h.walls.take(), None);
        assert!(
            needs_you_consent_wall_domains(&env).await.is_empty(),
            "unverified subframe Outcome(Wall) must not add domain to RunIndex"
        );

        // 3. Visible paying child frame => "block", pinned to top-doc loader & domain.
        h.played
            .send(&[session_event(
                "oopif-session-4925",
                "Runtime.bindingCalled",
                &json!({
                    "name": BINDING,
                    "payload": json!({
                        "kind": "frame_prompt",
                        "id": 11,
                        "pays": true,
                        "selector": "body:nth-of-type(1)",
                    })
                    .to_string(),
                    "executionContextId": 331,
                }),
            )])
            .await;
        answer_frame_rect(
            &mut h,
            json!({
                "visible": true,
                "left": 1024.0,
                "top": 584.0,
                "right": 1264.0,
                "bottom": 704.0,
                "viewport_w": 1280.0,
                "viewport_h": 720.0,
                "center_hit": false,
                "selector": "#pay-frame",
            }),
        )
        .await;
        let top_url_cmd = h.next_command().await;
        assert_eq!(top_url_cmd["method"], "Runtime.callFunctionOn");
        assert_eq!(top_url_cmd["params"]["executionContextId"], 330);
        h.played
            .send(&[replay::answer(
                &top_url_cmd,
                json!({ "result": { "type": "string", "value": WALL_URL } }),
            )])
            .await;
        let block_ans = h.next_command().await;
        assert_eq!(
            block_ans["params"]["arguments"][0]["value"]["value"],
            "block"
        );
        h.played
            .send(&[replay::answer(
                &block_ans,
                json!({ "result": { "type": "boolean", "value": true } }),
            )])
            .await;

        h.played
            .send(&[session_event(
                "oopif-session-4925",
                "Runtime.bindingCalled",
                &json!({
                    "name": BINDING,
                    "payload": json!({
                        "kind": "outcome",
                        "url": "https://cmp.thirdparty.test/prompt",
                        "action": "wall",
                        "rule": "heuristic",
                        "reason": "pays",
                    })
                    .to_string(),
                    "executionContextId": 331,
                }),
            )])
            .await;
        let mut saw_wall = false;
        for _ in 0..32 {
            tokio::select! {
                biased;
                () = &mut h.engine => panic!("engine ended unexpectedly"),
                () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
                () = tokio::task::yield_now() => {}
            }
            if let Some(w) = h.walls.take() {
                assert_eq!(
                    w,
                    Wall {
                        loader: "loader-child-top".to_owned(),
                        rule: "consent-wall-pays",
                    }
                );
                saw_wall = true;
                break;
            }
        }
        assert!(
            saw_wall,
            "visible paying child frame must put a wall pinned to the top document's loader"
        );
        // Wait for `recorded()`'s async `record_consent_wall` to finish before finishing harness.
        for _ in 0..32 {
            tokio::select! {
                biased;
                () = &mut h.engine => panic!("engine ended unexpectedly"),
                () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
                () = tokio::task::yield_now() => {}
            }
        }

        h.finish().await;

        let walls = needs_you_consent_wall_domains(&env).await;
        assert_eq!(
            walls,
            vec!["consent.test".to_owned()],
            "child-frame wall must record the top document's domain, not the CMP iframe's"
        );
    });
}

/// An obstructing child frame (>= 50% of top viewport) on a `wall.domains`
/// domain with served content reads past without accepting, hides the top-doc
/// `<iframe>` via `Sheets`, tags the cache, records `WALL_ALLOWANCE_USED`, and
/// leaves `needs_you.list` empty (#4925).
#[test]
fn obstructing_child_frame_uses_wall_allowance_on_top_document_before_blocking() {
    let env = TestEnv::new();
    env.user_configuration("[settings.wall]\ndomains = [\"consent.test\"]\n");
    let settings = json!({ "consent": { "handling": "answer" } })
        .as_object()
        .cloned()
        .unwrap();
    runtime().block_on(async {
        let mut h = Harness::start_with_settings(&env, settings).await;
        h.sheets.styled_main();
        start_main_frame(&mut h, "loader-child-read", WALL_URL, 340).await;
        attach_and_start_oopif(
            &mut h,
            "oopif-session-read",
            "oopif-frame-read",
            "loader-oopif-read",
            "https://cmp.thirdparty.test/wall",
            341,
        )
        .await;

        h.played
            .send(&[session_event(
                "oopif-session-read",
                "Runtime.bindingCalled",
                &json!({
                    "name": BINDING,
                    "payload": json!({
                        "kind": "frame_prompt",
                        "id": 12,
                        "pays": false,
                        "selector": "body:nth-of-type(1)",
                    })
                    .to_string(),
                    "executionContextId": 341,
                }),
            )])
            .await;

        let owner = h.next_command().await;
        assert_eq!(owner["method"], "DOM.getFrameOwner");
        h.played
            .send(&[replay::answer(&owner, json!({ "backendNodeId": 88 }))])
            .await;
        let resolve = h.next_command().await;
        assert_eq!(resolve["method"], "DOM.resolveNode");
        h.played
            .send(&[replay::answer(
                &resolve,
                json!({ "object": { "type": "object", "objectId": "obj-iframe-wall" } }),
            )])
            .await;
        let measure = h.next_command().await;
        h.played
            .send(&[replay::answer(
                &measure,
                json!({
                    "result": {
                        "type": "object",
                        "value": {
                            "visible": true,
                            "left": 0.0,
                            "top": 0.0,
                            "right": 1280.0,
                            "bottom": 720.0,
                            "viewport_w": 1280.0,
                            "viewport_h": 720.0,
                            "center_hit": true,
                            "selector": "#cmp-iframe",
                        }
                    }
                }),
            )])
            .await;
        let release = h.next_command().await;
        assert_eq!(release["method"], "Runtime.releaseObject");
        h.played.send(&[replay::answer(&release, json!({}))]).await;

        let top_url = h.next_command().await;
        h.played
            .send(&[replay::answer(
                &top_url,
                json!({ "result": { "type": "string", "value": WALL_URL } }),
            )])
            .await;
        let served = h.next_command().await;
        assert!(
            served["params"]["functionDeclaration"]
                .as_str()
                .is_some_and(|src| src.contains("function servedContent("))
        );
        assert_eq!(served["params"]["arguments"][0]["value"], "#cmp-iframe");
        h.played
            .send(&[replay::answer(
                &served,
                json!({
                    "result": {
                        "type": "object",
                        "value": { "paid_section_empty": false, "main_words": 260 }
                    }
                }),
            )])
            .await;

        let create_sheet = h.next_command().await;
        assert_eq!(create_sheet["method"], "CSS.createStyleSheet");
        h.played
            .send(&[replay::answer(
                &create_sheet,
                json!({ "styleSheetId": "s-iframe-wall" }),
            )])
            .await;
        let set_sheet = h.next_command().await;
        assert_eq!(set_sheet["method"], "CSS.setStyleSheetText");
        assert!(
            set_sheet["params"]["text"]
                .as_str()
                .is_some_and(|css| css.contains("#cmp-iframe") && css.contains("display: none"))
        );
        h.played
            .send(&[replay::answer(&set_sheet, json!({}))])
            .await;

        let unlock = h.next_command().await;
        h.played
            .send(&[replay::answer(
                &unlock,
                json!({ "result": { "type": "boolean", "value": true } }),
            )])
            .await;

        let read_ans = h.next_command().await;
        assert_eq!(read_ans["params"]["arguments"][0]["value"]["value"], "read");
        h.played
            .send(&[replay::answer(
                &read_ans,
                json!({ "result": { "type": "boolean", "value": true } }),
            )])
            .await;

        assert_eq!(h.sheets.runner_hidden(), vec!["#cmp-iframe"]);
        assert_eq!(*h.wall_cache_tags.lock(), vec!["consent.test"]);
        assert_eq!(h.walls.take(), None);

        h.finish().await;

        assert!(
            needs_you_consent_wall_domains(&env).await.is_empty(),
            "reading past an obstructing child frame must not add to RunIndex consent_walls"
        );
    });
}

/// Nested same-origin child frames (`main -> outer -> inner`) project
/// hop-by-hop: Hop 1 runs in `outer`'s guard world with `inner_rect = null`
/// and `is_top = false`, and Hop 2 runs in `main`'s guard world passing Hop
/// 1's rect as `inner_rect` with `is_top = true`, classifying a centered wall
/// cleanly as `"block"` pinned to the top document (#4925).
#[test]
fn nested_same_origin_child_frames_project_hop_by_hop_to_top_document() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        start_main_frame(&mut h, "loader-nested-main", WALL_URL, 350).await;

        // Same-origin outer frame under main.
        h.played
            .send(&[replay::event(
                "Page.frameNavigated",
                json!({
                    "frame": {
                        "id": "outer-frame",
                        "parentId": FRAME,
                        "loaderId": "loader-outer",
                        "url": "https://consent.test/outer",
                        "domainAndRegistry": "consent.test",
                        "securityOrigin": "https://consent.test",
                        "mimeType": "text/html",
                        "secureContextType": "Secure",
                        "crossOriginIsolatedContextType": "NotIsolated",
                        "gatedAPIFeatures": [],
                    },
                    "type": "Navigation",
                }),
            )])
            .await;
        let world = h.next_command().await;
        assert_eq!(world["method"], "Page.createIsolatedWorld");
        assert_eq!(world["params"]["frameId"], "outer-frame");
        h.played
            .send(&[replay::answer(&world, json!({ "executionContextId": 351 }))])
            .await;
        let bind = h.next_command().await;
        assert_eq!(bind["method"], "Runtime.addBinding");
        h.played.send(&[replay::answer(&bind, json!({}))]).await;
        let start = h.next_command().await;
        assert_eq!(start["method"], "Runtime.callFunctionOn");
        h.played
            .send(&[replay::answer(
                &start,
                json!({ "result": { "type": "string", "value": "started" } }),
            )])
            .await;

        // Same-origin inner frame under outer-frame.
        h.played
            .send(&[replay::event(
                "Page.frameNavigated",
                json!({
                    "frame": {
                        "id": "inner-frame",
                        "parentId": "outer-frame",
                        "loaderId": "loader-inner",
                        "url": "https://consent.test/inner",
                        "domainAndRegistry": "consent.test",
                        "securityOrigin": "https://consent.test",
                        "mimeType": "text/html",
                        "secureContextType": "Secure",
                        "crossOriginIsolatedContextType": "NotIsolated",
                        "gatedAPIFeatures": [],
                    },
                    "type": "Navigation",
                }),
            )])
            .await;
        let world = h.next_command().await;
        assert_eq!(world["method"], "Page.createIsolatedWorld");
        assert_eq!(world["params"]["frameId"], "inner-frame");
        h.played
            .send(&[replay::answer(&world, json!({ "executionContextId": 352 }))])
            .await;
        let bind = h.next_command().await;
        assert_eq!(bind["method"], "Runtime.addBinding");
        h.played.send(&[replay::answer(&bind, json!({}))]).await;
        let start = h.next_command().await;
        assert_eq!(start["method"], "Runtime.callFunctionOn");
        h.played
            .send(&[replay::answer(
                &start,
                json!({ "result": { "type": "string", "value": "started" } }),
            )])
            .await;

        // Inner frame reports a prompt with no refusal.
        h.played
            .send(&[replay::event(
                "Runtime.bindingCalled",
                json!({
                    "name": BINDING,
                    "payload": json!({
                        "kind": "frame_prompt",
                        "id": 20,
                        "pays": false,
                        "selector": "html > body:nth-of-type(1)",
                    })
                    .to_string(),
                    "executionContextId": 352,
                }),
            )])
            .await;

        // Hop 1: outer-frame (ctx 351) measures inner-frame with inner_rect=null, is_top=false.
        let (hop1_inner, hop1_top) = answer_frame_rect_on(
            &mut h,
            351,
            json!({
                "visible": true,
                "left": 0.0,
                "top": 0.0,
                "right": 280.0,
                "bottom": 280.0,
                "viewport_w": 280.0,
                "viewport_h": 280.0,
                "center_hit": false,
                "selector": null,
            }),
        )
        .await;
        assert_eq!(hop1_inner, Value::Null);
        assert_eq!(hop1_top, json!(false));

        // Hop 2: main frame (ctx 350) projects Hop 1's rect with is_top=true.
        let (hop2_inner, hop2_top) = answer_frame_rect_on(
            &mut h,
            350,
            json!({
                "visible": true,
                "left": 360.0,
                "top": 260.0,
                "right": 640.0,
                "bottom": 540.0,
                "viewport_w": 1000.0,
                "viewport_h": 800.0,
                "center_hit": true,
                "selector": "#outer",
            }),
        )
        .await;
        assert_eq!(
            hop2_inner,
            json!({ "left": 0.0, "top": 0.0, "right": 280.0, "bottom": 280.0 })
        );
        assert_eq!(hop2_top, json!(true));

        let top_url = h.next_command().await;
        assert_eq!(top_url["params"]["executionContextId"], 350);
        h.played
            .send(&[replay::answer(
                &top_url,
                json!({ "result": { "type": "string", "value": WALL_URL } }),
            )])
            .await;

        let block_ans = h.next_command().await;
        assert_eq!(
            block_ans["params"]["arguments"][0]["value"]["value"],
            "block"
        );
        h.played
            .send(&[replay::answer(
                &block_ans,
                json!({ "result": { "type": "boolean", "value": true } }),
            )])
            .await;

        h.finish().await;
    });
}

/// Rapid take (`Some("alice")`) followed immediately by release (`None`)
/// must serialize through the single per-page watcher task so the slow
/// takeover snapshot can never race past release and leave the Consent
/// prompt runner permanently paused (F-07).
#[test]
fn control_watch_serializes_rapid_take_then_release_ending_unheld() {
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    #[derive(Default)]
    struct WatchState {
        in_flight: usize,
        max_concurrent: usize,
        applied: Vec<bool>,
        snapshot: Option<String>,
    }

    runtime().block_on(async {
        let (tx, rx) = watch::channel::<Option<String>>(None);
        let cancel = CancellationToken::new();

        let state = Arc::new(crate::sync::Mutex::new(WatchState::default()));
        let entered_take = Arc::new(Notify::new());
        let finish_take = Arc::new(Notify::new());
        let done_release = Arc::new(Notify::new());

        let driver = async {
            tx.send_replace(Some("alice".to_owned()));
            entered_take.notified().await;
            tx.send_replace(None);
            finish_take.notify_one();
            done_release.notified().await;
            cancel.cancel();
        };

        let watcher = super::drive_control_watch(rx, cancel.cancelled(), |held| {
            let state = Arc::clone(&state);
            let entered_take = Arc::clone(&entered_take);
            let finish_take = Arc::clone(&finish_take);
            let done_release = Arc::clone(&done_release);
            async move {
                {
                    let mut guard = state.lock();
                    guard.in_flight += 1;
                    guard.max_concurrent = guard.max_concurrent.max(guard.in_flight);
                }
                if held {
                    entered_take.notify_one();
                    finish_take.notified().await;
                    state.lock().snapshot = Some("snap".to_owned());
                } else {
                    state.lock().snapshot = None;
                }
                {
                    let mut guard = state.lock();
                    guard.applied.push(held);
                    guard.in_flight -= 1;
                }
                if !held {
                    done_release.notify_one();
                }
            }
        });

        tokio::join!(watcher, driver);

        let guard = state.lock();
        assert_eq!(guard.max_concurrent, 1);
        assert_eq!(guard.applied, vec![true, false]);
        assert_eq!(guard.snapshot, None);
    });
}

/// When a new tab opens while a person already holds Live view control,
/// `drive_control_watch` immediately runs `apply(true)` for the already-held
/// state rather than waiting for a subsequent `rx.changed()` notification.
#[test]
fn drive_control_watch_applies_initial_held_state_immediately() {
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    runtime().block_on(async {
        let (_tx, rx) = watch::channel::<Option<String>>(Some("alice".to_owned()));
        let cancel = CancellationToken::new();
        let applied = Arc::new(crate::sync::Mutex::new(Vec::new()));
        let done = Arc::new(Notify::new());

        let watcher = super::drive_control_watch(rx, cancel.cancelled(), |held| {
            let applied = Arc::clone(&applied);
            let done = Arc::clone(&done);
            async move {
                applied.lock().push(held);
                done.notify_one();
            }
        });

        let driver = async {
            done.notified().await;
            cancel.cancel();
        };

        tokio::join!(watcher, driver);
        assert_eq!(*applied.lock(), vec![true]);
    });
}

fn origin_storage_value(origin: &str, items: &[(&str, &str)]) -> Value {
    let pairs: Vec<Value> = items.iter().map(|(k, v)| json!([k, v])).collect();
    json!({
        "result": {
            "type": "object",
            "value": { "origin": origin, "items": pairs }
        }
    })
}

async fn answer_snapshot_commands(h: &mut Harness, cookies: Vec<Value>, storage: Value) {
    let cookies_cmd = h.next_command().await;
    assert_eq!(cookies_cmd["method"], "Storage.getCookies");
    h.played
        .send(&[replay::answer(&cookies_cmd, json!({ "cookies": cookies }))])
        .await;
    let storage_cmd = h.next_command().await;
    assert_eq!(storage_cmd["method"], "Runtime.callFunctionOn");
    h.played
        .send(&[replay::answer(&storage_cmd, storage)])
        .await;
}

async fn start_main_frame_with_control_snapshot(
    h: &mut Harness,
    loader: &str,
    url: &str,
    ctx: i64,
    cookies: Vec<Value>,
    storage: Value,
) {
    h.played.send(&[frame_navigated(loader, url)]).await;
    let create = h.next_command().await;
    assert_eq!(create["method"], "Page.createIsolatedWorld");
    h.played
        .send(&[replay::answer(
            &create,
            json!({ "executionContextId": ctx }),
        )])
        .await;
    let bind = h.next_command().await;
    assert_eq!(bind["method"], "Runtime.addBinding");
    h.played.send(&[replay::answer(&bind, json!({}))]).await;
    answer_snapshot_commands(h, cookies, storage).await;
    let start_cmd = h.next_command().await;
    assert_eq!(start_cmd["method"], "Runtime.callFunctionOn");
    assert_eq!(
        start_cmd["params"]["arguments"][0]["value"]["control_held"],
        json!(true),
        "expected START to report control_held=true: {start_cmd}"
    );
    h.played
        .send(&[replay::answer(
            &start_cmd,
            json!({ "result": { "type": "string", "value": "started" } }),
        )])
        .await;
}

async fn await_person_consent_audit(h: &mut Harness) {
    for _ in 0..200 {
        let has_audit = h
            .live
            .run
            .engine
            .audit()
            .export()
            .unwrap()
            .iter()
            .any(|entry| entry.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name);
        if has_audit {
            return;
        }
        tokio::select! {
            biased;
            () = &mut h.engine => panic!("engine ended unexpectedly"),
            () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
            () = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    }
    panic!("timed out waiting for person consent_wall_accepted Audit entry");
}

/// When a new page opens while a person already holds Live view control,
/// `apply_control_change` skips snapshotting `about:blank` (no contexts yet)
/// and `begin()` captures the fresh baseline on the committed main-frame
/// document before `START`, so pre-existing `localStorage["auth_token"]` and
/// navigation cookie `session_auth` are NOT misclassified as consent items
/// while `person_consent_ok` and `consent_ok` ARE recorded (R2 Disp B1, ADR 0048).
#[test]
fn person_consent_answer_records_diff_on_page_opened_while_control_is_already_held() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let (_control_tx, control_rx) = watch::channel(Some("alice".to_owned()));
        let mut h = Harness::start_with_control_holder(&env, control_rx).await;

        // Initial `drive_control_watch` runs `apply_control_change(true)` while
        // the tab has no loaded contexts yet (`about:blank`): must emit zero
        // CDP commands and leave `control_snapshot` untouched.
        h.assert_no_command().await;

        // Navigate main frame to a page with pre-existing `localStorage`
        // (`auth_token`) and a navigation/login cookie (`session_auth`).
        start_main_frame_with_control_snapshot(
            &mut h,
            "loader-held",
            WALL_URL,
            91,
            vec![consent_cookie("session_auth", "consent.test")],
            origin_storage_value("https://consent.test", &[("auth_token", "keep-me")]),
        )
        .await;

        // Person clicks accept in Live view; runner reports `person_answer`.
        h.played
            .send(&[binding_called(
                91,
                &json!({
                    "kind": "person_answer",
                    "url": WALL_URL,
                    "answer": "accepted",
                    "rule": "heuristic",
                }),
            )])
            .await;

        // Post-answer snapshot includes pre-existing auth state plus the new
        // consent cookie and `localStorage` key.
        answer_snapshot_commands(
            &mut h,
            vec![
                consent_cookie("session_auth", "consent.test"),
                consent_cookie("person_consent_ok", "consent.test"),
            ],
            origin_storage_value(
                "https://consent.test",
                &[("auth_token", "keep-me"), ("consent_ok", "1")],
            ),
        )
        .await;

        await_person_consent_audit(&mut h).await;

        let recorded_consent = h.accepted_consent.lock().await;
        assert!(
            recorded_consent.is_verified("consent.test")
                && !recorded_consent.has_unconfirmed_scope(),
            "expected consent.test to be verified in accepted_consent"
        );
        let (_, items) = recorded_consent
            .iter()
            .find(|(domain, _)| *domain == "consent.test")
            .expect("expected recorded consent items for consent.test");
        assert_eq!(
            items.cookies,
            std::collections::BTreeSet::from([(
                "consent.test".to_owned(),
                "/".to_owned(),
                "person_consent_ok".to_owned(),
            )]),
            "pre-existing session_auth must NOT be in accepted_consent; only person_consent_ok: {items:?}"
        );
        assert_eq!(
            items.storage,
            std::collections::BTreeSet::from([(
                "https://consent.test".to_owned(),
                "consent_ok".to_owned(),
            )]),
            "pre-existing auth_token must NOT be in accepted_consent; only consent_ok: {items:?}"
        );
        drop(recorded_consent);
        assert_eq!(*h.source_persisted.lock(), 1);

        let entries = h.live.run.engine.audit().export().unwrap();
        assert!(
            entries.iter().any(|entry| {
                entry.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
                    && entry.entry.details["domain"] == json!("consent.test")
                    && entry.entry.details["session_id"] == json!(h.session_id.0)
                    && entry.entry.details["answer"] == json!("accepted_by_person")
            }),
            "expected person-attributed consent_wall_accepted Audit entry: {entries:?}"
        );

        h.finish().await;
    });
}

/// Regression for R2 Disp B1: when a person takes Live view control on `/login`,
/// completes login (writing `session_auth` cookie and `localStorage["auth_token"]`),
/// and navigates to a new main-frame document with a consent banner,
/// `react_navigated` clears the stale pre-login `control_snapshot` and `begin()`
/// refreshes the baseline on the navigated document so login state is NOT
/// recorded in `accepted_consent` while consent-set items ARE recorded.
#[test]
fn person_consent_answer_refreshes_baseline_after_login_navigation_under_control() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let (control_tx, control_rx) = watch::channel(None);
        let mut h = Harness::start_with_control_holder(&env, control_rx).await;

        // 1. Load `/login` before control is held.
        h.played
            .send(&[frame_navigated(
                "loader-login",
                "https://consent.test/login",
            )])
            .await;
        let create_login = h.next_command().await;
        assert_eq!(create_login["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create_login, 95).await;

        // 2. Person takes Live view control on `/login`: `apply_control_change`
        //    snapshots the pre-login empty state and notifies context 95.
        control_tx.send_replace(Some("alice".to_owned()));
        answer_snapshot_commands(
            &mut h,
            vec![],
            origin_storage_value("https://consent.test", &[]),
        )
        .await;
        let set_control = h.next_command().await;
        assert_eq!(set_control["method"], "Runtime.callFunctionOn");
        assert_eq!(set_control["params"]["executionContextId"], 95);
        assert_eq!(
            set_control["params"]["arguments"][0]["value"]["held"],
            json!(true)
        );
        h.played
            .send(&[replay::answer(
                &set_control,
                json!({ "result": { "type": "boolean", "value": true } }),
            )])
            .await;

        // 3. Login succeeds, writing `session_auth` + `auth_token`, and
        //    navigates the main frame to `WALL_URL` while control stays held;
        //    `begin()` refreshes `control_snapshot` before `START`.
        start_main_frame_with_control_snapshot(
            &mut h,
            "loader-post-login",
            WALL_URL,
            96,
            vec![consent_cookie("session_auth", "consent.test")],
            origin_storage_value("https://consent.test", &[("auth_token", "keep-me")]),
        )
        .await;

        // 4. Person accepts the consent banner on the navigated page.
        h.played
            .send(&[binding_called(
                96,
                &json!({
                    "kind": "person_answer",
                    "url": WALL_URL,
                    "answer": "accepted",
                    "rule": "heuristic",
                }),
            )])
            .await;

        answer_snapshot_commands(
            &mut h,
            vec![
                consent_cookie("session_auth", "consent.test"),
                consent_cookie("person_consent_ok", "consent.test"),
            ],
            origin_storage_value(
                "https://consent.test",
                &[("auth_token", "keep-me"), ("consent_ok", "1")],
            ),
        )
        .await;

        await_person_consent_audit(&mut h).await;

        let recorded_consent = h.accepted_consent.lock().await;
        assert!(
            recorded_consent.is_verified("consent.test")
                && !recorded_consent.has_unconfirmed_scope(),
            "expected consent.test to be verified in accepted_consent"
        );
        let (_, items) = recorded_consent
            .iter()
            .find(|(domain, _)| *domain == "consent.test")
            .expect("expected recorded consent items for consent.test");
        assert_eq!(
            items.cookies,
            std::collections::BTreeSet::from([(
                "consent.test".to_owned(),
                "/".to_owned(),
                "person_consent_ok".to_owned(),
            )]),
            "only consent-set cookie person_consent_ok must be recorded, never session_auth"
        );
        assert_eq!(
            items.storage,
            std::collections::BTreeSet::from([(
                "https://consent.test".to_owned(),
                "consent_ok".to_owned(),
            )]),
            "only consent-set storage consent_ok must be recorded, never auth_token"
        );
        drop(recorded_consent);

        h.finish().await;
    });
}

/// Regression for R2 Disp N1: when the post-answer snapshot stalls past
/// `SNAPSHOT_TIMEOUT`, `record_person_consent_answer` bounds the wait, marks
/// the domain's consent scope unconfirmed, persists source metadata, and still
/// records the `consent_wall_accepted` Audit entry.
#[test]
fn person_consent_answer_marks_scope_unconfirmed_when_post_snapshot_times_out() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let (_control_tx, control_rx) = watch::channel(Some("alice".to_owned()));
        let mut h = Harness::start_with_control_holder(&env, control_rx).await;
        h.assert_no_command().await;

        start_main_frame_with_control_snapshot(
            &mut h,
            "loader-n1-timeout",
            WALL_URL,
            97,
            vec![],
            origin_storage_value("https://consent.test", &[]),
        )
        .await;

        h.played
            .send(&[binding_called(
                97,
                &json!({
                    "kind": "person_answer",
                    "url": WALL_URL,
                    "answer": "accepted",
                    "rule": "heuristic",
                }),
            )])
            .await;

        // Answer `Storage.getCookies`, then leave `READ_PAGE_STORAGE`
        // unanswered so `SNAPSHOT_TIMEOUT` fires.
        let post_cookies = h.next_command().await;
        assert_eq!(post_cookies["method"], "Storage.getCookies");
        h.played
            .send(&[replay::answer(
                &post_cookies,
                json!({ "cookies": [consent_cookie("person_consent_ok", "consent.test")] }),
            )])
            .await;
        let post_storage = h.next_command().await;
        assert_eq!(post_storage["method"], "Runtime.callFunctionOn");

        await_person_consent_audit(&mut h).await;

        let recorded_consent = h.accepted_consent.lock().await;
        assert!(recorded_consent.is_empty());
        assert!(
            !recorded_consent.is_verified("consent.test")
                && recorded_consent.has_unconfirmed_scope()
                && recorded_consent
                    .unconfirmed_domains()
                    .contains("consent.test"),
            "post-snapshot timeout must mark consent.test scope unconfirmed"
        );
        drop(recorded_consent);
        assert_eq!(*h.source_persisted.lock(), 1);

        h.finish().await;
    });
}

/// Regression for R2 Disp N1: when the pre-acceptance `control_snapshot` is
/// missing (`None`, e.g. baseline capture failed over CDP),
/// `record_person_consent_answer` marks the domain's consent scope unconfirmed
/// instead of silently skipping recording.
#[test]
fn person_consent_answer_marks_scope_unconfirmed_when_before_snapshot_missing() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let (_control_tx, control_rx) = watch::channel(Some("alice".to_owned()));
        let mut h = Harness::start_with_control_holder(&env, control_rx).await;
        h.assert_no_command().await;

        h.played
            .send(&[frame_navigated("loader-n1-missing-before", WALL_URL)])
            .await;
        let create = h.next_command().await;
        assert_eq!(create["method"], "Page.createIsolatedWorld");
        h.played
            .send(&[replay::answer(&create, json!({ "executionContextId": 98 }))])
            .await;
        let bind = h.next_command().await;
        assert_eq!(bind["method"], "Runtime.addBinding");
        h.played.send(&[replay::answer(&bind, json!({}))]).await;

        // Fail `begin()`'s baseline `Storage.getCookies` so `control_snapshot`
        // remains `None`.
        let pre_cookies = h.next_command().await;
        assert_eq!(pre_cookies["method"], "Storage.getCookies");
        h.played
            .send(&[json!({
                "id": pre_cookies["id"],
                "error": { "code": -32000, "message": "storage unavailable" },
            })])
            .await;

        let start_cmd = h.next_command().await;
        assert_eq!(start_cmd["method"], "Runtime.callFunctionOn");
        h.played
            .send(&[replay::answer(
                &start_cmd,
                json!({ "result": { "type": "string", "value": "started" } }),
            )])
            .await;

        h.played
            .send(&[binding_called(
                98,
                &json!({
                    "kind": "person_answer",
                    "url": WALL_URL,
                    "answer": "accepted",
                    "rule": "heuristic",
                }),
            )])
            .await;

        await_person_consent_audit(&mut h).await;
        h.assert_no_command().await;

        let recorded_consent = h.accepted_consent.lock().await;
        assert!(recorded_consent.is_empty());
        assert!(
            !recorded_consent.is_verified("consent.test")
                && recorded_consent.has_unconfirmed_scope()
                && recorded_consent
                    .unconfirmed_domains()
                    .contains("consent.test"),
            "missing pre-acceptance snapshot must mark consent.test scope unconfirmed"
        );
        drop(recorded_consent);
        assert_eq!(*h.source_persisted.lock(), 1);

        h.finish().await;
    });
}

/// Regression for R3 Disp B1: when a person takes Live view control while
/// `begin()` is awaiting `Runtime.addBinding`, `apply_control_change(true)`
/// captures the clean pre-accept baseline for that `loader` and sends
/// `SET_CONTROL(held: true)`; once `Runtime.addBinding` returns, `begin()`
/// MUST NOT re-snapshot or overwrite the active snapshot for the same `loader`,
/// so a `person_answer` queued before `START` diffs against the clean baseline
/// instead of silently collapsing to an empty diff.
#[test]
fn person_consent_answer_keeps_apply_control_baseline_when_control_taken_during_begin_bind() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let (control_tx, control_rx) = watch::channel(None);
        let mut h = Harness::start_with_control_holder(&env, control_rx).await;

        // 1. Navigate main frame while control is not yet held; pause `begin()`
        //    at `Runtime.addBinding` after `frames.document(...)` has registered
        //    the main-frame guard world context 91 for `loader-race`.
        h.played
            .send(&[frame_navigated("loader-race", WALL_URL)])
            .await;
        let create = h.next_command().await;
        assert_eq!(create["method"], "Page.createIsolatedWorld");
        h.played
            .send(&[replay::answer(&create, json!({ "executionContextId": 91 }))])
            .await;
        let bind = h.next_command().await;
        assert_eq!(bind["method"], "Runtime.addBinding");

        // 2. Person takes Live view control while `begin()` is suspended on
        //    `Runtime.addBinding`: `apply_control_change(true)` captures the
        //    clean pre-accept baseline (`session_auth` + `auth_token`) and
        //    sends `SET_CONTROL(held: true)` to context 91.
        control_tx.send_replace(Some("alice".to_owned()));
        answer_snapshot_commands(
            &mut h,
            vec![consent_cookie("session_auth", "consent.test")],
            origin_storage_value("https://consent.test", &[("auth_token", "keep-me")]),
        )
        .await;
        let set_control = h.next_command().await;
        assert_eq!(set_control["method"], "Runtime.callFunctionOn");
        assert_eq!(set_control["params"]["executionContextId"], 91);
        assert_eq!(
            set_control["params"]["arguments"][0]["value"]["held"],
            json!(true)
        );
        h.played
            .send(&[replay::answer(
                &set_control,
                json!({ "result": { "type": "string", "value": "paused" } }),
            )])
            .await;

        // 3. `Runtime.addBinding` completes: `begin()` must see the active
        //    `ControlSnapshot` for `loader-race`, emit NO redundant snapshot
        //    command, and proceed straight to `START(control_held: true)`.
        h.played.send(&[replay::answer(&bind, json!({}))]).await;
        let start_cmd = h.next_command().await;
        assert_eq!(start_cmd["method"], "Runtime.callFunctionOn");
        assert!(
            start_cmd["params"]["functionDeclaration"]
                .as_str()
                .is_some_and(|src| src.starts_with("function start(")),
            "begin() must not re-snapshot when apply_control_change(true) already captured an active baseline for loader-race: {start_cmd}"
        );
        assert_eq!(
            start_cmd["params"]["arguments"][0]["value"]["control_held"],
            json!(true)
        );
        h.played
            .send(&[replay::answer(
                &start_cmd,
                json!({ "result": { "type": "string", "value": "started" } }),
            )])
            .await;

        // 4. `START` flushes the person's queued `person_answer`; post-accept
        //    storage includes both pre-existing auth state and newly written
        //    consent items.
        h.played
            .send(&[binding_called(
                91,
                &json!({
                    "kind": "person_answer",
                    "url": WALL_URL,
                    "answer": "accepted",
                    "rule": "heuristic",
                }),
            )])
            .await;
        answer_snapshot_commands(
            &mut h,
            vec![
                consent_cookie("session_auth", "consent.test"),
                consent_cookie("person_consent_ok", "consent.test"),
            ],
            origin_storage_value(
                "https://consent.test",
                &[("auth_token", "keep-me"), ("consent_ok", "1")],
            ),
        )
        .await;

        await_person_consent_audit(&mut h).await;

        let recorded_consent = h.accepted_consent.lock().await;
        assert!(
            recorded_consent.is_verified("consent.test")
                && !recorded_consent.has_unconfirmed_scope(),
            "expected consent.test to be verified in accepted_consent"
        );
        let (_, items) = recorded_consent
            .iter()
            .find(|(domain, _)| *domain == "consent.test")
            .expect("expected recorded consent items for consent.test");
        assert_eq!(
            items.cookies,
            std::collections::BTreeSet::from([(
                "consent.test".to_owned(),
                "/".to_owned(),
                "person_consent_ok".to_owned(),
            )]),
            "must diff against apply_control_change's clean baseline: {items:?}"
        );
        assert_eq!(
            items.storage,
            std::collections::BTreeSet::from([(
                "https://consent.test".to_owned(),
                "consent_ok".to_owned(),
            )]),
            "must diff against apply_control_change's clean baseline: {items:?}"
        );
        drop(recorded_consent);
        assert_eq!(*h.source_persisted.lock(), 1);

        let entries = h.live.run.engine.audit().export().unwrap();
        assert!(
            entries.iter().any(|entry| {
                entry.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
                    && entry.entry.actor
                        == goodfetch_protocol::audit::Actor::Person {
                            name: "alice".to_owned(),
                        }
                    && entry.entry.details["domain"] == json!("consent.test")
                    && entry.entry.details["answer"] == json!("accepted_by_person")
            }),
            "expected person-attributed consent_wall_accepted Audit entry: {entries:?}"
        );

        h.finish().await;
    });
}

/// Regression for R3 Disp B2: when accepting a consent wall immediately
/// triggers a main-frame navigation (`binding_called(person_answer)` followed
/// immediately by `Page.frameNavigated`), `called()` captures `(person, before)`
/// inline before `react_navigated` clears `control_snapshot`, so the exact
/// consent diff is recorded as verified instead of marking scope unconfirmed.
#[test]
fn person_consent_answer_captures_baseline_inline_before_immediate_navigation() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let (_control_tx, control_rx) = watch::channel(Some("alice".to_owned()));
        let mut h = Harness::start_with_control_holder(&env, control_rx).await;
        h.assert_no_command().await;

        start_main_frame_with_control_snapshot(
            &mut h,
            "loader-wall",
            WALL_URL,
            91,
            vec![consent_cookie("session_auth", "consent.test")],
            origin_storage_value("https://consent.test", &[("auth_token", "keep-me")]),
        )
        .await;

        // Deliver `person_answer` and the accept-triggered main-frame
        // navigation back-to-back in one batch.
        h.played
            .send(&[
                binding_called(
                    91,
                    &json!({
                        "kind": "person_answer",
                        "url": WALL_URL,
                        "answer": "accepted",
                        "rule": "heuristic",
                    }),
                ),
                frame_navigated("loader-article", "https://consent.test/article"),
            ])
            .await;

        // Both the spawned `record_person_consent_answer` post-snapshot and
        // `begin("loader-article")` run concurrently; answer CDP commands as
        // they arrive until the Audit entry is recorded.
        let mut get_cookies_count = 0usize;
        for _ in 0..200 {
            let has_audit = h
                .live
                .run
                .engine
                .audit()
                .export()
                .unwrap()
                .iter()
                .any(|entry| {
                    entry.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
                });
            if has_audit {
                break;
            }
            tokio::select! {
                biased;
                cmd = h.played.command() => {
                    match cmd["method"].as_str().unwrap_or("") {
                        "Storage.getCookies" => {
                            get_cookies_count += 1;
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({
                                        "cookies": [
                                            consent_cookie("session_auth", "consent.test"),
                                            consent_cookie("person_consent_ok", "consent.test"),
                                        ]
                                    }),
                                )])
                                .await;
                        }
                        "Page.createIsolatedWorld" => {
                            h.played
                                .send(&[replay::answer(&cmd, json!({ "executionContextId": 92 }))])
                                .await;
                        }
                        "Runtime.addBinding" => {
                            h.played.send(&[replay::answer(&cmd, json!({}))]).await;
                        }
                        "Runtime.callFunctionOn" => {
                            let decl = cmd["params"]["functionDeclaration"].as_str().unwrap_or("");
                            let answer = if decl.starts_with("function start(") {
                                json!({ "result": { "type": "string", "value": "started" } })
                            } else {
                                origin_storage_value(
                                    "https://consent.test",
                                    &[("auth_token", "keep-me"), ("consent_ok", "1")],
                                )
                            };
                            h.played.send(&[replay::answer(&cmd, answer)]).await;
                        }
                        other => panic!("unexpected CDP command during accept+navigation: {other} ({cmd})"),
                    }
                }
                () = &mut h.engine => panic!("engine ended unexpectedly"),
                () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
                () = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
        }

        assert!(
            get_cookies_count >= 1,
            "expected post-answer Storage.getCookies to run using inline-captured baseline"
        );
        let recorded_consent = h.accepted_consent.lock().await;
        assert!(
            recorded_consent.is_verified("consent.test")
                && !recorded_consent.has_unconfirmed_scope(),
            "inline baseline capture must prevent accept-triggered navigation from marking scope unconfirmed"
        );
        let (_, items) = recorded_consent
            .iter()
            .find(|(domain, _)| *domain == "consent.test")
            .expect("expected recorded consent items for consent.test");
        assert_eq!(
            items.cookies,
            std::collections::BTreeSet::from([(
                "consent.test".to_owned(),
                "/".to_owned(),
                "person_consent_ok".to_owned(),
            )]),
            "only consent-set cookie person_consent_ok must be recorded: {items:?}"
        );
        assert_eq!(
            items.storage,
            std::collections::BTreeSet::from([(
                "https://consent.test".to_owned(),
                "consent_ok".to_owned(),
            )]),
            "only consent-set storage consent_ok must be recorded: {items:?}"
        );
        drop(recorded_consent);
        assert_eq!(*h.source_persisted.lock(), 1);

        let entries = h.live.run.engine.audit().export().unwrap();
        assert!(
            entries.iter().any(|entry| {
                entry.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
                    && entry.entry.actor
                        == goodfetch_protocol::audit::Actor::Person {
                            name: "alice".to_owned(),
                        }
                    && entry.entry.details["domain"] == json!("consent.test")
                    && entry.entry.details["session_id"] == json!(h.session_id.0)
                    && entry.entry.details["answer"] == json!("accepted_by_person")
            }),
            "expected person-attributed consent_wall_accepted Audit entry: {entries:?}"
        );

        h.finish().await;
    });
}

/// Regression for R3 Disp B2: when a person clicks Accept and immediately hands
/// back Live view control (`control_tx.send_replace(None)`),
/// `apply_control_change(false)` marks `control_snapshot.active = false`
/// instead of discarding `state`/`holder`, so the in-flight `person_answer`
/// still records the exact verified diff AND attributes the Audit entry to
/// `Actor::Person` (with `grant_id`) instead of `Actor::Engine`.
#[test]
fn person_consent_answer_preserves_person_and_baseline_on_immediate_control_release() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let (control_tx, control_rx) = watch::channel(Some("grant:g-42".to_owned()));
        let mut h = Harness::start_with_control_holder(&env, control_rx).await;
        h.assert_no_command().await;

        start_main_frame_with_control_snapshot(
            &mut h,
            "loader-release",
            WALL_URL,
            91,
            vec![consent_cookie("session_auth", "consent.test")],
            origin_storage_value("https://consent.test", &[("auth_token", "keep-me")]),
        )
        .await;

        // Person clicks Accept and immediately releases Live view control.
        h.played
            .send(&[binding_called(
                91,
                &json!({
                    "kind": "person_answer",
                    "url": WALL_URL,
                    "answer": "accepted",
                    "rule": "heuristic",
                }),
            )])
            .await;
        control_tx.send_replace(None);

        let mut saw_set_control_false = false;
        let mut saw_post_cookies = false;
        for _ in 0..200 {
            let has_audit = h
                .live
                .run
                .engine
                .audit()
                .export()
                .unwrap()
                .iter()
                .any(|entry| {
                    entry.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
                });
            if has_audit && saw_set_control_false {
                break;
            }
            tokio::select! {
                biased;
                cmd = h.played.command() => {
                    match cmd["method"].as_str().unwrap_or("") {
                        "Storage.getCookies" => {
                            saw_post_cookies = true;
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({
                                        "cookies": [
                                            consent_cookie("session_auth", "consent.test"),
                                            consent_cookie("person_consent_ok", "consent.test"),
                                        ]
                                    }),
                                )])
                                .await;
                        }
                        "Runtime.callFunctionOn" => {
                            let decl = cmd["params"]["functionDeclaration"].as_str().unwrap_or("");
                            let answer = if decl.starts_with("function setControl(") {
                                assert_eq!(
                                    cmd["params"]["arguments"][0]["value"]["held"],
                                    json!(false)
                                );
                                saw_set_control_false = true;
                                json!({ "result": { "type": "string", "value": "resumed" } })
                            } else {
                                origin_storage_value(
                                    "https://consent.test",
                                    &[("auth_token", "keep-me"), ("consent_ok", "1")],
                                )
                            };
                            h.played.send(&[replay::answer(&cmd, answer)]).await;
                        }
                        other => panic!("unexpected CDP command during accept+release: {other} ({cmd})"),
                    }
                }
                () = &mut h.engine => panic!("engine ended unexpectedly"),
                () = &mut h.connection => panic!("CDP connection ended unexpectedly"),
                () = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
        }

        assert!(saw_set_control_false, "expected SET_CONTROL(held: false)");
        assert!(
            saw_post_cookies,
            "expected post-answer Storage.getCookies to run after immediate control release"
        );

        let recorded_consent = h.accepted_consent.lock().await;
        assert!(
            recorded_consent.is_verified("consent.test")
                && !recorded_consent.has_unconfirmed_scope(),
            "immediate control release must not drop baseline or mark scope unconfirmed"
        );
        let (_, items) = recorded_consent
            .iter()
            .find(|(domain, _)| *domain == "consent.test")
            .expect("expected recorded consent items for consent.test");
        assert_eq!(
            items.cookies,
            std::collections::BTreeSet::from([(
                "consent.test".to_owned(),
                "/".to_owned(),
                "person_consent_ok".to_owned(),
            )]),
            "only consent-set cookie person_consent_ok must be recorded: {items:?}"
        );
        assert_eq!(
            items.storage,
            std::collections::BTreeSet::from([(
                "https://consent.test".to_owned(),
                "consent_ok".to_owned(),
            )]),
            "only consent-set storage consent_ok must be recorded: {items:?}"
        );
        drop(recorded_consent);
        assert_eq!(*h.source_persisted.lock(), 1);

        let entries = h.live.run.engine.audit().export().unwrap();
        assert!(
            entries.iter().any(|entry| {
                entry.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
                    && entry.entry.actor
                        == goodfetch_protocol::audit::Actor::Person {
                            name: "grant:g-42".to_owned(),
                        }
                    && entry.entry.details["domain"] == json!("consent.test")
                    && entry.entry.details["session_id"] == json!(h.session_id.0)
                    && entry.entry.details["answer"] == json!("accepted_by_person")
                    && entry.entry.details["grant_id"] == json!("g-42")
            }),
            "expected Actor::Person with grant_id on consent_wall_accepted Audit entry: {entries:?}"
        );

        // Retaking control on the same document after release (`!snap.active`)
        // must refresh the baseline snapshot before `SET_CONTROL(held: true)`.
        control_tx.send_replace(Some("bob".to_owned()));
        answer_snapshot_commands(
            &mut h,
            vec![
                consent_cookie("session_auth", "consent.test"),
                consent_cookie("person_consent_ok", "consent.test"),
            ],
            origin_storage_value(
                "https://consent.test",
                &[("auth_token", "keep-me"), ("consent_ok", "1")],
            ),
        )
        .await;
        let retake = h.next_command().await;
        assert_eq!(retake["method"], "Runtime.callFunctionOn");
        assert_eq!(retake["params"]["arguments"][0]["value"]["held"], json!(true));
        h.played
            .send(&[replay::answer(
                &retake,
                json!({ "result": { "type": "string", "value": "paused" } }),
            )])
            .await;

        h.finish().await;
    });
}

/// Builds a child-frame `Page.frameNavigated` event under `parent_id`.
fn child_frame_navigated(frame_id: &str, parent_id: &str, loader: &str, url: &str) -> Value {
    replay::event(
        "Page.frameNavigated",
        json!({
            "frame": {
                "id": frame_id,
                "parentId": parent_id,
                "loaderId": loader,
                "url": url,
                "domainAndRegistry": "consent.test",
                "securityOrigin": "https://consent.test",
                "mimeType": "text/html",
                "secureContextType": "Secure",
                "crossOriginIsolatedContextType": "NotIsolated",
                "gatedAPIFeatures": [],
            },
            "type": "Navigation",
        }),
    )
}

/// Regression for R4 B1: when `apply_control_change(true)`'s baseline snapshot
/// fails during `begin()`'s `Runtime.addBinding`, it still commits an active
/// `ControlSnapshot { state: None, active: true }` for the load so `begin()`
/// does NOT capture a post-accept baseline (preventing a silent verified empty
/// diff), and the person's acceptance fails closed (`mark_scope_unconfirmed`)
/// while preserving `Actor::Person` and `grant_id`.
#[test]
fn person_consent_answer_fails_closed_without_resnapshotting_when_apply_control_snapshot_fails() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let (control_tx, control_rx) = watch::channel(None);
        let mut h = Harness::start_with_control_holder(&env, control_rx).await;

        // 1. Navigate main frame with control unheld; pause `begin()` at
        //    `Runtime.addBinding` after context 91 is registered.
        h.played
            .send(&[frame_navigated("loader-fail-race", WALL_URL)])
            .await;
        let create = h.next_command().await;
        assert_eq!(create["method"], "Page.createIsolatedWorld");
        h.played
            .send(&[replay::answer(&create, json!({ "executionContextId": 91 }))])
            .await;
        let bind = h.next_command().await;
        assert_eq!(bind["method"], "Runtime.addBinding");

        // 2. Person takes control while `begin()` is awaiting `Runtime.addBinding`,
        //    and `apply_control_change(true)`'s baseline snapshot fails over CDP.
        control_tx.send_replace(Some("grant:g-99".to_owned()));
        let pre_cookies = h.next_command().await;
        assert_eq!(pre_cookies["method"], "Storage.getCookies");
        h.played
            .send(&[json!({
                "id": pre_cookies["id"],
                "error": { "code": -32000, "message": "storage unavailable" },
            })])
            .await;

        // `apply_control_change(true)` commits `state: None, active: true` and
        // sends `SET_CONTROL(held: true)` to context 91.
        let set_control = h.next_command().await;
        assert_eq!(set_control["method"], "Runtime.callFunctionOn");
        assert_eq!(set_control["params"]["executionContextId"], 91);
        assert_eq!(
            set_control["params"]["arguments"][0]["value"]["held"],
            json!(true)
        );
        h.played
            .send(&[replay::answer(
                &set_control,
                json!({ "result": { "type": "string", "value": "paused" } }),
            )])
            .await;

        // 3. `Runtime.addBinding` completes: `begin()` must see the active
        //    `state: None` snapshot for `loader-fail-race`, emit NO second
        //    snapshot, and go straight to `START(control_held: true)`.
        h.played.send(&[replay::answer(&bind, json!({}))]).await;
        let start_cmd = h.next_command().await;
        assert_eq!(start_cmd["method"], "Runtime.callFunctionOn");
        assert!(
            start_cmd["params"]["functionDeclaration"]
                .as_str()
                .is_some_and(|src| src.starts_with("function start(")),
            "begin() must not re-snapshot after a failed active apply_control_change snapshot: {start_cmd}"
        );
        assert_eq!(
            start_cmd["params"]["arguments"][0]["value"]["control_held"],
            json!(true)
        );
        h.played
            .send(&[replay::answer(
                &start_cmd,
                json!({ "result": { "type": "string", "value": "started" } }),
            )])
            .await;

        // 4. Flushed `person_answer` fails closed without running a post-snapshot
        //    and preserves `Actor::Person` + `grant_id`.
        h.played
            .send(&[binding_called(
                91,
                &json!({
                    "kind": "person_answer",
                    "url": WALL_URL,
                    "answer": "accepted",
                    "rule": "heuristic",
                }),
            )])
            .await;

        await_person_consent_audit(&mut h).await;
        h.assert_no_command().await;

        let recorded_consent = h.accepted_consent.lock().await;
        assert!(recorded_consent.is_empty());
        assert!(
            !recorded_consent.is_verified("consent.test")
                && recorded_consent.has_unconfirmed_scope()
                && recorded_consent
                    .unconfirmed_domains()
                    .contains("consent.test"),
            "failed baseline must keep consent.test scope unconfirmed"
        );
        drop(recorded_consent);
        assert_eq!(*h.source_persisted.lock(), 1);

        let entries = h.live.run.engine.audit().export().unwrap();
        assert!(
            entries.iter().any(|entry| {
                entry.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
                    && entry.entry.actor
                        == goodfetch_protocol::audit::Actor::Person {
                            name: "grant:g-99".to_owned(),
                        }
                    && entry.entry.details["domain"] == json!("consent.test")
                    && entry.entry.details["grant_id"] == json!("g-99")
            }),
            "expected Actor::Person with grant_id after failed baseline: {entries:?}"
        );

        h.finish().await;
    });
}

/// Regression for R4 B1 (immediate release after failed baseline) and R4 N2:
/// when baseline capture fails (`state: None`) and the person clicks Accept and
/// immediately releases Live view control, the retained inactive
/// `ControlSnapshot` still preserves `Actor::Person` + `grant_id` while failing
/// closed via `mark_scope_unconfirmed`.
#[test]
fn person_consent_answer_preserves_person_on_failed_baseline_and_immediate_release() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let (control_tx, control_rx) = watch::channel(Some("grant:g-42".to_owned()));
        let mut h = Harness::start_with_control_holder(&env, control_rx).await;
        h.assert_no_command().await;

        h.played
            .send(&[frame_navigated("loader-fail-release", WALL_URL)])
            .await;
        let create = h.next_command().await;
        assert_eq!(create["method"], "Page.createIsolatedWorld");
        h.played
            .send(&[replay::answer(&create, json!({ "executionContextId": 91 }))])
            .await;
        let bind = h.next_command().await;
        assert_eq!(bind["method"], "Runtime.addBinding");
        h.played.send(&[replay::answer(&bind, json!({}))]).await;

        // Fail `begin()`'s baseline snapshot.
        let pre_cookies = h.next_command().await;
        assert_eq!(pre_cookies["method"], "Storage.getCookies");
        h.played
            .send(&[json!({
                "id": pre_cookies["id"],
                "error": { "code": -32000, "message": "storage unavailable" },
            })])
            .await;

        let start_cmd = h.next_command().await;
        assert_eq!(start_cmd["method"], "Runtime.callFunctionOn");
        assert_eq!(
            start_cmd["params"]["arguments"][0]["value"]["control_held"],
            json!(true)
        );
        h.played
            .send(&[replay::answer(
                &start_cmd,
                json!({ "result": { "type": "string", "value": "started" } }),
            )])
            .await;

        // Person releases control immediately, then the in-flight `person_answer`
        // arrives after `apply_control_change(false)` marks `snap.active = false`.
        control_tx.send_replace(None);
        let release_cmd = h.next_command().await;
        assert_eq!(release_cmd["method"], "Runtime.callFunctionOn");
        assert_eq!(
            release_cmd["params"]["arguments"][0]["value"]["held"],
            json!(false)
        );
        h.played
            .send(&[replay::answer(
                &release_cmd,
                json!({ "result": { "type": "string", "value": "resumed" } }),
            )])
            .await;

        h.played
            .send(&[binding_called(
                91,
                &json!({
                    "kind": "person_answer",
                    "url": WALL_URL,
                    "answer": "accepted",
                    "rule": "heuristic",
                }),
            )])
            .await;

        await_person_consent_audit(&mut h).await;
        h.assert_no_command().await;

        let recorded_consent = h.accepted_consent.lock().await;
        assert!(recorded_consent.is_empty());
        assert!(
            !recorded_consent.is_verified("consent.test")
                && recorded_consent.has_unconfirmed_scope()
                && recorded_consent
                    .unconfirmed_domains()
                    .contains("consent.test"),
            "failed baseline + immediate release must keep consent.test scope unconfirmed"
        );
        drop(recorded_consent);

        let entries = h.live.run.engine.audit().export().unwrap();
        assert!(
            entries.iter().any(|entry| {
                entry.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
                    && entry.entry.actor
                        == goodfetch_protocol::audit::Actor::Person {
                            name: "grant:g-42".to_owned(),
                        }
                    && entry.entry.details["domain"] == json!("consent.test")
                    && entry.entry.details["grant_id"] == json!("g-42")
            }),
            "failed baseline + immediate release must preserve Actor::Person and grant_id: {entries:?}"
        );

        h.finish().await;
    });
}

/// Regression for R4 B2 (mid-snapshot navigation): when the main frame
/// navigates from `loader-1` to `loader-2` while `apply_control_change(true)`'s
/// baseline snapshot for `loader-1` is in flight, `apply_control_change(true)`
/// must NOT send `SET_CONTROL(held: true)` to `loader-2`'s context without a
/// committed baseline; `begin(loader-2)` captures `loader-2`'s clean baseline
/// before `START(control_held: true)`.
#[test]
fn apply_control_change_skips_set_control_when_main_navigates_mid_snapshot() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let (control_tx, control_rx) = watch::channel(None);
        let mut h = Harness::start_with_control_holder(&env, control_rx).await;

        // 1. Start `loader-1` while control is not held.
        h.played
            .send(&[frame_navigated("loader-1", "https://consent.test/first")])
            .await;
        let create_1 = h.next_command().await;
        assert_eq!(create_1["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create_1, 91).await;

        // 2. Person takes control: `apply_control_change(true)` starts
        //    snapshotting `loader-1`; hold `Storage.getCookies`.
        control_tx.send_replace(Some("alice".to_owned()));
        let cookies_1 = h.next_command().await;
        assert_eq!(cookies_1["method"], "Storage.getCookies");

        // 3. While `loader-1`'s snapshot is in flight, main frame navigates to
        //    `loader-2`; `begin(loader-2)` creates context 92 and pauses on
        //    `Runtime.addBinding`.
        h.played
            .send(&[frame_navigated("loader-2", WALL_URL)])
            .await;
        let create_2 = h.next_command().await;
        assert_eq!(create_2["method"], "Page.createIsolatedWorld");
        h.played
            .send(&[replay::answer(
                &create_2,
                json!({ "executionContextId": 92 }),
            )])
            .await;
        let bind_2 = h.next_command().await;
        assert_eq!(bind_2["method"], "Runtime.addBinding");

        // 4. Finish `loader-1`'s in-flight snapshot: `same_document` is false,
        //    so `apply_control_change(true)` must NOT send `SET_CONTROL(true)`
        //    to context 92.
        h.played
            .send(&[replay::answer(&cookies_1, json!({ "cookies": [] }))])
            .await;
        let storage_1 = h.next_command().await;
        assert_eq!(storage_1["method"], "Runtime.callFunctionOn");
        h.played
            .send(&[replay::answer(
                &storage_1,
                origin_storage_value("https://consent.test", &[]),
            )])
            .await;
        h.assert_no_command().await;

        // 5. Complete `Runtime.addBinding` for `loader-2`: `begin(loader-2)`
        //    captures the clean baseline for `loader-2` before `START`.
        h.played.send(&[replay::answer(&bind_2, json!({}))]).await;
        answer_snapshot_commands(
            &mut h,
            vec![consent_cookie("session_auth", "consent.test")],
            origin_storage_value("https://consent.test", &[("auth_token", "keep-me")]),
        )
        .await;
        let start_2 = h.next_command().await;
        assert_eq!(start_2["method"], "Runtime.callFunctionOn");
        assert_eq!(start_2["params"]["executionContextId"], 92);
        assert_eq!(
            start_2["params"]["arguments"][0]["value"]["control_held"],
            json!(true)
        );
        h.played
            .send(&[replay::answer(
                &start_2,
                json!({ "result": { "type": "string", "value": "started" } }),
            )])
            .await;

        // 6. Person accepts on `loader-2`: exact consent diff is verified.
        h.played
            .send(&[binding_called(
                92,
                &json!({
                    "kind": "person_answer",
                    "url": WALL_URL,
                    "answer": "accepted",
                    "rule": "heuristic",
                }),
            )])
            .await;
        answer_snapshot_commands(
            &mut h,
            vec![
                consent_cookie("session_auth", "consent.test"),
                consent_cookie("person_consent_ok", "consent.test"),
            ],
            origin_storage_value(
                "https://consent.test",
                &[("auth_token", "keep-me"), ("consent_ok", "1")],
            ),
        )
        .await;

        await_person_consent_audit(&mut h).await;

        let recorded_consent = h.accepted_consent.lock().await;
        assert!(
            recorded_consent.is_verified("consent.test")
                && !recorded_consent.has_unconfirmed_scope(),
            "expected verified consent diff on loader-2"
        );
        let (_, items) = recorded_consent
            .iter()
            .find(|(domain, _)| *domain == "consent.test")
            .expect("expected recorded consent items for consent.test");
        assert_eq!(
            items.cookies,
            std::collections::BTreeSet::from([(
                "consent.test".to_owned(),
                "/".to_owned(),
                "person_consent_ok".to_owned(),
            )])
        );
        assert_eq!(
            items.storage,
            std::collections::BTreeSet::from([(
                "https://consent.test".to_owned(),
                "consent_ok".to_owned(),
            )])
        );
        drop(recorded_consent);

        h.finish().await;
    });
}

/// Regression for R4 B2 (live subframe while main frame `context == None`):
/// when a child iframe completes `begin()` before the main frame creates its
/// guard world and a person then takes Live view control,
/// `apply_control_change(true)` must capture and commit `ControlSnapshot` for
/// the main navigation BEFORE sending `SET_CONTROL(held: true)` to the
/// subframe.
#[test]
fn apply_control_change_captures_baseline_before_notifying_subframe_when_main_context_not_ready() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let (control_tx, control_rx) = watch::channel(None);
        let mut h = Harness::start_with_control_holder(&env, control_rx).await;

        // 1. Main frame navigates and pauses on `Page.createIsolatedWorld`
        //    so `main_frame_document()` has `context == None`.
        h.played
            .send(&[frame_navigated("loader-main", WALL_URL)])
            .await;
        let create_main = h.next_command().await;
        assert_eq!(create_main["method"], "Page.createIsolatedWorld");
        assert_eq!(create_main["params"]["frameId"], FRAME);

        // 2. Child iframe finishes `begin()` with `control_held: false`.
        h.played
            .send(&[child_frame_navigated(
                "subframe-1",
                FRAME,
                "loader-sub",
                "https://consent.test/sub",
            )])
            .await;
        let create_sub = h.next_command().await;
        assert_eq!(create_sub["method"], "Page.createIsolatedWorld");
        assert_eq!(create_sub["params"]["frameId"], "subframe-1");
        h.played
            .send(&[replay::answer(
                &create_sub,
                json!({ "executionContextId": 92 }),
            )])
            .await;
        let bind_sub = h.next_command().await;
        assert_eq!(bind_sub["method"], "Runtime.addBinding");
        h.played.send(&[replay::answer(&bind_sub, json!({}))]).await;
        let start_sub = h.next_command().await;
        assert_eq!(start_sub["method"], "Runtime.callFunctionOn");
        assert_eq!(start_sub["params"]["executionContextId"], 92);
        assert_eq!(
            start_sub["params"]["arguments"][0]["value"]["control_held"],
            json!(false)
        );
        h.played
            .send(&[replay::answer(
                &start_sub,
                json!({ "result": { "type": "string", "value": "started" } }),
            )])
            .await;

        // 3. Person takes control while main frame still has no context:
        //    `apply_control_change(true)` must capture baseline (starting with
        //    `Storage.getCookies` and coalescing on `create_main`), NOT send
        //    `SET_CONTROL(true)` to subframe context 92 ahead of the baseline.
        control_tx.send_replace(Some("alice".to_owned()));
        let pre_cookies = h.next_command().await;
        assert_eq!(
            pre_cookies["method"], "Storage.getCookies",
            "must capture baseline before sending SET_CONTROL(true) to subframe 92: {pre_cookies}"
        );
        h.played
            .send(&[replay::answer(
                &pre_cookies,
                json!({ "cookies": [consent_cookie("session_auth", "consent.test")] }),
            )])
            .await;
        h.assert_no_command().await;

        // 4. Complete `create_main`: hold `begin(main)`'s `Runtime.addBinding`
        //    until `apply_control_change(true)` finishes reading storage and
        //    sends `SET_CONTROL(true)` to subframe 92.
        h.played
            .send(&[replay::answer(
                &create_main,
                json!({ "executionContextId": 91 }),
            )])
            .await;

        let mut baseline_storage_done = false;
        let mut saw_sub_set_control = false;
        let mut pending_bind_main: Option<Value> = None;
        while !saw_sub_set_control {
            let cmd = h.next_command().await;
            match cmd["method"].as_str().unwrap_or("") {
                "Runtime.addBinding" => {
                    pending_bind_main = Some(cmd);
                }
                "Runtime.callFunctionOn" => {
                    let decl = cmd["params"]["functionDeclaration"].as_str().unwrap_or("");
                    if decl.starts_with("function setControl(") {
                        assert!(
                            baseline_storage_done,
                            "SET_CONTROL(true) must not be sent before baseline snapshot commits: {cmd}"
                        );
                        assert_eq!(cmd["params"]["arguments"][0]["value"]["held"], json!(true));
                        if cmd["params"]["executionContextId"] == 92 {
                            saw_sub_set_control = true;
                        }
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({ "result": { "type": "string", "value": "paused" } }),
                            )])
                            .await;
                    } else {
                        assert_eq!(cmd["params"]["executionContextId"], 91);
                        baseline_storage_done = true;
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                origin_storage_value(
                                    "https://consent.test",
                                    &[("auth_token", "keep-me")],
                                ),
                            )])
                            .await;
                    }
                }
                other => {
                    panic!("unexpected CDP command before subframe SET_CONTROL: {other} ({cmd})")
                }
            }
        }

        // Release `begin(main)`'s `Runtime.addBinding` (answering any main
        // `SET_CONTROL(true)` along the way) and verify `begin(main)` skips
        // duplicate snapshot and sends `START(true)`.
        let bind_main = loop {
            if let Some(cmd) = pending_bind_main.take() {
                break cmd;
            }
            let cmd = h.next_command().await;
            if cmd["method"] == "Runtime.addBinding" {
                break cmd;
            }
            assert_eq!(
                cmd["method"], "Runtime.callFunctionOn",
                "expected Runtime.addBinding or main SET_CONTROL(true): {cmd}"
            );
            let decl = cmd["params"]["functionDeclaration"].as_str().unwrap_or("");
            assert!(
                decl.starts_with("function setControl("),
                "expected main SET_CONTROL(true), got: {cmd}"
            );
            assert_eq!(cmd["params"]["arguments"][0]["value"]["held"], json!(true));
            h.played
                .send(&[replay::answer(
                    &cmd,
                    json!({ "result": { "type": "string", "value": "paused" } }),
                )])
                .await;
        };
        assert_eq!(bind_main["method"], "Runtime.addBinding");
        h.played
            .send(&[replay::answer(&bind_main, json!({}))])
            .await;

        let mut saw_main_start = false;
        while !saw_main_start {
            let cmd = h.next_command().await;
            assert_eq!(
                cmd["method"], "Runtime.callFunctionOn",
                "begin(main) must not re-snapshot once apply_control_change committed baseline: {cmd}"
            );
            let decl = cmd["params"]["functionDeclaration"].as_str().unwrap_or("");
            if decl.starts_with("function setControl(") {
                h.played
                    .send(&[replay::answer(
                        &cmd,
                        json!({ "result": { "type": "string", "value": "paused" } }),
                    )])
                    .await;
            } else {
                assert!(decl.starts_with("function start("), "expected START: {cmd}");
                assert_eq!(cmd["params"]["executionContextId"], 91);
                assert_eq!(
                    cmd["params"]["arguments"][0]["value"]["control_held"],
                    json!(true)
                );
                saw_main_start = true;
                h.played
                    .send(&[replay::answer(
                        &cmd,
                        json!({ "result": { "type": "string", "value": "started" } }),
                    )])
                    .await;
            }
        }

        // 5. Person accepts inside subframe 92: diff against the clean baseline
        //    is verified instead of unconfirmed or empty.
        h.played
            .send(&[binding_called(
                92,
                &json!({
                    "kind": "person_answer",
                    "url": WALL_URL,
                    "answer": "accepted",
                    "rule": "heuristic",
                }),
            )])
            .await;
        answer_snapshot_commands(
            &mut h,
            vec![
                consent_cookie("session_auth", "consent.test"),
                consent_cookie("person_consent_ok", "consent.test"),
            ],
            origin_storage_value(
                "https://consent.test",
                &[("auth_token", "keep-me"), ("consent_ok", "1")],
            ),
        )
        .await;

        await_person_consent_audit(&mut h).await;

        let recorded_consent = h.accepted_consent.lock().await;
        assert!(
            recorded_consent.is_verified("consent.test")
                && !recorded_consent.has_unconfirmed_scope(),
            "subframe acceptance must verify against baseline captured before SET_CONTROL(true)"
        );
        let (_, items) = recorded_consent
            .iter()
            .find(|(domain, _)| *domain == "consent.test")
            .expect("expected recorded consent items for consent.test");
        assert_eq!(
            items.cookies,
            std::collections::BTreeSet::from([(
                "consent.test".to_owned(),
                "/".to_owned(),
                "person_consent_ok".to_owned(),
            )])
        );
        assert_eq!(
            items.storage,
            std::collections::BTreeSet::from([(
                "https://consent.test".to_owned(),
                "consent_ok".to_owned(),
            )])
        );
        drop(recorded_consent);

        h.finish().await;
    });
}

/// Regression for R4 B3: when Live view control is already held and a child
/// iframe's `begin()` finishes ahead of `begin(main)`, `begin(child)` commits
/// `ControlSnapshot` for the owning main-frame load BEFORE sending
/// `START(control_held: true)`, and `begin(main)` later reuses that active
/// snapshot without re-snapshotting post-accept state.
#[test]
fn subframe_begin_commits_control_snapshot_before_start_when_control_held() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let (_control_tx, control_rx) = watch::channel(Some("alice".to_owned()));
        let mut h = Harness::start_with_control_holder(&env, control_rx).await;
        h.assert_no_command().await;

        // 1. Main frame navigates while control is held; pause `begin(main)`
        //    at `Runtime.addBinding` after context 91 is created.
        h.played
            .send(&[frame_navigated("loader-main", WALL_URL)])
            .await;
        let create_main = h.next_command().await;
        assert_eq!(create_main["method"], "Page.createIsolatedWorld");
        h.played
            .send(&[replay::answer(
                &create_main,
                json!({ "executionContextId": 91 }),
            )])
            .await;
        let bind_main = h.next_command().await;
        assert_eq!(bind_main["method"], "Runtime.addBinding");

        // 2. Child iframe commits and runs `begin(child)` before `begin(main)`
        //    finishes: it must capture the clean baseline BEFORE `START(true)`.
        h.played
            .send(&[child_frame_navigated(
                "subframe-1",
                FRAME,
                "loader-sub",
                "https://consent.test/sub",
            )])
            .await;
        let create_sub = h.next_command().await;
        assert_eq!(create_sub["method"], "Page.createIsolatedWorld");
        assert_eq!(create_sub["params"]["frameId"], "subframe-1");
        h.played
            .send(&[replay::answer(
                &create_sub,
                json!({ "executionContextId": 92 }),
            )])
            .await;
        let bind_sub = h.next_command().await;
        assert_eq!(bind_sub["method"], "Runtime.addBinding");
        h.played.send(&[replay::answer(&bind_sub, json!({}))]).await;

        answer_snapshot_commands(
            &mut h,
            vec![consent_cookie("session_auth", "consent.test")],
            origin_storage_value("https://consent.test", &[("auth_token", "keep-me")]),
        )
        .await;

        let start_sub = h.next_command().await;
        assert_eq!(start_sub["method"], "Runtime.callFunctionOn");
        assert_eq!(start_sub["params"]["executionContextId"], 92);
        assert!(
            start_sub["params"]["functionDeclaration"]
                .as_str()
                .is_some_and(|src| src.starts_with("function start(")),
            "expected START on subframe 92 after baseline snapshot: {start_sub}"
        );
        assert_eq!(
            start_sub["params"]["arguments"][0]["value"]["control_held"],
            json!(true)
        );
        h.played
            .send(&[replay::answer(
                &start_sub,
                json!({ "result": { "type": "string", "value": "started" } }),
            )])
            .await;

        // 3. `begin(main)` now completes `Runtime.addBinding`: it must NOT
        //    re-snapshot (which could capture post-accept state) and must go
        //    straight to `START(control_held: true)`.
        h.played
            .send(&[replay::answer(&bind_main, json!({}))])
            .await;
        let start_main = h.next_command().await;
        assert_eq!(start_main["method"], "Runtime.callFunctionOn");
        assert_eq!(start_main["params"]["executionContextId"], 91);
        assert!(
            start_main["params"]["functionDeclaration"]
                .as_str()
                .is_some_and(|src| src.starts_with("function start(")),
            "begin(main) must reuse subframe-committed ControlSnapshot without re-snapshotting: {start_main}"
        );
        assert_eq!(
            start_main["params"]["arguments"][0]["value"]["control_held"],
            json!(true)
        );
        h.played
            .send(&[replay::answer(
                &start_main,
                json!({ "result": { "type": "string", "value": "started" } }),
            )])
            .await;

        // 4. Person accepts in subframe 92: diff against the pre-accept
        //    baseline is verified with only consent-set items recorded.
        h.played
            .send(&[binding_called(
                92,
                &json!({
                    "kind": "person_answer",
                    "url": WALL_URL,
                    "answer": "accepted",
                    "rule": "heuristic",
                }),
            )])
            .await;
        answer_snapshot_commands(
            &mut h,
            vec![
                consent_cookie("session_auth", "consent.test"),
                consent_cookie("person_consent_ok", "consent.test"),
            ],
            origin_storage_value(
                "https://consent.test",
                &[("auth_token", "keep-me"), ("consent_ok", "1")],
            ),
        )
        .await;

        await_person_consent_audit(&mut h).await;

        let recorded_consent = h.accepted_consent.lock().await;
        assert!(
            recorded_consent.is_verified("consent.test")
                && !recorded_consent.has_unconfirmed_scope(),
            "subframe acceptance must verify against subframe-committed baseline"
        );
        let (_, items) = recorded_consent
            .iter()
            .find(|(domain, _)| *domain == "consent.test")
            .expect("expected recorded consent items for consent.test");
        assert_eq!(
            items.cookies,
            std::collections::BTreeSet::from([(
                "consent.test".to_owned(),
                "/".to_owned(),
                "person_consent_ok".to_owned(),
            )])
        );
        assert_eq!(
            items.storage,
            std::collections::BTreeSet::from([(
                "https://consent.test".to_owned(),
                "consent_ok".to_owned(),
            )])
        );
        drop(recorded_consent);

        let entries = h.live.run.engine.audit().export().unwrap();
        assert!(
            entries.iter().any(|entry| {
                entry.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
                    && entry.entry.actor
                        == goodfetch_protocol::audit::Actor::Person {
                            name: "alice".to_owned(),
                        }
                    && entry.entry.details["domain"] == json!("consent.test")
                    && entry.entry.details["answer"] == json!("accepted_by_person")
            }),
            "expected person-attributed consent_wall_accepted Audit entry: {entries:?}"
        );

        h.finish().await;
    });
}

/// Regression for R5 B1: when `START` hits `Refusal::PageNotActive` and
/// suspends on `Runtime.getIsolateId` inside `driver.retry_when_active`, a
/// concurrent control takeover (Case A) or release (Case B) sends
/// `SET_CONTROL` with strictly higher `seq > s1 >= 1`, and the retried `START`
/// preserves its older `control_seq == s1 < s2` so `runner.js` discards the
/// stale `control_held` value.
#[test]
fn start_page_not_active_retry_preserves_monotonic_control_seq_across_takeover_and_release() {
    runtime().block_on(async {
        // Case A: takeover overtakes `START(control_held: false, control_seq: s1)`.
        {
            let env = TestEnv::new();
            let (control_tx, control_rx) = watch::channel(None);
            let mut h = Harness::start_with_control_holder(&env, control_rx).await;

            h.played
                .send(&[frame_navigated("loader-b1-takeover", WALL_URL)])
                .await;
            let create = h.next_command().await;
            assert_eq!(create["method"], "Page.createIsolatedWorld");
            h.played
                .send(&[replay::answer(&create, json!({ "executionContextId": 91 }))])
                .await;
            let bind = h.next_command().await;
            assert_eq!(bind["method"], "Runtime.addBinding");
            h.played.send(&[replay::answer(&bind, json!({}))]).await;

            let start_1 = h.next_command().await;
            assert_eq!(start_1["method"], "Runtime.callFunctionOn");
            assert!(
                start_1["params"]["functionDeclaration"]
                    .as_str()
                    .is_some_and(|src| src.starts_with("function start("))
            );
            assert_eq!(
                start_1["params"]["arguments"][0]["value"]["control_held"],
                json!(false)
            );
            let s1 = start_1["params"]["arguments"][0]["value"]["control_seq"]
                .as_u64()
                .expect("START must carry positive control_seq");
            assert!(s1 >= 1);

            // Refuse `START` with `Refusal::PageNotActive` and hold `Runtime.getIsolateId`.
            h.played
                .send(&[json!({
                    "id": start_1["id"],
                    "error": { "code": -32000, "message": "Not attached to an active page" },
                })])
                .await;
            let isolate_probe = h.next_command().await;
            assert_eq!(isolate_probe["method"], "Runtime.getIsolateId");

            // Takeover overtakes the suspended `START` retry.
            control_tx.send_replace(Some("alice".to_owned()));
            answer_snapshot_commands(
                &mut h,
                vec![consent_cookie("session_auth", "consent.test")],
                origin_storage_value("https://consent.test", &[("auth_token", "keep-me")]),
            )
            .await;
            let set_control = h.next_command().await;
            assert_eq!(set_control["method"], "Runtime.callFunctionOn");
            assert!(
                set_control["params"]["functionDeclaration"]
                    .as_str()
                    .is_some_and(|src| src.starts_with("function setControl("))
            );
            assert_eq!(
                set_control["params"]["arguments"][0]["value"]["held"],
                json!(true)
            );
            let s2 = set_control["params"]["arguments"][0]["value"]["seq"]
                .as_u64()
                .expect("SET_CONTROL must carry positive seq");
            assert!(s2 > s1, "takeover seq {s2} must exceed START seq {s1}");
            h.played
                .send(&[replay::answer(
                    &set_control,
                    json!({ "result": { "type": "string", "value": "paused" } }),
                )])
                .await;

            // Unblock `Runtime.getIsolateId`: retried `START` still carries `s1 < s2`.
            h.played
                .send(&[replay::answer(&isolate_probe, json!({ "id": "iso-a" }))])
                .await;
            let start_retry = h.next_command().await;
            assert_eq!(start_retry["method"], "Runtime.callFunctionOn");
            assert!(
                start_retry["params"]["functionDeclaration"]
                    .as_str()
                    .is_some_and(|src| src.starts_with("function start("))
            );
            assert_eq!(
                start_retry["params"]["arguments"][0]["value"]["control_held"],
                json!(false)
            );
            assert_eq!(
                start_retry["params"]["arguments"][0]["value"]["control_seq"],
                json!(s1)
            );
            h.played
                .send(&[replay::answer(
                    &start_retry,
                    json!({ "result": { "type": "string", "value": "started" } }),
                )])
                .await;

            h.finish().await;
        }

        // Case B: release overtakes `START(control_held: true, control_seq: s1)`.
        {
            let env = TestEnv::new();
            let (control_tx, control_rx) = watch::channel(Some("alice".to_owned()));
            let mut h = Harness::start_with_control_holder(&env, control_rx).await;
            h.assert_no_command().await;

            h.played
                .send(&[frame_navigated("loader-b1-release", WALL_URL)])
                .await;
            let create = h.next_command().await;
            assert_eq!(create["method"], "Page.createIsolatedWorld");
            h.played
                .send(&[replay::answer(&create, json!({ "executionContextId": 92 }))])
                .await;
            let bind = h.next_command().await;
            assert_eq!(bind["method"], "Runtime.addBinding");
            h.played.send(&[replay::answer(&bind, json!({}))]).await;
            answer_snapshot_commands(
                &mut h,
                vec![consent_cookie("session_auth", "consent.test")],
                origin_storage_value("https://consent.test", &[("auth_token", "keep-me")]),
            )
            .await;

            let start_1 = h.next_command().await;
            assert_eq!(start_1["method"], "Runtime.callFunctionOn");
            assert_eq!(
                start_1["params"]["arguments"][0]["value"]["control_held"],
                json!(true)
            );
            let s1 = start_1["params"]["arguments"][0]["value"]["control_seq"]
                .as_u64()
                .expect("START must carry positive control_seq");
            assert!(s1 >= 1);

            h.played
                .send(&[json!({
                    "id": start_1["id"],
                    "error": { "code": -32000, "message": "Not attached to an active page" },
                })])
                .await;
            let isolate_probe = h.next_command().await;
            assert_eq!(isolate_probe["method"], "Runtime.getIsolateId");

            control_tx.send_replace(None);
            let set_control = h.next_command().await;
            assert_eq!(set_control["method"], "Runtime.callFunctionOn");
            assert!(
                set_control["params"]["functionDeclaration"]
                    .as_str()
                    .is_some_and(|src| src.starts_with("function setControl("))
            );
            assert_eq!(
                set_control["params"]["arguments"][0]["value"]["held"],
                json!(false)
            );
            let s2 = set_control["params"]["arguments"][0]["value"]["seq"]
                .as_u64()
                .expect("SET_CONTROL(false) must carry positive seq");
            assert!(s2 > s1, "release seq {s2} must exceed START seq {s1}");
            h.played
                .send(&[replay::answer(
                    &set_control,
                    json!({ "result": { "type": "string", "value": "resumed" } }),
                )])
                .await;

            h.played
                .send(&[replay::answer(&isolate_probe, json!({ "id": "iso-b" }))])
                .await;
            let start_retry = h.next_command().await;
            assert_eq!(start_retry["method"], "Runtime.callFunctionOn");
            assert_eq!(
                start_retry["params"]["arguments"][0]["value"]["control_held"],
                json!(true)
            );
            assert_eq!(
                start_retry["params"]["arguments"][0]["value"]["control_seq"],
                json!(s1)
            );
            h.played
                .send(&[replay::answer(
                    &start_retry,
                    json!({ "result": { "type": "string", "value": "started" } }),
                )])
                .await;

            h.finish().await;
        }
    });
}

/// Regression for R5 B2: `react_navigated(main)` atomically resets
/// `ControlState` inside the `control_state -> frames` critical section before
/// `emit_flushed_failed().await`, so an OOPIF committing a fresh baseline for
/// `loader-main-2` is never wiped; `begin(main)` reuses the OOPIF's `s_oopif`
/// without re-snapshotting, and the OOPIF's `person_answer` verifies cleanly.
#[test]
fn react_navigated_main_does_not_wipe_oopif_committed_control_snapshot_for_new_navigation() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let (_control_tx, control_rx) = watch::channel(Some("alice".to_owned()));
        let mut h = Harness::start_with_control_holder(&env, control_rx).await;
        h.assert_no_command().await;

        // 1. Main `nav_1` starts under control, attach OOPIF on `nav_1`, and
        //    leave a pending witnessed `Action::Failed` so `react_navigated`
        //    on `loader-main-2` awaits `emit_flushed_failed().await`.
        start_main_frame_with_control_snapshot(
            &mut h,
            "loader-main-1",
            "https://consent.test/first",
            91,
            vec![],
            origin_storage_value("https://consent.test", &[]),
        )
        .await;
        attach_and_start_oopif(
            &mut h,
            "oopif-sess-1",
            "oopif-frame-1",
            "loader-oopif-1",
            "https://consent.test/oopif-1",
            201,
        )
        .await;
        let nav_1 =
            crate::navigation_provenance::NavigationKey::new(h.page_id.clone(), "loader-main-1");
        h.live.run.navigation_provenance.record_witness(
            &nav_1,
            crate::navigation_provenance::RunnerInterventionWitness::DeliveredInput {
                frame_id: FRAME.to_owned(),
            },
        );
        h.played
            .send(&[
                binding_called(
                    91,
                    &json!({
                        "kind": "outcome",
                        "url": "https://consent.test/first",
                        "action": "failed",
                        "rule": "heuristic",
                        "verified": false,
                    }),
                ),
                binding_called(91, &json!({ "kind": "sheet", "id": 101, "text": "" })),
            ])
            .await;
        // Wait for the probe sheet `ANSWER` to guarantee `Outcome(Failed)` was recorded.
        loop {
            let cmd = h.next_command().await;
            let is_probe = cmd["method"] == "Runtime.callFunctionOn"
                && cmd["params"]["arguments"][0]["value"]["id"] == json!(101);
            h.played
                .send(&[replay::answer(
                    &cmd,
                    json!({ "result": { "type": "boolean", "value": true } }),
                )])
                .await;
            if is_probe {
                break;
            }
        }

        // 2. Navigate main to `loader-main-2` and OOPIF to `loader-oopif-2`
        //    together. Hold `begin(main)` on `Runtime.addBinding` so the OOPIF
        //    commits `loader-main-2`'s clean baseline `S0` first.
        let oopif_nav_2 = session_event(
            "oopif-sess-1",
            "Page.frameNavigated",
            &json!({
                "frame": {
                    "id": "oopif-frame-1",
                    "loaderId": "loader-oopif-2",
                    "url": "https://consent.test/oopif-2",
                    "domainAndRegistry": "consent.test",
                    "securityOrigin": "https://consent.test",
                    "mimeType": "text/html",
                    "secureContextType": "Secure",
                    "crossOriginIsolatedContextType": "NotIsolated",
                    "gatedAPIFeatures": [],
                },
                "type": "Navigation",
            }),
        );
        h.played
            .send(&[frame_navigated("loader-main-2", WALL_URL), oopif_nav_2])
            .await;

        let mut pending_main_bind: Option<Value> = None;
        let mut s_oopif: Option<u64> = None;
        let mut main_world_created = false;
        while s_oopif.is_none() {
            let cmd = h.next_command().await;
            let is_oopif = cmd["sessionId"] == json!("oopif-sess-1");
            match cmd["method"].as_str().unwrap_or("") {
                "Page.createIsolatedWorld" => {
                    let ctx = if is_oopif {
                        202
                    } else {
                        main_world_created = true;
                        92
                    };
                    h.played
                        .send(&[session_answer(&cmd, &json!({ "executionContextId": ctx }))])
                        .await;
                }
                "Runtime.addBinding" => {
                    if is_oopif {
                        h.played.send(&[session_answer(&cmd, &json!({}))]).await;
                    } else {
                        pending_main_bind = Some(cmd);
                    }
                }
                "Storage.getCookies" => {
                    h.played
                        .send(&[replay::answer(
                            &cmd,
                            json!({
                                "cookies": [consent_cookie("session_auth", "consent.test")]
                            }),
                        )])
                        .await;
                }
                "Runtime.callFunctionOn" => {
                    let decl = cmd["params"]["functionDeclaration"].as_str().unwrap_or("");
                    if is_oopif && decl.starts_with("function start(") {
                        assert_eq!(cmd["params"]["executionContextId"], 202);
                        assert_eq!(
                            cmd["params"]["arguments"][0]["value"]["control_held"],
                            json!(true)
                        );
                        let seq = cmd["params"]["arguments"][0]["value"]["control_seq"]
                            .as_u64()
                            .expect("OOPIF START must carry positive control_seq");
                        assert!(seq >= 1);
                        s_oopif = Some(seq);
                        h.played
                            .send(&[session_answer(
                                &cmd,
                                &json!({ "result": { "type": "string", "value": "started" } }),
                            )])
                            .await;
                    } else {
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                origin_storage_value(
                                    "https://consent.test",
                                    &[("auth_token", "keep-me")],
                                ),
                            )])
                            .await;
                    }
                }
                other => panic!("unexpected CDP command during B2 race: {other} ({cmd})"),
            }
        }
        let s_oopif = s_oopif.expect("OOPIF START seq recorded");

        // 3. Release `begin(main)`'s `Runtime.addBinding`: assert ZERO
        //    re-snapshot and `START(control_held: true, control_seq: s_oopif)`.
        let bind_main = if let Some(cmd) = pending_main_bind {
            cmd
        } else {
            if !main_world_created {
                let create_main = h.next_command().await;
                assert_eq!(create_main["method"], "Page.createIsolatedWorld");
                h.played
                    .send(&[replay::answer(
                        &create_main,
                        json!({ "executionContextId": 92 }),
                    )])
                    .await;
            }
            let cmd = h.next_command().await;
            assert_eq!(cmd["method"], "Runtime.addBinding");
            cmd
        };
        h.played
            .send(&[replay::answer(&bind_main, json!({}))])
            .await;

        let start_main = h.next_command().await;
        assert_eq!(start_main["method"], "Runtime.callFunctionOn");
        assert_eq!(start_main["params"]["executionContextId"], 92);
        assert!(
            start_main["params"]["functionDeclaration"]
                .as_str()
                .is_some_and(|src| src.starts_with("function start(")),
            "begin(main) must reuse OOPIF-committed baseline without re-snapshotting: {start_main}"
        );
        assert_eq!(
            start_main["params"]["arguments"][0]["value"]["control_held"],
            json!(true)
        );
        assert_eq!(
            start_main["params"]["arguments"][0]["value"]["control_seq"],
            json!(s_oopif)
        );
        h.played
            .send(&[replay::answer(
                &start_main,
                json!({ "result": { "type": "string", "value": "started" } }),
            )])
            .await;

        // 4. OOPIF `person_answer { control_seq: s_oopif }` produces exact
        //    verified diff and `Actor::Person { name: "alice" }`.
        h.played
            .send(&[session_event(
                "oopif-sess-1",
                "Runtime.bindingCalled",
                &json!({
                    "name": BINDING,
                    "payload": json!({
                        "kind": "person_answer",
                        "url": WALL_URL,
                        "answer": "accepted",
                        "rule": "heuristic",
                        "control_seq": s_oopif,
                    }).to_string(),
                    "executionContextId": 202,
                }),
            )])
            .await;
        answer_snapshot_commands(
            &mut h,
            vec![
                consent_cookie("session_auth", "consent.test"),
                consent_cookie("person_consent_ok", "consent.test"),
            ],
            origin_storage_value(
                "https://consent.test",
                &[("auth_token", "keep-me"), ("consent_ok", "1")],
            ),
        )
        .await;

        await_person_consent_audit(&mut h).await;

        let recorded_consent = h.accepted_consent.lock().await;
        assert!(
            recorded_consent.is_verified("consent.test")
                && !recorded_consent.has_unconfirmed_scope(),
            "OOPIF acceptance must verify against OOPIF-committed baseline for loader-main-2"
        );
        let (_, items) = recorded_consent
            .iter()
            .find(|(domain, _)| *domain == "consent.test")
            .expect("expected recorded consent items for consent.test");
        assert_eq!(
            items.cookies,
            std::collections::BTreeSet::from([(
                "consent.test".to_owned(),
                "/".to_owned(),
                "person_consent_ok".to_owned(),
            )])
        );
        assert_eq!(
            items.storage,
            std::collections::BTreeSet::from([(
                "https://consent.test".to_owned(),
                "consent_ok".to_owned(),
            )])
        );
        drop(recorded_consent);

        let entries = h.live.run.engine.audit().export().unwrap();
        assert!(
            entries.iter().any(|entry| {
                entry.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
                    && entry.entry.actor
                        == goodfetch_protocol::audit::Actor::Person {
                            name: "alice".to_owned(),
                        }
                    && entry.entry.details["domain"] == json!("consent.test")
                    && entry.entry.details["answer"] == json!("accepted_by_person")
            }),
            "expected Actor::Person(alice) on consent_wall_accepted Audit entry: {entries:?}"
        );

        h.finish().await;
    });
}

/// Regression for R5 B3 + N2 + fail-closed miss:
/// - Part A (B3): Alice's queued `person_answer { control_seq: s_alice }`
///   flushed after Bob retakes control still diffs against Alice's `S0` and
///   attributes to `Actor::Person { name: "grant:g-alice" }` (`grant_id: "g-alice"`).
/// - Part B (N2): unsequenced `person_answer` arriving after Alice releases
///   while Bob's retake capture is held mid-`Storage.getCookies` still
///   attributes to Alice (`grant:g-42`).
/// - Part C: unknown positive `control_seq: 99999` emits zero post-snapshot
///   CDP command, marks `consent.test` unconfirmed, and attributes to
///   `Actor::Engine`.
#[test]
fn person_consent_answer_resolves_exact_control_seq_across_release_retake_and_eviction() {
    runtime().block_on(async {
        // Part A (B3): exact `control_seq` across Alice -> release -> Bob retake.
        {
            let env = TestEnv::new();
            let (control_tx, control_rx) = watch::channel(None);
            let mut h = Harness::start_with_control_holder(&env, control_rx).await;

            h.played
                .send(&[frame_navigated("loader-b3", WALL_URL)])
                .await;
            let create = h.next_command().await;
            assert_eq!(create["method"], "Page.createIsolatedWorld");
            h.played
                .send(&[replay::answer(&create, json!({ "executionContextId": 91 }))])
                .await;
            let bind = h.next_command().await;
            assert_eq!(bind["method"], "Runtime.addBinding");

            // Alice takes control: captures clean `S0` under `s_alice`.
            control_tx.send_replace(Some("grant:g-alice".to_owned()));
            answer_snapshot_commands(
                &mut h,
                vec![consent_cookie("session_auth", "consent.test")],
                origin_storage_value("https://consent.test", &[("auth_token", "keep-me")]),
            )
            .await;
            let set_alice = h.next_command().await;
            assert_eq!(
                set_alice["params"]["arguments"][0]["value"]["held"],
                json!(true)
            );
            let s_alice = set_alice["params"]["arguments"][0]["value"]["seq"]
                .as_u64()
                .expect("Alice SET_CONTROL seq");
            h.played
                .send(&[replay::answer(
                    &set_alice,
                    json!({ "result": { "type": "string", "value": "paused" } }),
                )])
                .await;

            // Alice releases; Bob retakes capturing post-accept `S1` under `s_bob`.
            control_tx.send_replace(None);
            let set_rel = h.next_command().await;
            assert_eq!(
                set_rel["params"]["arguments"][0]["value"]["held"],
                json!(false)
            );
            h.played
                .send(&[replay::answer(
                    &set_rel,
                    json!({ "result": { "type": "string", "value": "resumed" } }),
                )])
                .await;

            control_tx.send_replace(Some("grant:g-bob".to_owned()));
            answer_snapshot_commands(
                &mut h,
                vec![
                    consent_cookie("session_auth", "consent.test"),
                    consent_cookie("person_consent_ok", "consent.test"),
                ],
                origin_storage_value(
                    "https://consent.test",
                    &[("auth_token", "keep-me"), ("consent_ok", "1")],
                ),
            )
            .await;
            let set_bob = h.next_command().await;
            assert_eq!(
                set_bob["params"]["arguments"][0]["value"]["held"],
                json!(true)
            );
            let s_bob = set_bob["params"]["arguments"][0]["value"]["seq"]
                .as_u64()
                .expect("Bob SET_CONTROL seq");
            assert!(s_bob > s_alice);
            h.played
                .send(&[replay::answer(
                    &set_bob,
                    json!({ "result": { "type": "string", "value": "paused" } }),
                )])
                .await;

            // `begin(main)` completes `Runtime.addBinding` -> `START(true, s_bob)`.
            h.played.send(&[replay::answer(&bind, json!({}))]).await;
            let start_cmd = h.next_command().await;
            assert_eq!(start_cmd["method"], "Runtime.callFunctionOn");
            assert!(
                start_cmd["params"]["functionDeclaration"]
                    .as_str()
                    .is_some_and(|src| src.starts_with("function start("))
            );
            assert_eq!(
                start_cmd["params"]["arguments"][0]["value"]["control_held"],
                json!(true)
            );
            assert_eq!(
                start_cmd["params"]["arguments"][0]["value"]["control_seq"],
                json!(s_bob)
            );
            h.played
                .send(&[replay::answer(
                    &start_cmd,
                    json!({ "result": { "type": "string", "value": "started" } }),
                )])
                .await;

            // Alice's queued `person_answer { control_seq: s_alice }` flushes.
            h.played
                .send(&[binding_called(
                    91,
                    &json!({
                        "kind": "person_answer",
                        "url": WALL_URL,
                        "answer": "accepted",
                        "rule": "heuristic",
                        "control_seq": s_alice,
                    }),
                )])
                .await;
            answer_snapshot_commands(
                &mut h,
                vec![
                    consent_cookie("session_auth", "consent.test"),
                    consent_cookie("person_consent_ok", "consent.test"),
                ],
                origin_storage_value(
                    "https://consent.test",
                    &[("auth_token", "keep-me"), ("consent_ok", "1")],
                ),
            )
            .await;

            await_person_consent_audit(&mut h).await;

            let recorded_consent = h.accepted_consent.lock().await;
            assert!(
                recorded_consent.is_verified("consent.test")
                    && !recorded_consent.has_unconfirmed_scope(),
                "Alice's queued answer must verify against Alice's S0 baseline"
            );
            let (_, items) = recorded_consent
                .iter()
                .find(|(domain, _)| *domain == "consent.test")
                .expect("expected recorded consent items for consent.test");
            assert_eq!(
                items.cookies,
                std::collections::BTreeSet::from([(
                    "consent.test".to_owned(),
                    "/".to_owned(),
                    "person_consent_ok".to_owned(),
                )])
            );
            assert_eq!(
                items.storage,
                std::collections::BTreeSet::from([(
                    "https://consent.test".to_owned(),
                    "consent_ok".to_owned(),
                )])
            );
            drop(recorded_consent);

            let entries = h.live.run.engine.audit().export().unwrap();
            assert!(
                entries.iter().any(|entry| {
                    entry.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
                        && entry.entry.actor
                            == goodfetch_protocol::audit::Actor::Person {
                                name: "grant:g-alice".to_owned(),
                            }
                        && entry.entry.details["grant_id"] == json!("g-alice")
                }),
                "expected grant:g-alice attribution, got: {entries:?}"
            );

            h.finish().await;
        }

        // Part B (N2): unsequenced `person_answer` while Bob's retake is held
        // mid-`Storage.getCookies` still attributes to Alice (`grant:g-42`).
        {
            let env = TestEnv::new();
            let (control_tx, control_rx) = watch::channel(Some("grant:g-42".to_owned()));
            let mut h = Harness::start_with_control_holder(&env, control_rx).await;
            h.assert_no_command().await;

            start_main_frame_with_control_snapshot(
                &mut h,
                "loader-n2",
                WALL_URL,
                91,
                vec![consent_cookie("session_auth", "consent.test")],
                origin_storage_value("https://consent.test", &[("auth_token", "keep-me")]),
            )
            .await;

            control_tx.send_replace(None);
            let set_rel = h.next_command().await;
            assert_eq!(
                set_rel["params"]["arguments"][0]["value"]["held"],
                json!(false)
            );
            h.played
                .send(&[replay::answer(
                    &set_rel,
                    json!({ "result": { "type": "string", "value": "resumed" } }),
                )])
                .await;

            // Bob starts retake; hold Bob's `Storage.getCookies`.
            control_tx.send_replace(Some("grant:g-bob".to_owned()));
            let bob_cookies = h.next_command().await;
            assert_eq!(bob_cookies["method"], "Storage.getCookies");

            // Unsequenced `person_answer` (omitted `control_seq`) resolves inline
            // to Alice (`grant:g-42`) while Bob's capture is still pending.
            h.played
                .send(&[binding_called(
                    91,
                    &json!({
                        "kind": "person_answer",
                        "url": WALL_URL,
                        "answer": "accepted",
                        "rule": "heuristic",
                    }),
                )])
                .await;

            // Post-snapshot `Storage.getCookies` arrives from `record_person_consent_answer`
            // while `bob_cookies` is still held -> inline resolution already finished!
            let post_cookies = h.next_command().await;
            assert_eq!(post_cookies["method"], "Storage.getCookies");
            h.played
                .send(&[replay::answer(
                    &post_cookies,
                    json!({
                        "cookies": [
                            consent_cookie("session_auth", "consent.test"),
                            consent_cookie("person_consent_ok", "consent.test"),
                        ]
                    }),
                )])
                .await;
            let post_storage = h.next_command().await;
            assert_eq!(post_storage["method"], "Runtime.callFunctionOn");
            h.played
                .send(&[replay::answer(
                    &post_storage,
                    origin_storage_value(
                        "https://consent.test",
                        &[("auth_token", "keep-me"), ("consent_ok", "1")],
                    ),
                )])
                .await;

            await_person_consent_audit(&mut h).await;

            let entries = h.live.run.engine.audit().export().unwrap();
            assert!(
                entries.iter().any(|entry| {
                    entry.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
                        && entry.entry.actor
                            == goodfetch_protocol::audit::Actor::Person {
                                name: "grant:g-42".to_owned(),
                            }
                        && entry.entry.details["grant_id"] == json!("g-42")
                }),
                "expected grant:g-42 attribution during Bob's mid-capture retake: {entries:?}"
            );

            // Cleanly complete Bob's held capture before teardown.
            h.played
                .send(&[replay::answer(&bob_cookies, json!({ "cookies": [] }))])
                .await;
            let bob_storage = h.next_command().await;
            assert_eq!(bob_storage["method"], "Runtime.callFunctionOn");
            h.played
                .send(&[replay::answer(
                    &bob_storage,
                    origin_storage_value("https://consent.test", &[]),
                )])
                .await;
            let set_bob = h.next_command().await;
            assert_eq!(
                set_bob["params"]["arguments"][0]["value"]["held"],
                json!(true)
            );
            h.played
                .send(&[replay::answer(
                    &set_bob,
                    json!({ "result": { "type": "string", "value": "paused" } }),
                )])
                .await;

            h.finish().await;
        }

        // Part C: unknown positive `control_seq: 99999` fails closed with zero
        // post-snapshot CDP command and `Actor::Engine`.
        {
            let env = TestEnv::new();
            let (_control_tx, control_rx) = watch::channel(Some("grant:g-alice".to_owned()));
            let mut h = Harness::start_with_control_holder(&env, control_rx).await;
            h.assert_no_command().await;

            start_main_frame_with_control_snapshot(
                &mut h,
                "loader-miss",
                WALL_URL,
                91,
                vec![consent_cookie("session_auth", "consent.test")],
                origin_storage_value("https://consent.test", &[("auth_token", "keep-me")]),
            )
            .await;

            h.played
                .send(&[binding_called(
                    91,
                    &json!({
                        "kind": "person_answer",
                        "url": WALL_URL,
                        "answer": "accepted",
                        "rule": "heuristic",
                        "control_seq": 99999,
                    }),
                )])
                .await;

            await_person_consent_audit(&mut h).await;
            h.assert_no_command().await;

            let recorded_consent = h.accepted_consent.lock().await;
            assert!(recorded_consent.is_empty());
            assert!(
                !recorded_consent.is_verified("consent.test")
                    && recorded_consent.has_unconfirmed_scope()
                    && recorded_consent
                        .unconfirmed_domains()
                        .contains("consent.test"),
                "unknown positive control_seq must mark consent.test unconfirmed"
            );
            drop(recorded_consent);

            let entries = h.live.run.engine.audit().export().unwrap();
            assert!(
                entries.iter().any(|entry| {
                    entry.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
                        && entry.entry.actor == goodfetch_protocol::audit::Actor::Engine
                        && entry.entry.details["domain"] == json!("consent.test")
                        && entry.entry.details.get("grant_id").is_none()
                }),
                "unknown positive control_seq must attribute to neither Alice nor Bob (Actor::Engine): {entries:?}"
            );

            h.finish().await;
        }
    });
}

/// Regression for R5 B4 (un-coalesced and watch-coalesced ABA):
/// - Subcase A (`prepare_begin_control` un-coalesced ABA): Alice's in-flight
///   empty baseline is discarded when Alice releases, site writes
///   `session_auth`, and Bob takes control; Bob's acceptance records ONLY
///   `person_consent_ok` (never `session_auth`).
/// - Subcase B (`apply_control_change(true)` watch-coalesced ABA with same
///   holder `"alice"`): `Some("alice") -> None -> Some("alice")` while paused
///   on `READ_PAGE_STORAGE` (`apply_control_change(false)` never runs) is
///   detected via `ControlState::observe_holder()`, discards `[]`, re-captures
///   `[session_auth]`, sends `SET_CONTROL(true, seq)` only after fresh capture,
///   and records ONLY `person_consent_ok`.
#[test]
fn control_baseline_capture_discards_stale_snapshot_on_release_retake_aba_and_watch_coalescing() {
    runtime().block_on(async {
        // Subcase A: `prepare_begin_control` un-coalesced release-then-retake ABA.
        {
            let env = TestEnv::new();
            let (control_tx, control_rx) = watch::channel(Some("alice".to_owned()));
            let mut h = Harness::start_with_control_holder(&env, control_rx).await;
            h.assert_no_command().await;

            h.played
                .send(&[frame_navigated("loader-aba-begin", WALL_URL)])
                .await;
            let create = h.next_command().await;
            assert_eq!(create["method"], "Page.createIsolatedWorld");
            h.played
                .send(&[replay::answer(&create, json!({ "executionContextId": 91 }))])
                .await;
            let bind = h.next_command().await;
            assert_eq!(bind["method"], "Runtime.addBinding");
            h.played.send(&[replay::answer(&bind, json!({}))]).await;

            // Alice's `begin()` reads empty `[]` cookies and pauses on `READ_PAGE_STORAGE`.
            let stale_cookies = h.next_command().await;
            assert_eq!(stale_cookies["method"], "Storage.getCookies");
            h.played
                .send(&[replay::answer(&stale_cookies, json!({ "cookies": [] }))])
                .await;
            let stale_storage = h.next_command().await;
            assert_eq!(stale_storage["method"], "Runtime.callFunctionOn");

            // Alice releases (`SET_CONTROL(false)` runs), site writes `session_auth`,
            // and Bob takes control.
            control_tx.send_replace(None);
            let set_rel = h.next_command().await;
            assert_eq!(set_rel["method"], "Runtime.callFunctionOn");
            assert!(
                set_rel["params"]["functionDeclaration"]
                    .as_str()
                    .is_some_and(|src| src.starts_with("function setControl("))
            );
            assert_eq!(
                set_rel["params"]["arguments"][0]["value"]["held"],
                json!(false)
            );
            h.played
                .send(&[replay::answer(
                    &set_rel,
                    json!({ "result": { "type": "string", "value": "resumed" } }),
                )])
                .await;

            control_tx.send_replace(Some("bob".to_owned()));

            // Complete Alice's stale `READ_PAGE_STORAGE` with empty storage:
            // must be discarded, never committed before a fresh `[session_auth]` capture.
            h.played
                .send(&[replay::answer(
                    &stale_storage,
                    origin_storage_value("https://consent.test", &[]),
                )])
                .await;

            let mut fresh_cookies_served = false;
            let mut fresh_storage_served = false;
            let mut bob_start_seq: Option<u64> = None;
            let mut bob_set_control_done = false;
            while bob_start_seq.is_none() || !bob_set_control_done {
                let cmd = h.next_command().await;
                match cmd["method"].as_str().unwrap_or("") {
                    "Storage.getCookies" => {
                        fresh_cookies_served = true;
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({
                                    "cookies": [consent_cookie("session_auth", "consent.test")]
                                }),
                            )])
                            .await;
                    }
                    "Runtime.callFunctionOn" => {
                        let decl = cmd["params"]["functionDeclaration"].as_str().unwrap_or("");
                        if decl.starts_with("function start(") {
                            assert!(
                                fresh_cookies_served && fresh_storage_served,
                                "START(true) must not commit stale [] baseline before fresh capture: {cmd}"
                            );
                            assert_eq!(
                                cmd["params"]["arguments"][0]["value"]["control_held"],
                                json!(true)
                            );
                            bob_start_seq =
                                cmd["params"]["arguments"][0]["value"]["control_seq"].as_u64();
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "string", "value": "started" } }),
                                )])
                                .await;
                        } else if decl.starts_with("function setControl(") {
                            assert!(
                                fresh_cookies_served && fresh_storage_served,
                                "SET_CONTROL(true) must not precede fresh capture: {cmd}"
                            );
                            assert_eq!(cmd["params"]["arguments"][0]["value"]["held"], json!(true));
                            bob_set_control_done = true;
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "string", "value": "paused" } }),
                                )])
                                .await;
                        } else {
                            fresh_storage_served = true;
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    origin_storage_value(
                                        "https://consent.test",
                                        &[("auth_token", "keep-me")],
                                    ),
                                )])
                                .await;
                        }
                    }
                    other => panic!("unexpected CDP command during Subcase A ABA: {other} ({cmd})"),
                }
            }
            let bob_seq = bob_start_seq.expect("Bob START control_seq");

            // Bob accepts: ONLY `person_consent_ok` + `consent_ok` recorded (never `session_auth`).
            h.played
                .send(&[binding_called(
                    91,
                    &json!({
                        "kind": "person_answer",
                        "url": WALL_URL,
                        "answer": "accepted",
                        "rule": "heuristic",
                        "control_seq": bob_seq,
                    }),
                )])
                .await;
            answer_snapshot_commands(
                &mut h,
                vec![
                    consent_cookie("session_auth", "consent.test"),
                    consent_cookie("person_consent_ok", "consent.test"),
                ],
                origin_storage_value(
                    "https://consent.test",
                    &[("auth_token", "keep-me"), ("consent_ok", "1")],
                ),
            )
            .await;

            await_person_consent_audit(&mut h).await;

            let recorded_consent = h.accepted_consent.lock().await;
            assert!(
                recorded_consent.is_verified("consent.test")
                    && !recorded_consent.has_unconfirmed_scope()
            );
            let (_, items) = recorded_consent
                .iter()
                .find(|(domain, _)| *domain == "consent.test")
                .expect("expected recorded consent items for consent.test");
            assert_eq!(
                items.cookies,
                std::collections::BTreeSet::from([(
                    "consent.test".to_owned(),
                    "/".to_owned(),
                    "person_consent_ok".to_owned(),
                )]),
                "stale [] baseline must never leak session_auth into accepted_consent: {items:?}"
            );
            assert_eq!(
                items.storage,
                std::collections::BTreeSet::from([(
                    "https://consent.test".to_owned(),
                    "consent_ok".to_owned(),
                )])
            );
            drop(recorded_consent);

            let entries = h.live.run.engine.audit().export().unwrap();
            assert!(
                entries.iter().any(|entry| {
                    entry.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
                        && entry.entry.actor
                            == goodfetch_protocol::audit::Actor::Person {
                                name: "bob".to_owned(),
                            }
                }),
                "expected bob attribution after ABA retry: {entries:?}"
            );

            h.finish().await;
        }

        // Subcase B: `apply_control_change(true)` watch-coalesced ABA with same holder `"alice"`.
        {
            let env = TestEnv::new();
            let (control_tx, control_rx) = watch::channel(None);
            let mut h = Harness::start_with_control_holder(&env, control_rx).await;

            h.played
                .send(&[frame_navigated("loader-aba-watch", WALL_URL)])
                .await;
            let create = h.next_command().await;
            assert_eq!(create["method"], "Page.createIsolatedWorld");
            h.answer_bind_and_start(&create, 91).await;

            // Alice takes control: capture #1 reads `[]` cookies and pauses on `READ_PAGE_STORAGE`.
            control_tx.send_replace(Some("alice".to_owned()));
            let stale_cookies = h.next_command().await;
            assert_eq!(stale_cookies["method"], "Storage.getCookies");
            h.played
                .send(&[replay::answer(&stale_cookies, json!({ "cookies": [] }))])
                .await;
            let stale_storage = h.next_command().await;
            assert_eq!(stale_storage["method"], "Runtime.callFunctionOn");

            // While `drive_control_watch` is blocked inside `apply_control_change(true)`,
            // coalesce `Some("alice") -> None -> Some("alice")` so `apply_control_change(false)`
            // never runs; site writes `session_auth` + `auth_token` during the gap.
            control_tx.send_replace(None);
            control_tx.send_replace(Some("alice".to_owned()));

            // Finish capture #1's stale `READ_PAGE_STORAGE`: `observe_holder()`
            // must detect the watch version change, discard `[]`, and immediately
            // run a fresh `Storage.getCookies` BEFORE sending `SET_CONTROL(true)`.
            h.played
                .send(&[replay::answer(
                    &stale_storage,
                    origin_storage_value("https://consent.test", &[]),
                )])
                .await;

            answer_snapshot_commands(
                &mut h,
                vec![consent_cookie("session_auth", "consent.test")],
                origin_storage_value("https://consent.test", &[("auth_token", "keep-me")]),
            )
            .await;

            let set_control = h.next_command().await;
            assert_eq!(set_control["method"], "Runtime.callFunctionOn");
            assert!(
                set_control["params"]["functionDeclaration"]
                    .as_str()
                    .is_some_and(|src| src.starts_with("function setControl("))
            );
            assert_eq!(
                set_control["params"]["arguments"][0]["value"]["held"],
                json!(true)
            );
            let s_fresh = set_control["params"]["arguments"][0]["value"]["seq"]
                .as_u64()
                .expect("fresh SET_CONTROL seq");
            h.played
                .send(&[replay::answer(
                    &set_control,
                    json!({ "result": { "type": "string", "value": "paused" } }),
                )])
                .await;

            // `drive_control_watch`'s pending `rx.changed()` runs an idempotent
            // `SET_CONTROL(true, s_fresh)` with ZERO extra snapshot.
            let set_idempotent = h.next_command().await;
            assert_eq!(set_idempotent["method"], "Runtime.callFunctionOn");
            assert!(
                set_idempotent["params"]["functionDeclaration"]
                    .as_str()
                    .is_some_and(|src| src.starts_with("function setControl("))
            );
            assert_eq!(
                set_idempotent["params"]["arguments"][0]["value"]["held"],
                json!(true)
            );
            assert_eq!(
                set_idempotent["params"]["arguments"][0]["value"]["seq"],
                json!(s_fresh)
            );
            h.played
                .send(&[replay::answer(
                    &set_idempotent,
                    json!({ "result": { "type": "string", "value": "unchanged" } }),
                )])
                .await;

            // Alice accepts: ONLY `person_consent_ok` + `consent_ok` recorded.
            h.played
                .send(&[binding_called(
                    91,
                    &json!({
                        "kind": "person_answer",
                        "url": WALL_URL,
                        "answer": "accepted",
                        "rule": "heuristic",
                        "control_seq": s_fresh,
                    }),
                )])
                .await;
            answer_snapshot_commands(
                &mut h,
                vec![
                    consent_cookie("session_auth", "consent.test"),
                    consent_cookie("person_consent_ok", "consent.test"),
                ],
                origin_storage_value(
                    "https://consent.test",
                    &[("auth_token", "keep-me"), ("consent_ok", "1")],
                ),
            )
            .await;

            await_person_consent_audit(&mut h).await;

            let recorded_consent = h.accepted_consent.lock().await;
            assert!(
                recorded_consent.is_verified("consent.test")
                    && !recorded_consent.has_unconfirmed_scope()
            );
            let (_, items) = recorded_consent
                .iter()
                .find(|(domain, _)| *domain == "consent.test")
                .expect("expected recorded consent items for consent.test");
            assert_eq!(
                items.cookies,
                std::collections::BTreeSet::from([(
                    "consent.test".to_owned(),
                    "/".to_owned(),
                    "person_consent_ok".to_owned(),
                )]),
                "watch-coalesced ABA must never leak session_auth into accepted_consent: {items:?}"
            );
            assert_eq!(
                items.storage,
                std::collections::BTreeSet::from([(
                    "https://consent.test".to_owned(),
                    "consent_ok".to_owned(),
                )])
            );
            drop(recorded_consent);

            h.finish().await;
        }
    });
}

/// Regression for Section 3.7 + R8 B2 + `apply_control_change(false)` retake
/// skip: while Live view control is held, `answer()` returns `"paused"` for
/// `Eval`, `Click`, `Wall`, and `FramePrompt` with zero CDP side effects, skips
/// non-empty `Sheet` updates, permits empty `Sheet ""` unprehide clears; and a
/// release overtaken by a retake aborts remaining stale `SET_CONTROL(false)`
/// commands and skips stale release emission when already retaken.
#[test]
fn answer_blocks_eval_non_empty_sheet_and_wall_actions_while_control_held_but_allows_unprehide_clear()
 {
    let env = TestEnv::new();
    env.user_configuration("[settings.consent]\ndomains = [\"consent.test\"]\n");
    runtime().block_on(async {
        let (control_tx, control_rx) = watch::channel(None);
        let mut h = Harness::start_with_control_holder(&env, control_rx).await;
        h.sheets.styled_main();

        // Start main frame (ctx 91) and child frame (ctx 92) with control unheld.
        h.played
            .send(&[frame_navigated("loader-gate", WALL_URL)])
            .await;
        let create_main = h.next_command().await;
        assert_eq!(create_main["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create_main, 91).await;

        h.played
            .send(&[child_frame_navigated(
                "subframe-gate",
                FRAME,
                "loader-sub-gate",
                "https://consent.test/sub",
            )])
            .await;
        let create_sub = h.next_command().await;
        assert_eq!(create_sub["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create_sub, 92).await;

        // Write a prehide stylesheet while unheld so empty `Sheet ""` has a
        // real non-empty stylesheet to clear once control is held.
        h.played
            .send(&[binding_called(
                91,
                &json!({
                    "kind": "sheet",
                    "id": 10,
                    "text": "#cmp { opacity: 0 !important; }",
                }),
            )])
            .await;
        let mut saw_prehide_ans = false;
        while !saw_prehide_ans {
            let cmd = h.next_command().await;
            match cmd["method"].as_str().unwrap_or("") {
                "CSS.createStyleSheet" => {
                    h.played
                        .send(&[replay::answer(&cmd, json!({ "styleSheetId": "s-gate" }))])
                        .await;
                }
                "CSS.setStyleSheetText" => {
                    h.played.send(&[replay::answer(&cmd, json!({}))]).await;
                }
                "Runtime.callFunctionOn" => {
                    assert_eq!(cmd["params"]["arguments"][0]["value"]["id"], json!(10));
                    saw_prehide_ans = true;
                    h.played
                        .send(&[replay::answer(
                            &cmd,
                            json!({ "result": { "type": "boolean", "value": true } }),
                        )])
                        .await;
                }
                other => panic!("unexpected CDP command during prehide setup: {other} ({cmd})"),
            }
        }

        // Alice takes control: snapshot + `SET_CONTROL(true, s_alice)` on both frames.
        control_tx.send_replace(Some("alice".to_owned()));
        answer_snapshot_commands(
            &mut h,
            vec![],
            origin_storage_value("https://consent.test", &[]),
        )
        .await;
        for _ in 0..2 {
            let cmd = h.next_command().await;
            assert_eq!(cmd["method"], "Runtime.callFunctionOn");
            assert_eq!(cmd["params"]["arguments"][0]["value"]["held"], json!(true));
            h.played
                .send(&[replay::answer(
                    &cmd,
                    json!({ "result": { "type": "string", "value": "paused" } }),
                )])
                .await;
        }

        // 1. `Message::Eval` -> immediate `ANSWER("paused")` with zero main-world CDP call.
        h.played
            .send(&[binding_called(
                91,
                &json!({
                    "kind": "eval",
                    "id": 11,
                    "snippet": "EVAL_COOKIEBOT_3",
                    "code": "(() => true)()",
                }),
            )])
            .await;
        let eval_ans = h.next_command().await;
        assert_eq!(eval_ans["method"], "Runtime.callFunctionOn");
        assert_eq!(eval_ans["params"]["arguments"][0]["value"]["id"], json!(11));
        assert_eq!(
            eval_ans["params"]["arguments"][0]["value"]["value"],
            json!("paused")
        );
        h.played
            .send(&[replay::answer(
                &eval_ans,
                json!({ "result": { "type": "boolean", "value": true } }),
            )])
            .await;

        // 1b. `Message::Click` -> immediate `ANSWER("paused")` with zero guard/pointer CDP call.
        h.played
            .send(&[binding_called(
                91,
                &json!({
                    "kind": "click",
                    "id": 111,
                    "handle": 1,
                }),
            )])
            .await;
        let click_ans = h.next_command().await;
        assert_eq!(click_ans["method"], "Runtime.callFunctionOn");
        assert_eq!(
            click_ans["params"]["arguments"][0]["value"]["id"],
            json!(111)
        );
        assert_eq!(
            click_ans["params"]["arguments"][0]["value"]["value"],
            json!("paused")
        );
        h.played
            .send(&[replay::answer(
                &click_ans,
                json!({ "result": { "type": "boolean", "value": true } }),
            )])
            .await;

        // 2. Non-empty `Message::Sheet` -> skipped (zero CSS command), immediate `ANSWER(false)` (N1).
        h.played
            .send(&[binding_called(
                91,
                &json!({
                    "kind": "sheet",
                    "id": 12,
                    "text": "#cmp { display: none !important; }",
                }),
            )])
            .await;
        let sheet_blocked_ans = h.next_command().await;
        assert_eq!(sheet_blocked_ans["method"], "Runtime.callFunctionOn");
        assert_eq!(
            sheet_blocked_ans["params"]["arguments"][0]["value"]["id"],
            json!(12)
        );
        assert_eq!(
            sheet_blocked_ans["params"]["arguments"][0]["value"]["value"],
            json!(false)
        );
        h.played
            .send(&[replay::answer(
                &sheet_blocked_ans,
                json!({ "result": { "type": "boolean", "value": true } }),
            )])
            .await;

        // 3. Empty `Message::Sheet ""` (unprehide clear) -> allowed over CDP (`CSS.setStyleSheetText`).
        h.played
            .send(&[binding_called(
                91,
                &json!({ "kind": "sheet", "id": 13, "text": "" }),
            )])
            .await;
        let css_clear = h.next_command().await;
        assert_eq!(
            css_clear["method"], "CSS.setStyleSheetText",
            "unprehide empty Sheet must still clear stylesheet over CDP while control is held: {css_clear}"
        );
        assert_eq!(css_clear["params"]["text"], json!(""));
        h.played
            .send(&[replay::answer(&css_clear, json!({}))])
            .await;
        let sheet_clear_ans = h.next_command().await;
        assert_eq!(sheet_clear_ans["method"], "Runtime.callFunctionOn");
        assert_eq!(
            sheet_clear_ans["params"]["arguments"][0]["value"]["id"],
            json!(13)
        );
        h.played
            .send(&[replay::answer(
                &sheet_clear_ans,
                json!({ "result": { "type": "boolean", "value": true } }),
            )])
            .await;

        // 4. `Message::Wall` -> `"paused"` with zero URL/sheet/snapshot side effects.
        h.played
            .send(&[binding_called(
                91,
                &json!({
                    "kind": "wall",
                    "id": 14,
                    "reason": "covers",
                    "selector": "#wall",
                }),
            )])
            .await;
        let wall_ans = h.next_command().await;
        assert_eq!(wall_ans["method"], "Runtime.callFunctionOn");
        assert_eq!(wall_ans["params"]["arguments"][0]["value"]["id"], json!(14));
        assert_eq!(
            wall_ans["params"]["arguments"][0]["value"]["value"],
            json!("paused")
        );
        h.played
            .send(&[replay::answer(
                &wall_ans,
                json!({ "result": { "type": "boolean", "value": true } }),
            )])
            .await;

        // 5. `Message::FramePrompt` -> `"paused"` with zero frame-owner/URL side effects.
        h.played
            .send(&[binding_called(
                92,
                &json!({
                    "kind": "frame_prompt",
                    "id": 15,
                    "pays": true,
                    "selector": "body",
                }),
            )])
            .await;
        let fp_ans = h.next_command().await;
        assert_eq!(fp_ans["method"], "Runtime.callFunctionOn");
        assert_eq!(fp_ans["params"]["arguments"][0]["value"]["id"], json!(15));
        assert_eq!(
            fp_ans["params"]["arguments"][0]["value"]["value"],
            json!("paused")
        );
        h.played
            .send(&[replay::answer(
                &fp_ans,
                json!({ "result": { "type": "boolean", "value": true } }),
            )])
            .await;

        // 6. Release overtaken by retake: hold first `SET_CONTROL(false)` while
        //    Bob retakes -> dispatch loop aborts before emitting `SET_CONTROL(false)`
        //    to the second frame and immediately snapshots + emits `SET_CONTROL(true)`
        //    with higher `seq`. Also verify coalesced `None -> Some("carol")` emits
        //    zero `SET_CONTROL(false)`.
        control_tx.send_replace(None);
        let first_release = h.next_command().await;
        assert_eq!(first_release["method"], "Runtime.callFunctionOn");
        assert_eq!(
            first_release["params"]["arguments"][0]["value"]["held"],
            json!(false)
        );
        let rel_seq = first_release["params"]["arguments"][0]["value"]["seq"]
            .as_u64()
            .expect("release seq");

        control_tx.send_replace(Some("bob".to_owned()));
        h.played
            .send(&[replay::answer(
                &first_release,
                json!({ "result": { "type": "string", "value": "resumed" } }),
            )])
            .await;

        // Next command must NOT be a second `SET_CONTROL(false)`: frame 2 is
        // still armed with Alice's seq, so Bob first advances frame 2 to a
        // fail-closed pending `SET_CONTROL(true, s_pending)` before snapshot.
        let bob_pending = h.next_command().await;
        assert_eq!(bob_pending["method"], "Runtime.callFunctionOn");
        assert_eq!(
            bob_pending["params"]["arguments"][0]["value"]["held"],
            json!(true),
            "retaken partial release must advance still-armed frame to pending seq instead of sending SET_CONTROL(false): {bob_pending}"
        );
        let bob_pending_seq = bob_pending["params"]["arguments"][0]["value"]["seq"]
            .as_u64()
            .expect("Bob pending seq");
        assert!(bob_pending_seq > rel_seq);
        h.played
            .send(&[replay::answer(
                &bob_pending,
                json!({ "result": { "type": "string", "value": "unchanged" } }),
            )])
            .await;

        answer_snapshot_commands(
            &mut h,
            vec![],
            origin_storage_value("https://consent.test", &[]),
        )
        .await;
        for _ in 0..2 {
            let cmd = h.next_command().await;
            assert_eq!(cmd["method"], "Runtime.callFunctionOn");
            assert_eq!(cmd["params"]["arguments"][0]["value"]["held"], json!(true));
            let bob_seq = cmd["params"]["arguments"][0]["value"]["seq"]
                .as_u64()
                .expect("Bob takeover seq");
            assert!(bob_seq > bob_pending_seq);
            h.played
                .send(&[replay::answer(
                    &cmd,
                    json!({ "result": { "type": "string", "value": "paused" } }),
                )])
                .await;
        }

        // Direct coalesced release-then-retake skips stale `SET_CONTROL(false)`,
        // advances both armed frames to Carol's fail-closed pending seq before
        // snapshot, and then broadcasts Carol's committed baseline seq.
        control_tx.send_replace(None);
        control_tx.send_replace(Some("carol".to_owned()));
        let mut carol_pending_seq = 0u64;
        for _ in 0..2 {
            let cmd = h.next_command().await;
            assert_eq!(cmd["method"], "Runtime.callFunctionOn");
            assert_eq!(
                cmd["params"]["arguments"][0]["value"]["held"],
                json!(true),
                "retaken release must never emit stale SET_CONTROL(false): {cmd}"
            );
            carol_pending_seq = cmd["params"]["arguments"][0]["value"]["seq"]
                .as_u64()
                .expect("Carol pending seq");
            h.played
                .send(&[replay::answer(
                    &cmd,
                    json!({ "result": { "type": "string", "value": "unchanged" } }),
                )])
                .await;
        }
        answer_snapshot_commands(
            &mut h,
            vec![],
            origin_storage_value("https://consent.test", &[]),
        )
        .await;
        for _ in 0..2 {
            let cmd = h.next_command().await;
            assert_eq!(cmd["method"], "Runtime.callFunctionOn");
            assert_eq!(
                cmd["params"]["arguments"][0]["value"]["held"],
                json!(true),
                "retaken release must never emit stale SET_CONTROL(false): {cmd}"
            );
            let carol_seq = cmd["params"]["arguments"][0]["value"]["seq"]
                .as_u64()
                .expect("Carol committed seq");
            assert!(carol_seq > carol_pending_seq);
            h.played
                .send(&[replay::answer(
                    &cmd,
                    json!({ "result": { "type": "string", "value": "paused" } }),
                )])
                .await;
        }

        h.finish().await;
    });
}

/// Regression for R7 B2 + R8 B2: when Live view control is taken after
/// `guard::check_element` returns `Readiness::Ready` (on the main frame before
/// `pointer_press`, on a child frame inside `offset()` before scrolling, or on
/// a child frame inside `reach()`), `click()` MUST call `guard::landed_on`
/// (`this.disarm()`) before returning `ANSWER("paused")` and MUST NOT dispatch
/// `mousePressed`, `DOM.scrollIntoViewIfNeeded`, or `mouseMoved` while control
/// is held.
#[test]
fn click_disarms_guard_on_control_held_and_aborts_before_offset_lift_and_reach() {
    runtime().block_on(async {
        // Subcase A: main frame takes control while `check_element` is in flight.
        {
            let env = TestEnv::new();
            let (control_tx, control_rx) = watch::channel(None);
            let mut h = Harness::start_with_control_holder(&env, control_rx).await;

            h.played
                .send(&[frame_navigated("loader-b2-main", WALL_URL)])
                .await;
            let create = h.next_command().await;
            assert_eq!(create["method"], "Page.createIsolatedWorld");
            h.answer_bind_and_start(&create, 91).await;

            h.played
                .send(&[binding_called(
                    91,
                    &json!({ "kind": "click", "id": 1, "handle": 7 }),
                )])
                .await;

            let mut saw_disarm = false;
            let mut click_answer: Option<Value> = None;
            while click_answer.is_none() {
                let cmd = h.next_command().await;
                match cmd["method"].as_str().unwrap_or("") {
                    "Runtime.evaluate" => {
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({ "result": { "type": "object", "objectId": "guard-b2-main" } }),
                            )])
                            .await;
                    }
                    "Storage.getCookies" => {
                        h.played
                            .send(&[replay::answer(&cmd, json!({ "cookies": [] }))])
                            .await;
                    }
                    "Input.dispatchMouseEvent" => {
                        panic!("click() must never dispatch mouse input after control taken: {cmd}");
                    }
                    "Runtime.callFunctionOn" => {
                        let decl = cmd["params"]["functionDeclaration"].as_str().unwrap_or("");
                        if decl.contains("this.check(") {
                            // Person takes control before `check_element` returns `Armed`.
                            control_tx.send_replace(Some("alice".to_owned()));
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "object", "value": { "state": "armed", "x": 100.0, "y": 200.0 } } }),
                                )])
                                .await;
                        } else if decl.contains("this.disarm()") {
                            saw_disarm = true;
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "object", "value": { "state": "uncertain", "observed": "aborted" } } }),
                                )])
                                .await;
                        } else if decl.contains("function answer(") {
                            assert!(
                                saw_disarm,
                                "guard::landed_on (this.disarm()) must complete BEFORE ANSWER(\"paused\")"
                            );
                            click_answer =
                                Some(cmd["params"]["arguments"][0]["value"]["value"].clone());
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "boolean", "value": true } }),
                                )])
                                .await;
                        } else {
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    origin_storage_value("https://consent.test", &[]),
                                )])
                                .await;
                        }
                    }
                    other => panic!("unexpected CDP command during B2 Subcase A: {other} ({cmd})"),
                }
            }
            assert!(saw_disarm);
            assert_eq!(click_answer, Some(json!("paused")));
            h.finish().await;
        }

        // Subcase B: child frame takes control inside `reach()` right after initial
        // `pointer(wait: 0)` — must skip `Input.dispatchMouseEvent(mouseMoved/mousePressed)`,
        // disarm the guard, restore lifted sheets, and reply `ANSWER(false)`.
        {
            let env = TestEnv::new();
            let (control_tx, control_rx) = watch::channel(None);
            let mut h = Harness::start_with_control_holder(&env, control_rx).await;

            h.played
                .send(&[frame_navigated("loader-b2-sub", WALL_URL)])
                .await;
            let create_main = h.next_command().await;
            assert_eq!(create_main["method"], "Page.createIsolatedWorld");
            h.answer_bind_and_start(&create_main, 91).await;

            h.played
                .send(&[child_frame_navigated(
                    "subframe-b2",
                    FRAME,
                    "loader-sub-b2",
                    "https://consent.test/sub",
                )])
                .await;
            let create_sub = h.next_command().await;
            assert_eq!(create_sub["method"], "Page.createIsolatedWorld");
            h.answer_bind_and_start(&create_sub, 92).await;

            h.played
                .send(&[binding_called(
                    92,
                    &json!({ "kind": "click", "id": 2, "handle": 9 }),
                )])
                .await;

            let mut saw_disarm = false;
            let mut click_answer: Option<Value> = None;
            while click_answer.is_none() {
                let cmd = h.next_command().await;
                match cmd["method"].as_str().unwrap_or("") {
                    "Runtime.evaluate" => {
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({ "result": { "type": "object", "objectId": "guard-b2-sub" } }),
                            )])
                            .await;
                    }
                    "DOM.getFrameOwner" => {
                        h.played
                            .send(&[replay::answer(&cmd, json!({ "backendNodeId": 42 }))])
                            .await;
                    }
                    "DOM.scrollIntoViewIfNeeded" => {
                        h.played.send(&[replay::answer(&cmd, json!({}))]).await;
                    }
                    "DOM.getBoxModel" => {
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({
                                    "model": {
                                        "content": [10.0, 20.0, 110.0, 20.0, 110.0, 120.0, 10.0, 120.0],
                                        "padding": [10.0, 20.0, 110.0, 20.0, 110.0, 120.0, 10.0, 120.0],
                                        "border": [10.0, 20.0, 110.0, 20.0, 110.0, 120.0, 10.0, 120.0],
                                        "margin": [10.0, 20.0, 110.0, 20.0, 110.0, 120.0, 10.0, 120.0],
                                        "width": 100,
                                        "height": 100,
                                    }
                                }),
                            )])
                            .await;
                    }
                    "Storage.getCookies" => {
                        h.played
                            .send(&[replay::answer(&cmd, json!({ "cookies": [] }))])
                            .await;
                    }
                    "Input.dispatchMouseEvent" => {
                        panic!("reach() must never dispatch mouseMoved/mousePressed after control taken: {cmd}");
                    }
                    "Runtime.callFunctionOn" => {
                        let decl = cmd["params"]["functionDeclaration"].as_str().unwrap_or("");
                        if decl.contains("this.check(") {
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "object", "value": { "state": "armed", "x": 20.0, "y": 30.0 } } }),
                                )])
                                .await;
                        } else if decl.contains("function pointer(") {
                            // Control taken during `reach()`'s initial watch before any `mouseMoved`.
                            control_tx.send_replace(Some("alice".to_owned()));
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "string", "value": "waiting" } }),
                                )])
                                .await;
                        } else if decl.contains("this.disarm()") {
                            saw_disarm = true;
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "object", "value": { "state": "uncertain", "observed": "aborted" } } }),
                                )])
                                .await;
                        } else if decl.contains("function answer(") {
                            assert!(saw_disarm, "child-frame click abort must disarm guard first");
                            click_answer =
                                Some(cmd["params"]["arguments"][0]["value"]["value"].clone());
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "boolean", "value": true } }),
                                )])
                                .await;
                        } else {
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    origin_storage_value("https://consent.test", &[]),
                                )])
                                .await;
                        }
                    }
                    other => panic!("unexpected CDP command during B2 Subcase B: {other} ({cmd})"),
                }
            }
            assert!(saw_disarm);
            assert_eq!(click_answer, Some(json!("paused")));
            h.finish().await;
        }

        // Subcase C: child frame takes control during `offset()` (`DOM.getFrameOwner`)
        // and immediately releases before `disarm` finishes — must still skip
        // `DOM.scrollIntoViewIfNeeded`, disarm guard, and reply `ANSWER("paused")`.
        {
            let env = TestEnv::new();
            let (control_tx, control_rx) = watch::channel(None);
            let mut h = Harness::start_with_control_holder(&env, control_rx).await;

            h.played
                .send(&[frame_navigated("loader-b2-offset", WALL_URL)])
                .await;
            let create_main = h.next_command().await;
            assert_eq!(create_main["method"], "Page.createIsolatedWorld");
            h.answer_bind_and_start(&create_main, 91).await;

            h.played
                .send(&[child_frame_navigated(
                    "subframe-b2-offset",
                    FRAME,
                    "loader-sub-b2-offset",
                    "https://consent.test/sub",
                )])
                .await;
            let create_sub = h.next_command().await;
            assert_eq!(create_sub["method"], "Page.createIsolatedWorld");
            h.answer_bind_and_start(&create_sub, 92).await;

            h.played
                .send(&[binding_called(
                    92,
                    &json!({ "kind": "click", "id": 3, "handle": 11 }),
                )])
                .await;

            let mut saw_disarm = false;
            let mut click_answer: Option<Value> = None;
            while click_answer.is_none() {
                let cmd = h.next_command().await;
                match cmd["method"].as_str().unwrap_or("") {
                    "Runtime.evaluate" => {
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({ "result": { "type": "object", "objectId": "guard-b2-offset" } }),
                            )])
                            .await;
                    }
                    "DOM.getFrameOwner" => {
                        // Control taken mid-offset; `frame_owner_origin` fails and offset returns Paused.
                        control_tx.send_replace(Some("alice".to_owned()));
                        h.played
                            .send(&[json!({
                                "id": cmd["id"],
                                "error": { "code": -32000, "message": "owner busy" },
                            })])
                            .await;
                    }
                    "DOM.scrollIntoViewIfNeeded" | "Input.dispatchMouseEvent" => {
                        panic!("offset() abort must never scroll or click: {cmd}");
                    }
                    "Storage.getCookies" => {
                        h.played
                            .send(&[replay::answer(&cmd, json!({ "cookies": [] }))])
                            .await;
                    }
                    "Runtime.callFunctionOn" => {
                        let decl = cmd["params"]["functionDeclaration"].as_str().unwrap_or("");
                        if decl.contains("this.check(") {
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "object", "value": { "state": "armed", "x": 20.0, "y": 30.0 } } }),
                                )])
                                .await;
                        } else if decl.contains("this.disarm()") {
                            // Release control right before disarm resolves: Paused must survive!
                            control_tx.send_replace(None);
                            saw_disarm = true;
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "object", "value": { "state": "uncertain", "observed": "aborted" } } }),
                                )])
                                .await;
                        } else if decl.contains("function answer(") {
                            assert!(saw_disarm, "offset abort must disarm guard first");
                            click_answer =
                                Some(cmd["params"]["arguments"][0]["value"]["value"].clone());
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "boolean", "value": true } }),
                                )])
                                .await;
                        } else {
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    origin_storage_value("https://consent.test", &[]),
                                )])
                                .await;
                        }
                    }
                    other => panic!("unexpected CDP command during B2 Subcase C: {other} ({cmd})"),
                }
            }
            assert!(saw_disarm);
            assert_eq!(click_answer, Some(json!("paused")));
            h.finish().await;
        }
    });
}

/// Regression for R7 B3: `eval_wall_decision()` and `frame_prompt_answer()`
/// re-check `control_holder` immediately after every async CDP `.await` so
/// taking Live view control mid-`SERVED_CONTENT_READ`, mid-`snapshot_consent_state`,
/// or mid-`document_url_in` returns `"paused"` with zero `wall_consent` CSS,
/// `UNLOCK_WALL`, `WALL_ALLOWANCE_USED`, `pending_accept_snapshot`, or
/// `TopFrameWall` side effects.
#[test]
fn wall_and_frame_prompt_recheck_control_holder_after_cdp_awaits() {
    runtime().block_on(async {
        // Subcase A: `wall.domains` TOCTOU across `read_served_content(...).await`.
        {
            let env = TestEnv::new();
            env.user_configuration("[settings.wall]\ndomains = [\"consent.test\"]\n");
            let settings = json!({ "consent": { "handling": "answer" } })
                .as_object()
                .cloned()
                .unwrap();
            let (control_tx, control_rx) = watch::channel(None);
            let mut h = Harness::start_with(&env, settings, control_rx).await;
            h.sheets.styled_main();

            h.played
                .send(&[frame_navigated("loader-b3-wall", WALL_URL)])
                .await;
            let create = h.next_command().await;
            assert_eq!(create["method"], "Page.createIsolatedWorld");
            h.answer_bind_and_start(&create, 91).await;

            h.played
                .send(&[binding_called(
                    91,
                    &json!({
                        "kind": "wall",
                        "id": 1,
                        "reason": "covers",
                        "selector": "#cmp-wall",
                    }),
                )])
                .await;

            let url_cmd = h.next_command().await;
            assert_eq!(url_cmd["method"], "Runtime.callFunctionOn");
            assert!(
                url_cmd["params"]["functionDeclaration"]
                    .as_str()
                    .is_some_and(|src| src.contains("function url(")),
                "expected document_url_in command, got {url_cmd}"
            );
            h.played
                .send(&[replay::answer(
                    &url_cmd,
                    json!({ "result": { "type": "string", "value": WALL_URL } }),
                )])
                .await;

            let served_cmd = h.next_command().await;
            assert!(
                served_cmd["params"]["functionDeclaration"]
                    .as_str()
                    .is_some_and(|src| src.contains("function servedContent(")),
                "expected read_served_content command, got {served_cmd}"
            );
            // Person takes control while `SERVED_CONTENT_READ` is in flight.
            control_tx.send_replace(Some("alice".to_owned()));
            h.played
                .send(&[replay::answer(
                    &served_cmd,
                    json!({
                        "result": {
                            "type": "object",
                            "value": { "paid_section_empty": false, "main_words": 240 }
                        }
                    }),
                )])
                .await;

            let mut wall_reply: Option<Value> = None;
            while wall_reply.is_none() {
                let cmd = h.next_command().await;
                match cmd["method"].as_str().unwrap_or("") {
                    "CSS.createStyleSheet" | "CSS.setStyleSheetText" => {
                        panic!(
                            "eval_wall_decision must not inject wall_consent CSS under control: {cmd}"
                        );
                    }
                    "Storage.getCookies" => {
                        h.played
                            .send(&[replay::answer(&cmd, json!({ "cookies": [] }))])
                            .await;
                    }
                    "Runtime.callFunctionOn" => {
                        let decl = cmd["params"]["functionDeclaration"].as_str().unwrap_or("");
                        if decl.contains("function answer(") {
                            wall_reply =
                                Some(cmd["params"]["arguments"][0]["value"]["value"].clone());
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "boolean", "value": true } }),
                                )])
                                .await;
                        } else if decl.contains("function setControl(") {
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "string", "value": "paused" } }),
                                )])
                                .await;
                        } else if decl.contains("overflow") || decl.contains("scroll") {
                            panic!(
                                "eval_wall_decision must not execute UNLOCK_WALL under control: {cmd}"
                            );
                        } else {
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    origin_storage_value("https://consent.test", &[]),
                                )])
                                .await;
                        }
                    }
                    other => panic!("unexpected CDP command during B3 Subcase A: {other} ({cmd})"),
                }
            }
            assert_eq!(wall_reply, Some(json!("paused")));
            assert_eq!(h.sheets.runner_hidden(), Vec::<String>::new());
            assert!(h.wall_cache_tags.lock().is_empty());
            assert!(
                h.live
                    .run
                    .engine
                    .audit()
                    .export()
                    .unwrap()
                    .iter()
                    .all(|e| e.entry.kind != goodfetch_protocol::needs_you::WALL_ALLOWANCE_USED.name),
                "must not audit WALL_ALLOWANCE_USED when paused"
            );
            h.finish().await;
        }

        // Subcase B: `consent.domains` TOCTOU across `snapshot_consent_state().await`.
        {
            let env = TestEnv::new();
            env.user_configuration("[settings.consent]\ndomains = [\"consent.test\"]\n");
            let settings = json!({ "consent": { "handling": "answer" } })
                .as_object()
                .cloned()
                .unwrap();
            let (control_tx, control_rx) = watch::channel(None);
            let mut h = Harness::start_with(&env, settings, control_rx).await;

            h.played
                .send(&[frame_navigated("loader-b3-accept", WALL_URL)])
                .await;
            let create = h.next_command().await;
            assert_eq!(create["method"], "Page.createIsolatedWorld");
            h.answer_bind_and_start(&create, 91).await;

            h.played
                .send(&[binding_called(
                    91,
                    &json!({ "kind": "wall", "id": 2, "reason": "covers" }),
                )])
                .await;

            let url_cmd = h.next_command().await;
            assert_eq!(url_cmd["method"], "Runtime.callFunctionOn");
            assert!(
                url_cmd["params"]["functionDeclaration"]
                    .as_str()
                    .is_some_and(|src| src.contains("function url(")),
                "expected document_url_in command, got {url_cmd}"
            );
            h.played
                .send(&[replay::answer(
                    &url_cmd,
                    json!({ "result": { "type": "string", "value": WALL_URL } }),
                )])
                .await;

            // Pause on `eval_wall_decision`'s `Storage.getCookies` while Alice takes control.
            let snap_cookies = h.next_command().await;
            assert_eq!(snap_cookies["method"], "Storage.getCookies");
            control_tx.send_replace(Some("alice".to_owned()));
            h.played
                .send(&[replay::answer(&snap_cookies, json!({ "cookies": [] }))])
                .await;

            let mut wall_reply: Option<Value> = None;
            while wall_reply.is_none() {
                let cmd = h.next_command().await;
                match cmd["method"].as_str().unwrap_or("") {
                    "Storage.getCookies" => {
                        h.played
                            .send(&[replay::answer(&cmd, json!({ "cookies": [] }))])
                            .await;
                    }
                    "Runtime.callFunctionOn" => {
                        let decl = cmd["params"]["functionDeclaration"].as_str().unwrap_or("");
                        if decl.contains("function answer(") {
                            wall_reply =
                                Some(cmd["params"]["arguments"][0]["value"]["value"].clone());
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "boolean", "value": true } }),
                                )])
                                .await;
                        } else if decl.contains("function setControl(") {
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "string", "value": "paused" } }),
                                )])
                                .await;
                        } else {
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    origin_storage_value("https://consent.test", &[]),
                                )])
                                .await;
                        }
                    }
                    other => panic!("unexpected CDP command during B3 Subcase B: {other} ({cmd})"),
                }
            }
            assert_eq!(wall_reply, Some(json!("paused")));
            h.finish().await;
        }

        // Subcase C: `frame_prompt_answer` TOCTOU across top-frame `document_url_in`
        // returning `None` after control is taken -> replies `"paused"` (not `"block"`)
        // and records zero `TopFrameWall`.
        {
            let env = TestEnv::new();
            let (control_tx, control_rx) = watch::channel(None);
            let mut h = Harness::start_with_control_holder(&env, control_rx).await;

            h.played
                .send(&[frame_navigated("loader-b3-fp", WALL_URL)])
                .await;
            let create_main = h.next_command().await;
            assert_eq!(create_main["method"], "Page.createIsolatedWorld");
            h.answer_bind_and_start(&create_main, 91).await;

            h.played
                .send(&[child_frame_navigated(
                    "subframe-b3",
                    FRAME,
                    "loader-sub-b3",
                    "https://consent.test/sub",
                )])
                .await;
            let create_sub = h.next_command().await;
            assert_eq!(create_sub["method"], "Page.createIsolatedWorld");
            h.answer_bind_and_start(&create_sub, 92).await;

            h.played
                .send(&[binding_called(
                    92,
                    &json!({ "kind": "frame_prompt", "id": 3, "pays": true }),
                )])
                .await;

            let (owner_inner, _) = answer_frame_rect_on(
                &mut h,
                91,
                json!({
                    "visible": true,
                    "left": 0.0,
                    "top": 0.0,
                    "right": 1280.0,
                    "bottom": 720.0,
                    "viewport_w": 1280.0,
                    "viewport_h": 720.0,
                    "center_hit": true,
                    "selector": "#cmp-iframe",
                }),
            )
            .await;
            assert_eq!(owner_inner, Value::Null);

            // Top-frame `document_url_in`: take control, then fail the URL read (`None`).
            let top_url_cmd = h.next_command().await;
            assert_eq!(top_url_cmd["method"], "Runtime.callFunctionOn");
            assert!(
                top_url_cmd["params"]["functionDeclaration"]
                    .as_str()
                    .is_some_and(|src| src.contains("function url(")),
                "expected top-frame document_url_in command, got {top_url_cmd}"
            );
            control_tx.send_replace(Some("alice".to_owned()));
            h.played
                .send(&[json!({
                    "id": top_url_cmd["id"],
                    "sessionId": top_url_cmd["sessionId"],
                    "error": { "code": -32000, "message": "context gone" },
                })])
                .await;

            // Drain both the `"paused"` reply and `drive_control_watch`'s
            // takeover snapshot + `SET_CONTROL(true)` across both frames so
            // `assert_no_command()` below is race-free.
            let mut fp_reply: Option<Value> = None;
            let mut set_control_seen = 0usize;
            while fp_reply.is_none() || set_control_seen < 2 {
                let cmd = h.next_command().await;
                match cmd["method"].as_str().unwrap_or("") {
                    "Storage.getCookies" => {
                        h.played
                            .send(&[replay::answer(&cmd, json!({ "cookies": [] }))])
                            .await;
                    }
                    "Runtime.callFunctionOn" => {
                        let decl = cmd["params"]["functionDeclaration"].as_str().unwrap_or("");
                        if decl.contains("function answer(") {
                            fp_reply =
                                Some(cmd["params"]["arguments"][0]["value"]["value"].clone());
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "boolean", "value": true } }),
                                )])
                                .await;
                        } else if decl.contains("function setControl(") {
                            set_control_seen += 1;
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "string", "value": "paused" } }),
                                )])
                                .await;
                        } else {
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    origin_storage_value("https://consent.test", &[]),
                                )])
                                .await;
                        }
                    }
                    other => panic!("unexpected CDP command during B3 Subcase C: {other} ({cmd})"),
                }
            }
            assert_eq!(fp_reply, Some(json!("paused")));
            // Unverified subframe Outcome(Wall) leaves `h.walls` empty (no TopFrameWall inserted).
            h.played
                .send(&[
                    binding_called(92, &wall_outcome("https://consent.test/sub")),
                    binding_called(92, &json!({ "kind": "settled" })),
                ])
                .await;
            h.assert_no_command().await;
            assert_eq!(h.walls.take(), None);
            h.finish().await;
        }
    });
}

/// Regression for R7 B5: during a force-takeover
/// (`Some("grant:g-alice") -> Some("grant:g-bob")`), `apply_control_change(true)`
/// aborts immediately before sending Alice's stale `SET_CONTROL(true, s_alice)`
/// to remaining frames, and Bob's `plan_takeover_command` advances previously-armed
/// frames to a fail-closed pending `s_pending` (`holder: "grant:g-bob", state: None`)
/// BEFORE running Bob's baseline capture so a click by Bob during capture
/// attributes strictly to Bob + unconfirmed scope (never Alice, never leaking
/// `session_auth`), while Alice's queued `s_alice` still resolves cleanly.
#[test]
fn force_takeover_aborts_stale_dispatch_and_advances_armed_frame_to_pending_seq_before_capture() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let (control_tx, control_rx) = watch::channel(None);
        let mut h = Harness::start_with_control_holder(&env, control_rx).await;

        h.played
            .send(&[frame_navigated("loader-b5", WALL_URL)])
            .await;
        let create_main = h.next_command().await;
        assert_eq!(create_main["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create_main, 91).await;

        h.played
            .send(&[child_frame_navigated(
                "subframe-b5",
                FRAME,
                "loader-sub-b5",
                "https://consent.test/sub",
            )])
            .await;
        let create_sub = h.next_command().await;
        assert_eq!(create_sub["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create_sub, 92).await;

        // Alice takes control with empty `[]` baseline.
        control_tx.send_replace(Some("grant:g-alice".to_owned()));
        answer_snapshot_commands(
            &mut h,
            vec![],
            origin_storage_value("https://consent.test", &[]),
        )
        .await;

        // Hold Alice's FIRST `SET_CONTROL(true, s_alice)` (one of ctx 91/92).
        let alice_f1 = h.next_command().await;
        assert_eq!(alice_f1["method"], "Runtime.callFunctionOn");
        assert_eq!(alice_f1["params"]["arguments"][0]["value"]["held"], json!(true));
        let armed_ctx = alice_f1["params"]["executionContextId"]
            .as_i64()
            .expect("armed context id");
        let s_alice = alice_f1["params"]["arguments"][0]["value"]["seq"]
            .as_u64()
            .expect("s_alice");

        // Bob force-takes control before Alice's dispatch reaches the second frame.
        control_tx.send_replace(Some("grant:g-bob".to_owned()));
        h.played
            .send(&[replay::answer(
                &alice_f1,
                json!({ "result": { "type": "string", "value": "paused" } }),
            )])
            .await;

        // Next command MUST be Bob's fail-closed pending `SET_CONTROL(true, s_pending)`
        // strictly on `armed_ctx` (NEVER Alice's `s_alice` on the second frame!).
        let bob_pending = h.next_command().await;
        assert_eq!(bob_pending["method"], "Runtime.callFunctionOn");
        assert_eq!(bob_pending["params"]["executionContextId"], json!(armed_ctx));
        assert_eq!(bob_pending["params"]["arguments"][0]["value"]["held"], json!(true));
        let s_pending = bob_pending["params"]["arguments"][0]["value"]["seq"]
            .as_u64()
            .expect("s_pending");
        assert!(
            s_pending > s_alice,
            "second frame must never receive stale s_alice={s_alice}; expected pending seq > s_alice, got {bob_pending}"
        );
        h.played
            .send(&[replay::answer(
                &bob_pending,
                json!({ "result": { "type": "string", "value": "unchanged" } }),
            )])
            .await;

        // Bob's baseline capture now starts; hold `Storage.getCookies`.
        let bob_cookies = h.next_command().await;
        assert_eq!(bob_cookies["method"], "Storage.getCookies");

        // Bob clicks Accept in `armed_ctx` while capture is in flight, tagging `s_pending`.
        h.played
            .send(&[binding_called(
                armed_ctx,
                &json!({
                    "kind": "person_answer",
                    "url": WALL_URL,
                    "answer": "accepted",
                    "rule": "heuristic",
                    "control_seq": s_pending,
                }),
            )])
            .await;

        await_person_consent_audit(&mut h).await;

        // Bob's click during capture must fail closed (never sweep `session_auth`)
        // and attribute strictly to `grant:g-bob` (never `grant:g-alice`).
        let recorded_consent = h.accepted_consent.lock().await;
        assert!(recorded_consent.is_empty());
        assert!(
            recorded_consent.has_unconfirmed_scope()
                && recorded_consent.unconfirmed_domains().contains("consent.test"),
            "Bob's click during capture must mark consent.test unconfirmed"
        );
        drop(recorded_consent);

        let entries = h.live.run.engine.audit().export().unwrap();
        assert!(
            entries.iter().any(|entry| {
                entry.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
                    && entry.entry.actor
                        == goodfetch_protocol::audit::Actor::Person {
                            name: "grant:g-bob".to_owned(),
                        }
                    && entry.entry.details["grant_id"] == json!("g-bob")
            }),
            "expected grant:g-bob attribution during capture, got: {entries:?}"
        );
        assert!(
            entries.iter().all(|entry| {
                entry.entry.actor
                    != goodfetch_protocol::audit::Actor::Person {
                        name: "grant:g-alice".to_owned(),
                    }
            }),
            "Bob's click must NEVER be attributed to Alice: {entries:?}"
        );

        // Complete Bob's baseline capture -> both frames receive `s_bob > s_pending`.
        h.played
            .send(&[replay::answer(
                &bob_cookies,
                json!({ "cookies": [consent_cookie("session_auth", "consent.test")] }),
            )])
            .await;
        let bob_storage = h.next_command().await;
        assert_eq!(bob_storage["method"], "Runtime.callFunctionOn");
        h.played
            .send(&[replay::answer(
                &bob_storage,
                origin_storage_value("https://consent.test", &[("auth_token", "keep-me")]),
            )])
            .await;
        for _ in 0..2 {
            let cmd = h.next_command().await;
            assert_eq!(cmd["method"], "Runtime.callFunctionOn");
            assert_eq!(cmd["params"]["arguments"][0]["value"]["held"], json!(true));
            let s_bob = cmd["params"]["arguments"][0]["value"]["seq"]
                .as_u64()
                .expect("s_bob");
            assert!(s_bob > s_pending);
            h.played
                .send(&[replay::answer(
                    &cmd,
                    json!({ "result": { "type": "string", "value": "paused" } }),
                )])
                .await;
        }

        h.finish().await;
    });
}

/// Regression for R7 N2: when a child frame's owning main-frame navigation
/// (`loader-old`) has already been superseded by a newer main navigation
/// (`loader-new`) while a person holds Live view control,
/// `prepare_begin_control` returns `None` instead of starting the superseded
/// child frame with `control_held: false` (`autoAction: "optOut"`).
#[test]
fn superseded_subframe_prepare_begin_control_skips_unpaused_start_during_control() {
    let env = TestEnv::new();
    runtime().block_on(async {
        let (_control_tx, control_rx) = watch::channel(Some("alice".to_owned()));
        let mut h = Harness::start_with_control_holder(&env, control_rx).await;
        h.assert_no_command().await;

        // 1. Main frame commits `loader-old` and starts under control.
        start_main_frame_with_control_snapshot(
            &mut h,
            "loader-old",
            "https://consent.test/old",
            91,
            vec![],
            origin_storage_value("https://consent.test", &[]),
        )
        .await;

        // 2. Child frame attaches under `loader-old` and pauses on `Runtime.addBinding`.
        h.played
            .send(&[child_frame_navigated(
                "subframe-stale",
                FRAME,
                "loader-sub-stale",
                "https://consent.test/sub-old",
            )])
            .await;
        let create_sub = h.next_command().await;
        assert_eq!(create_sub["method"], "Page.createIsolatedWorld");
        h.played
            .send(&[replay::answer(
                &create_sub,
                json!({ "executionContextId": 92 }),
            )])
            .await;
        let bind_sub = h.next_command().await;
        assert_eq!(bind_sub["method"], "Runtime.addBinding");

        // 3. Main frame navigates to `loader-new` (superseding `loader-old`),
        //    and starts under control on context 93.
        start_main_frame_with_control_snapshot(
            &mut h,
            "loader-new",
            WALL_URL,
            93,
            vec![],
            origin_storage_value("https://consent.test", &[]),
        )
        .await;

        // 4. Release the superseded subframe's `Runtime.addBinding`:
        //    `prepare_begin_control` must return `None` and emit ZERO `START`
        //    command for context 92 (never `START(control_held: false)`!).
        h.played.send(&[replay::answer(&bind_sub, json!({}))]).await;
        h.assert_no_command().await;

        h.finish().await;
    });
}

/// Regression for R8 B2 (`Message::Eval` TOCTOU) + R8 N1 (`PendingHandoff`
/// does not pre-mark unsent stale frames before `SET_CONTROL(true, s_pending)`
/// completes).
#[test]
fn eval_toctou_replies_paused_and_pending_handoff_marks_armed_only_on_completion() {
    runtime().block_on(async {
        // Part A: `Message::Eval` enters `main_world` while unheld; person takes
        // control while `main_world` is in flight and snippet evaluates to `false`
        // -> must reply `ANSWER("paused")` so runner does not emit false `Failed`.
        {
            let env = TestEnv::new();
            let (control_tx, control_rx) = watch::channel(None);
            let mut h = Harness::start_with_control_holder(&env, control_rx).await;

            h.played
                .send(&[frame_navigated("loader-r8-eval", WALL_URL)])
                .await;
            let create = h.next_command().await;
            assert_eq!(create["method"], "Page.createIsolatedWorld");
            h.answer_bind_and_start(&create, 91).await;

            h.played
                .send(&[binding_called(
                    91,
                    &json!({
                        "kind": "eval",
                        "id": 51,
                        "snippet": "EVAL_COOKIEBOT_3",
                        "code": "(() => false)()",
                    }),
                )])
                .await;

            let mut eval_reply: Option<Value> = None;
            while eval_reply.is_none() {
                let cmd = h.next_command().await;
                match cmd["method"].as_str().unwrap_or("") {
                    "Runtime.evaluate" => {
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({ "result": { "type": "object", "objectId": "doc-obj-1" } }),
                            )])
                            .await;
                    }
                    "DOM.describeNode" => {
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({
                                    "node": {
                                        "nodeId": 1,
                                        "backendNodeId": 77,
                                        "nodeType": 9,
                                        "nodeName": "#document",
                                        "localName": "",
                                        "nodeValue": "",
                                    }
                                }),
                            )])
                            .await;
                    }
                    "DOM.resolveNode" => {
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({ "object": { "type": "object", "objectId": "main-doc-1" } }),
                            )])
                            .await;
                    }
                    "Runtime.releaseObject" => {
                        h.played.send(&[replay::answer(&cmd, json!({}))]).await;
                    }
                    "Storage.getCookies" => {
                        h.played
                            .send(&[replay::answer(&cmd, json!({ "cookies": [] }))])
                            .await;
                    }
                    "Runtime.callFunctionOn" => {
                        let decl = cmd["params"]["functionDeclaration"].as_str().unwrap_or("");
                        if decl.contains("function answer(") {
                            eval_reply =
                                Some(cmd["params"]["arguments"][0]["value"]["value"].clone());
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "boolean", "value": true } }),
                                )])
                                .await;
                        } else if decl.contains("function setControl(") {
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "string", "value": "paused" } }),
                                )])
                                .await;
                        } else if cmd["params"]["objectId"] == json!("main-doc-1") {
                            // Control taken while main-world eval is in flight; eval returns false.
                            control_tx.send_replace(Some("alice".to_owned()));
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "boolean", "value": false } }),
                                )])
                                .await;
                        } else {
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    origin_storage_value("https://consent.test", &[]),
                                )])
                                .await;
                        }
                    }
                    other => panic!("unexpected CDP command during R8 Eval TOCTOU: {other} ({cmd})"),
                }
            }
            assert_eq!(eval_reply, Some(json!("paused")));
            h.finish().await;
        }

        // Part B (N1): Alice arms main (91) + subframe-1 (92). Bob force-takes
        // control; hold Bob's first pending `SET_CONTROL(true, s_pending_1)` on
        // the first frame while subframe-2 (93) finishes `Runtime.addBinding`
        // and enters `prepare_begin_control`. Because `commit_pending_handoff`
        // does not pre-mark unsent frames, `prepare_begin_control` MUST NOT
        // jump straight to `Storage.getCookies` while a stale armed frame is
        // still unadvanced.
        {
            let env = TestEnv::new();
            let (control_tx, control_rx) = watch::channel(None);
            let mut h = Harness::start_with_control_holder(&env, control_rx).await;

            h.played
                .send(&[frame_navigated("loader-n1", WALL_URL)])
                .await;
            let create_main = h.next_command().await;
            assert_eq!(create_main["method"], "Page.createIsolatedWorld");
            h.answer_bind_and_start(&create_main, 91).await;

            h.played
                .send(&[child_frame_navigated(
                    "subframe-n1-a",
                    FRAME,
                    "loader-sub-n1-a",
                    "https://consent.test/sub-a",
                )])
                .await;
            let create_sub_a = h.next_command().await;
            assert_eq!(create_sub_a["method"], "Page.createIsolatedWorld");
            h.answer_bind_and_start(&create_sub_a, 92).await;

            // Alice takes control and arms both 91 and 92.
            control_tx.send_replace(Some("grant:g-alice".to_owned()));
            answer_snapshot_commands(
                &mut h,
                vec![],
                origin_storage_value("https://consent.test", &[]),
            )
            .await;
            for _ in 0..2 {
                let cmd = h.next_command().await;
                assert_eq!(cmd["method"], "Runtime.callFunctionOn");
                assert_eq!(cmd["params"]["arguments"][0]["value"]["held"], json!(true));
                h.played
                    .send(&[replay::answer(
                        &cmd,
                        json!({ "result": { "type": "string", "value": "paused" } }),
                    )])
                    .await;
            }

            // Subframe-2 attaches under `loader-n1` and pauses on `Runtime.addBinding`.
            h.played
                .send(&[child_frame_navigated(
                    "subframe-n1-b",
                    FRAME,
                    "loader-sub-n1-b",
                    "https://consent.test/sub-b",
                )])
                .await;
            let create_sub_b = h.next_command().await;
            assert_eq!(create_sub_b["method"], "Page.createIsolatedWorld");
            h.played
                .send(&[replay::answer(
                    &create_sub_b,
                    json!({ "executionContextId": 93 }),
                )])
                .await;
            let bind_sub_b = h.next_command().await;
            assert_eq!(bind_sub_b["method"], "Runtime.addBinding");

            // Bob force-takes control: hold Bob's FIRST pending `SET_CONTROL(true)`.
            control_tx.send_replace(Some("grant:g-bob".to_owned()));
            let bob_pending_1 = h.next_command().await;
            assert_eq!(bob_pending_1["method"], "Runtime.callFunctionOn");
            assert!(
                bob_pending_1["params"]["functionDeclaration"]
                    .as_str()
                    .is_some_and(|src| src.starts_with("function setControl("))
            );
            assert_eq!(
                bob_pending_1["params"]["arguments"][0]["value"]["held"],
                json!(true)
            );

            // Release subframe-2's `Runtime.addBinding` while `bob_pending_1` is still in flight
            // and the second armed frame has not been sent yet. Next command MUST be another
            // pending `SET_CONTROL(true)` (NOT `Storage.getCookies`!).
            h.played
                .send(&[replay::answer(&bind_sub_b, json!({}))])
                .await;
            let next_cmd = h.next_command().await;
            assert_eq!(
                next_cmd["method"], "Runtime.callFunctionOn",
                "concurrent prepare_begin_control must not jump to Storage.getCookies before unsent stale frames complete pending handoff: {next_cmd}"
            );
            assert!(
                next_cmd["params"]["functionDeclaration"]
                    .as_str()
                    .is_some_and(|src| src.starts_with("function setControl(")),
                "expected pending SET_CONTROL before capture, got {next_cmd}"
            );
            assert_eq!(
                next_cmd["params"]["arguments"][0]["value"]["held"],
                json!(true)
            );

            // Complete both held pending handoffs and drain Bob's remaining commands cleanly.
            h.played
                .send(&[
                    replay::answer(
                        &bob_pending_1,
                        json!({ "result": { "type": "string", "value": "unchanged" } }),
                    ),
                    replay::answer(
                        &next_cmd,
                        json!({ "result": { "type": "string", "value": "unchanged" } }),
                    ),
                ])
                .await;

            let mut started_93 = false;
            let mut bob_committed_sent = 0usize;
            while !started_93 || bob_committed_sent < 3 {
                let cmd = h.next_command().await;
                match cmd["method"].as_str().unwrap_or("") {
                    "Storage.getCookies" => {
                        h.played
                            .send(&[replay::answer(&cmd, json!({ "cookies": [] }))])
                            .await;
                    }
                    "Runtime.callFunctionOn" => {
                        let decl = cmd["params"]["functionDeclaration"].as_str().unwrap_or("");
                        if decl.starts_with("function start(") {
                            assert_eq!(cmd["params"]["executionContextId"], json!(93));
                            started_93 = true;
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "string", "value": "started" } }),
                                )])
                                .await;
                        } else if decl.starts_with("function setControl(") {
                            let seq = cmd["params"]["arguments"][0]["value"]["seq"]
                                .as_u64()
                                .unwrap_or(0);
                            if seq > next_cmd["params"]["arguments"][0]["value"]["seq"]
                                .as_u64()
                                .unwrap_or(0)
                            {
                                bob_committed_sent += 1;
                            }
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    json!({ "result": { "type": "string", "value": "paused" } }),
                                )])
                                .await;
                        } else {
                            h.played
                                .send(&[replay::answer(
                                    &cmd,
                                    origin_storage_value("https://consent.test", &[]),
                                )])
                                .await;
                        }
                    }
                    other => panic!("unexpected CDP command draining N1 test: {other} ({cmd})"),
                }
            }
            h.finish().await;
        }
    });
}

/// Regression for R8 B2 (#1615): when a consent runner click or state-changing
/// main-world eval triggers an immediate same-page reload that moves the
/// originating loader into `past_loaders` (and destroys the eval context mid-
/// flight), `consent_intervened` must STILL latch on the active page, while a
/// late `Message::Outcome` naming that superseded loader stays rejected.
///
/// Covers: `story:6-255`
#[test]
fn click_and_eval_triggered_reload_still_latch_consent_intervened_when_loader_moves_to_past_loaders()
 {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.played
            .send(&[frame_navigated("loader-click-reload", WALL_URL)])
            .await;
        let create_1 = h.next_command().await;
        assert_eq!(create_1["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create_1, 72).await;

        // 1. Click triggers immediate reload (`loader-after-click`), moving
        //    `loader-click-reload` into `past_loaders` BEFORE `click()` returns `Landed`.
        h.played
            .send(&[binding_called(
                72,
                &json!({ "kind": "click", "id": 1, "handle": 7 }),
            )])
            .await;
        let mut saw_click_answer = false;
        let mut reloaded_after_click = false;
        let mut started_73 = false;
        while !saw_click_answer || !started_73 {
            let cmd = h.next_command().await;
            match cmd["method"].as_str() {
                Some("Runtime.evaluate") => {
                    h.played
                        .send(&[replay::answer(
                            &cmd,
                            json!({ "result": { "type": "object", "objectId": "guard-handle-7" } }),
                        )])
                        .await;
                }
                Some("Input.dispatchMouseEvent") => {
                    h.played.send(&[replay::answer(&cmd, json!({}))]).await;
                }
                Some("Page.createIsolatedWorld") => {
                    h.answer_bind_and_start(&cmd, 73).await;
                    started_73 = true;
                }
                Some("Runtime.callFunctionOn") => {
                    let decl = cmd["params"]["functionDeclaration"]
                        .as_str()
                        .unwrap_or_default();
                    if decl.contains("this.check(") {
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({ "result": { "type": "object", "value": { "state": "armed", "x": 120.0, "y": 240.0 } } }),
                            )])
                            .await;
                    } else if decl.contains("this.disarm()") {
                        assert!(!reloaded_after_click);
                        reloaded_after_click = true;
                        // Simulate reload committing `loader-after-click` while click disarm is in flight.
                        h.played
                            .send(&[frame_navigated(
                                "loader-after-click",
                                "https://consent.test/after-click",
                            )])
                            .await;
                        let create_2 = h.next_command().await;
                        assert_eq!(create_2["method"], "Page.createIsolatedWorld");
                        h.answer_bind_and_start(&create_2, 73).await;
                        started_73 = true;
                        assert_eq!(
                            h.walls.current_loader().as_deref(),
                            Some("loader-after-click"),
                            "loader-click-reload must already be in past_loaders before disarm answers"
                        );
                        // Context destroyed by the reload -> `guard::landed_on` treats as `Landed`.
                        h.played
                            .send(&[json!({
                                "id": cmd["id"],
                                "error": {
                                    "code": -32000,
                                    "message": "Execution context was destroyed.",
                                },
                            })])
                            .await;
                    } else if decl.contains("function answer(") {
                        assert_eq!(cmd["params"]["arguments"][0]["value"]["id"], json!(1));
                        assert_eq!(cmd["params"]["arguments"][0]["value"]["value"], json!(true));
                        saw_click_answer = true;
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({ "result": { "type": "boolean", "value": true } }),
                            )])
                            .await;
                    } else {
                        panic!("unexpected callFunctionOn in click reload test: {cmd}");
                    }
                }
                other => panic!("unexpected CDP command in click reload test: {other:?} ({cmd})"),
            }
        }
        assert!(
            h.walls.take_consent_intervened(),
            "click-triggered reload moving loader into past_loaders must still arm consent_intervened"
        );

        // Stale `Message::Outcome(Refused)` from the superseded context must stay rejected.
        h.played
            .send(&[binding_called(
                72,
                &json!({
                    "kind": "outcome",
                    "url": WALL_URL,
                    "action": "refused",
                    "rule": "Onetrust",
                }),
            )])
            .await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert!(
            !h.walls.take_consent_intervened(),
            "stale Outcome naming a superseded loader must not arm consent_intervened"
        );

        // 2. State-changing main-world eval whose context is destroyed mid-eval
        //    by its own reload must still arm `consent_intervened`.
        h.played
            .send(&[binding_called(
                73,
                &json!({
                    "kind": "eval",
                    "id": 2,
                    "snippet": "EVAL_COOKIEBOT_3",
                    "code": "Cookiebot.decline()",
                }),
            )])
            .await;
        let mut saw_eval_answer = false;
        let mut started_74 = false;
        while !saw_eval_answer || !started_74 {
            let cmd = h.next_command().await;
            match cmd["method"].as_str() {
                Some("Runtime.evaluate") => {
                    h.played
                        .send(&[replay::answer(
                            &cmd,
                            json!({ "result": { "type": "object", "objectId": "isolated-doc-73" } }),
                        )])
                        .await;
                }
                Some("DOM.describeNode") => {
                    h.played
                        .send(&[replay::answer(
                            &cmd,
                            json!({ "node": { "nodeId": 1, "backendNodeId": 42, "nodeType": 9, "nodeName": "#document", "localName": "", "nodeValue": "" } }),
                        )])
                        .await;
                }
                Some("DOM.resolveNode") => {
                    h.played
                        .send(&[replay::answer(
                            &cmd,
                            json!({ "object": { "type": "object", "objectId": "main-doc-73" } }),
                        )])
                        .await;
                }
                Some("Runtime.releaseObject") => {
                    h.played.send(&[replay::answer(&cmd, json!({}))]).await;
                }
                Some("Runtime.callFunctionOn") => {
                    let decl = cmd["params"]["functionDeclaration"]
                        .as_str()
                        .unwrap_or_default();
                    if decl.contains("Cookiebot.decline()") {
                        // Simulate reload committing `loader-after-eval` while main-world
                        // eval is in flight so `loader-after-click` moves into `past_loaders`
                        // before `Runtime.callFunctionOn` fails with context destroyed.
                        h.played
                            .send(&[frame_navigated(
                                "loader-after-eval",
                                "https://consent.test/after-eval",
                            )])
                            .await;
                        let create_3 = h.next_command().await;
                        assert_eq!(create_3["method"], "Page.createIsolatedWorld");
                        h.answer_bind_and_start(&create_3, 74).await;
                        started_74 = true;
                        assert_eq!(
                            h.walls.current_loader().as_deref(),
                            Some("loader-after-eval"),
                            "loader-after-click must already be in past_loaders before eval fails"
                        );
                        h.played
                            .send(&[json!({
                                "id": cmd["id"],
                                "error": {
                                    "code": -32000,
                                    "message": "Execution context was destroyed.",
                                },
                            })])
                            .await;
                    } else if decl.contains("function answer(") {
                        assert_eq!(cmd["params"]["arguments"][0]["value"]["id"], json!(2));
                        saw_eval_answer = true;
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({ "result": { "type": "boolean", "value": true } }),
                            )])
                            .await;
                    } else {
                        panic!("unexpected callFunctionOn in eval reload test: {cmd}");
                    }
                }
                other => panic!("unexpected CDP command in eval reload test: {other:?} ({cmd})"),
            }
        }
        assert!(
            h.walls.take_consent_intervened(),
            "state-changing main-world eval destroyed mid-eval by reload must arm consent_intervened"
        );

        h.finish().await;
    });
}

/// Regression for R8 delta TOCTOU (#1615): when a Request 1 consent click or
/// state-changing main-world eval completes after the page is released into
/// the Spare pool (`clear_for_release`) and reused for Request 2
/// (`activate_for_request` -> `replace_request(p2)` + `resume_from_spare()`),
/// `consent_intervened` must NOT latch on Request 2.
#[test]
fn stale_request_click_and_eval_after_spare_release_and_reuse_do_not_latch_request_2_consent_intervened()
 {
    let env = TestEnv::new();
    runtime().block_on(async {
        let mut h = Harness::start(&env).await;
        h.played
            .send(&[frame_navigated("loader-req-1", WALL_URL)])
            .await;
        let create_1 = h.next_command().await;
        assert_eq!(create_1["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create_1, 82).await;

        // 1. In-flight click on Request 1 completes after Spare release + reuse for Request 2.
        h.played
            .send(&[binding_called(
                82,
                &json!({ "kind": "click", "id": 1, "handle": 7 }),
            )])
            .await;
        let mut saw_click_answer = false;
        let mut reused_for_req_2 = false;
        let mut owner_req_2 = None;
        while !saw_click_answer {
            let cmd = h.next_command().await;
            match cmd["method"].as_str() {
                Some("Runtime.evaluate") => {
                    h.played
                        .send(&[replay::answer(
                            &cmd,
                            json!({ "result": { "type": "object", "objectId": "guard-handle-7" } }),
                        )])
                        .await;
                }
                Some("Input.dispatchMouseEvent") => {
                    h.played.send(&[replay::answer(&cmd, json!({}))]).await;
                }
                Some("Runtime.callFunctionOn") => {
                    let decl = cmd["params"]["functionDeclaration"]
                        .as_str()
                        .unwrap_or_default();
                    if decl.contains("this.check(") {
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({ "result": { "type": "object", "value": { "state": "armed", "x": 120.0, "y": 240.0 } } }),
                            )])
                            .await;
                    } else if decl.contains("this.disarm()") {
                        assert!(!reused_for_req_2);
                        reused_for_req_2 = true;
                        h.owner.clear_for_release();
                        owner_req_2 = Some(
                            h.owner
                                .activate_for_request(PageId("page-req-2".to_owned()), None),
                        );
                        h.played
                            .send(&[json!({
                                "id": cmd["id"],
                                "error": {
                                    "code": -32000,
                                    "message": "Execution context was destroyed.",
                                },
                            })])
                            .await;
                    } else if decl.contains("function answer(") {
                        assert_eq!(cmd["params"]["arguments"][0]["value"]["id"], json!(1));
                        assert_eq!(cmd["params"]["arguments"][0]["value"]["value"], json!(true));
                        saw_click_answer = true;
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({ "result": { "type": "boolean", "value": true } }),
                            )])
                            .await;
                    } else {
                        panic!("unexpected callFunctionOn in stale click reuse test: {cmd}");
                    }
                }
                other => panic!("unexpected CDP command in stale click reuse test: {other:?} ({cmd})"),
            }
        }
        assert!(
            !h.walls.take_consent_intervened(),
            "stale Request 1 click completing after replace_request(p2) + resume_from_spare() must not latch Request 2"
        );

        // 2. Navigate on Request 2, then release + reuse for Request 3 while a
        //    state-changing main-world eval from Request 2 is in flight.
        let owner_req_2 = owner_req_2.expect("Request 2 owner must exist");
        h.played
            .send(&[frame_navigated("loader-req-2", WALL_URL)])
            .await;
        let create_2 = h.next_command().await;
        assert_eq!(create_2["method"], "Page.createIsolatedWorld");
        h.answer_bind_and_start(&create_2, 83).await;

        h.played
            .send(&[binding_called(
                83,
                &json!({
                    "kind": "eval",
                    "id": 2,
                    "snippet": "EVAL_COOKIEBOT_3",
                    "code": "Cookiebot.decline()",
                }),
            )])
            .await;
        let mut saw_eval_answer = false;
        let mut reused_for_req_3 = false;
        let mut owner_req_3 = None;
        while !saw_eval_answer {
            let cmd = h.next_command().await;
            match cmd["method"].as_str() {
                Some("Runtime.evaluate") => {
                    h.played
                        .send(&[replay::answer(
                            &cmd,
                            json!({ "result": { "type": "object", "objectId": "isolated-doc-83" } }),
                        )])
                        .await;
                }
                Some("DOM.describeNode") => {
                    h.played
                        .send(&[replay::answer(
                            &cmd,
                            json!({ "node": { "nodeId": 1, "backendNodeId": 42, "nodeType": 9, "nodeName": "#document", "localName": "", "nodeValue": "" } }),
                        )])
                        .await;
                }
                Some("DOM.resolveNode") => {
                    h.played
                        .send(&[replay::answer(
                            &cmd,
                            json!({ "object": { "type": "object", "objectId": "main-doc-83" } }),
                        )])
                        .await;
                }
                Some("Runtime.releaseObject") => {
                    h.played.send(&[replay::answer(&cmd, json!({}))]).await;
                }
                Some("Runtime.callFunctionOn") => {
                    let decl = cmd["params"]["functionDeclaration"]
                        .as_str()
                        .unwrap_or_default();
                    if decl.contains("Cookiebot.decline()") {
                        assert!(!reused_for_req_3);
                        reused_for_req_3 = true;
                        owner_req_2.clear_for_release();
                        owner_req_3 = Some(
                            owner_req_2
                                .activate_for_request(PageId("page-req-3".to_owned()), None),
                        );
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({ "result": { "type": "boolean", "value": true } }),
                            )])
                            .await;
                    } else if decl.contains("function answer(") {
                        assert_eq!(cmd["params"]["arguments"][0]["value"]["id"], json!(2));
                        assert_eq!(cmd["params"]["arguments"][0]["value"]["value"], json!(true));
                        saw_eval_answer = true;
                        h.played
                            .send(&[replay::answer(
                                &cmd,
                                json!({ "result": { "type": "boolean", "value": true } }),
                            )])
                            .await;
                    } else {
                        panic!("unexpected callFunctionOn in stale eval reuse test: {cmd}");
                    }
                }
                other => panic!("unexpected CDP command in stale eval reuse test: {other:?} ({cmd})"),
            }
        }
        assert!(
            owner_req_3.is_some(),
            "Request 3 reuse must have run while eval was in flight"
        );
        assert!(
            !h.walls.take_consent_intervened(),
            "stale Request 2 eval completing after replace_request(p3) + resume_from_spare() must not latch Request 3"
        );

        h.finish().await;
    });
}
