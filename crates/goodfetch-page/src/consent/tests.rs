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
    accepted_consent: Arc<Mutex<ConsentAcceptedState>>,
    played: Played,
    engine: Served,
    connection: Served,
    session_tasks: TaskOwner,
}

impl Harness {
    async fn start(env: &TestEnv) -> Self {
        Self::start_with_settings(env, serde_json::Map::new()).await
    }

    async fn start_with_settings(env: &TestEnv, settings: serde_json::Map<String, Value>) -> Self {
        let page_id = PageId("page-consent-race".to_owned());
        let session_id = SessionId("session-consent-race".to_owned());
        let (live, mut engine) = LiveRun::start_with_settings(env, settings).await;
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
        let accepted_consent = Arc::new(Mutex::new(ConsentAcceptedState::default()));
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
                    accepted_consent: Arc::clone(&accepted_consent),
                    navigation_provenance: live.run.navigation_provenance.clone(),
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
            accepted_consent,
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
                    loader: Some("loader-1"),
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
            let verdict_fut = h.walls.verdict(Duration::from_secs(30), clock);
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
                ended = &mut verdict_fut => panic!("verdict resolved ({ended}) before accepted outcome finished recording"),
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
                ended = &mut verdict_fut => panic!("verdict resolved ({ended}) before localStorage snapshot finished"),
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
            assert!(ended);
        }

        // Immediately on verdict completion, both the Audit log entry and the
        // consent-set cookie diff are already recorded.
        let entries = h.live.run.engine.audit().export().unwrap();
        assert!(
            entries.iter().any(|entry| {
                entry.entry.kind == goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED.name
                    && entry.entry.details["domain"] == json!("consent.test")
                    && entry.entry.details["layer"] == json!("user_configuration")
            }),
            "expected consent_wall_accepted Audit entry immediately after verdict: {entries:?}"
        );
        let recorded_consent = h.accepted_consent.lock().await;
        assert!(
            !recorded_consent.is_empty(),
            "expected consent-set cookie diff to be recorded before verdict resolved"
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
            let verdict_fut = h.walls.verdict(Duration::from_secs(30), clock);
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
                ended = &mut verdict_fut => panic!("verdict resolved ({ended}) before post-accept snapshot started"),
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
                ended = &mut verdict_fut => panic!("verdict resolved ({ended}) before READ_PAGE_STORAGE was sent"),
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
            assert!(
                ended,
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
                    && entry.entry.details["layer"] == json!("user_configuration")
            }),
            "expected consent_wall_accepted Audit entry despite snapshot timeout: {entries:?}"
        );
        assert!(
            h.accepted_consent.lock().await.is_empty(),
            "expected consent-item diff to be skipped when post-accept snapshot times out"
        );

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
            let verdict_fut = h.walls.verdict(Duration::from_secs(10), clock);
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
                        assert!(ended, "verdict must settle once Sheet and Outcome complete");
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
            let verdict_fut = h.walls.verdict(Duration::from_secs(10), clock);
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
                        assert!(ended, "verdict must settle once Click and Outcome complete");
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
    let verdict_fut = h.walls.verdict(Duration::from_secs(10), clock);
    tokio::pin!(verdict_fut);
    h.played.send(events).await;
    loop {
        tokio::select! {
            biased;
            ended = &mut verdict_fut => {
                assert!(ended, "verdict must settle on {loader}");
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
#[expect(
    clippy::too_many_lines,
    reason = "drives main + subframe navigation, iframe click lift, deferred main-frame final hide, and restore over scripted CDP"
)]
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
        while !answered_click {
            let cmd = h.next_command().await;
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
                                !saw_restored_css,
                                "deferred main-frame sheet must not write CSS over CDP while lifted"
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
