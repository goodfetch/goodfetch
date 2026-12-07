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
use crate::consent_walls::{ConsentAcceptedState, Wall, Walls};
use crate::dialogs::Dialogs;
use crate::gesture_order::GestureOrder;
use crate::hiding::{Part, Sheets};
use crate::interception::tests::{hold_serving, session_side};
use crate::live_run::{LiveRun, Served, played_page};
use crate::page_events::tests::started as started_events;
use crate::page_owner::PageOwner;
use crate::page_owner::tests::parts as page_parts;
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
    played: Played,
    engine: Served,
    connection: Served,
    session_tasks: TaskOwner,
}

impl Harness {
    async fn start(env: &TestEnv) -> Self {
        let page_id = PageId("page-consent-race".to_owned());
        let session_id = SessionId("session-consent-race".to_owned());
        let (live, mut engine) = LiveRun::start(env).await;
        let (driver, mut played, mut connection) = played_page();
        let cell = Arc::new(watch::Sender::new(page_id.clone()));
        let (order, pointer) = GestureOrder::new();
        let parts = page_parts(
            (&cell, &driver, &live),
            &Dialogs::default(),
            (
                started_events(cell.subscribe(), &driver, &live),
                hold_serving(&cell.subscribe(), &session_side()),
            ),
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
        let walls = owner.consent_walls().clone();
        let sheets = Arc::new(Sheets::new(&driver, &live.run.identity));
        let consent = Consent::default();
        {
            let start_fut = consent.start(
                cell.subscribe(),
                (&driver, pointer),
                RunPowers {
                    identity: live.run.identity.clone(),
                    trace: live.run.trace.clone(),
                    run_index: live.run.engine.run_index().clone(),
                    audit: live.run.engine.audit().clone(),
                    accepted_consent: Arc::new(Mutex::new(ConsentAcceptedState::default())),
                },
                &sheets,
                &walls,
            );
            tokio::pin!(start_fut);
            loop {
                tokio::select! {
                    biased;
                    started = &mut start_fut => {
                        started.expect("Consent::start succeeds against scripted browser");
                        break;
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
        }
        Self {
            page_id,
            session_id,
            live,
            driver,
            owner,
            walls,
            sheets,
            played,
            engine,
            connection,
            session_tasks,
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
        let verdict_fut = self
            .walls
            .verdict(Duration::from_secs(30), self.live.run.identity.clock());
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
        assert!(ended);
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
#[expect(
    clippy::too_many_lines,
    reason = "steps through the full frameNavigated -> createIsolatedWorld -> addBinding -> START -> pageCheck CDP ordering sequence"
)]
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
            let verdict_fut = h
                .walls
                .verdict(Duration::from_secs(30), h.live.run.identity.clock());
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
        h.sheets
            .release_in_page(&FRAME.to_owned(), Some("loader-1"))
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
