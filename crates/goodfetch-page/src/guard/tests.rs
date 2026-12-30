//! The guard's check script and the guard name each step alike, and
//! press-and-hold dispatches its full CDP sequence and releases on error.
#![expect(
    clippy::disallowed_methods,
    reason = "unit tests seed Entropy directly (ADR 0059)"
)]

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::connection::{CLOSED, Form};
use goodfetch_protocol::page::actions::SelectOption;
use goodfetch_protocol::page::{FrameLocator, Locator, LocatorBy, LocatorStep, PageId, SessionId};
use goodfetch_protocol::settings::{SettingLimit, SettingsLayer};
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};

use super::check::compact::compact_bundle_into;
use super::check::{
    CHECK, CheckExtras, GUARD_BUNDLE, HOVER_EVENTS, LocatorQueryRef, Seen, Target, WaitBounds,
    argument, wait_argument,
};
use super::{Acted, Action, Request, SLICE, SentMark, Window, act, human};
use crate::cdp::CdpPage;
use crate::cdp::driver::replay;
use crate::dialogs::Dialogs;
use crate::gesture_order::{GestureOrder, TurnPriority};
use crate::human_input::{InputStyle, PageHumanInput, Point, ScrollStyle, Shapes, Viewport};
use crate::interception::tests::{hold_serving, hold_serving_with_state, session_side};
use crate::live_run::{LiveRun, Served, played_page};
use crate::page_events::tests::started;
use crate::page_owner::{PageOwner, tests as page_owner_tests};
use crate::page_reads::Turn;
use crate::page_value::{
    Admission, DocumentJudgment, DocumentResponse, LeaseCheck, LeaseEnded, Navigation,
    NavigationGate, PageValue, Permit, Sending,
};

/// Every step `check.js` waits on reads as the guard's `Step` of that
/// name, so a step renamed in the script fails here rather than leave the
/// guard's own reading of it, such as the hiding lift at `visible`, unrun.
#[test]
fn every_step_the_check_script_waits_on_reads_as_the_guards() {
    let named: Vec<&str> = CHECK
        .split("waiting(\"")
        .skip(1)
        .filter_map(|rest| rest.split_once('"').map(|(step, _)| step))
        .collect();

    let unread: Vec<&str> = named
        .iter()
        .copied()
        .filter(|step| {
            !matches!(
                serde_json::from_value::<Seen>(
                    json!({ "state": "waiting", "step": step, "observed": "" })
                ),
                Ok(Seen::Waiting { step: read, .. }) if read.as_str() == *step
            )
        })
        .collect();

    assert_eq!((named.is_empty(), unread), (false, Vec::<&str>::new()));
}

/// The guard reads a step the script does not name as no step at all.
#[test]
fn a_step_the_guard_does_not_know_does_not_read() {
    let seen = serde_json::from_value::<Seen>(
        json!({ "state": "waiting", "step": "shown", "observed": "" }),
    );

    assert!(seen.is_err());
}

/// Press-and-hold checks pointer readiness and routes its command counts
/// to `C3.commands.human_input` when human-like input is on.
#[test]
fn press_and_hold_checks_pointer_readiness_and_routes_human_input_counts() {
    let hold = Action::PressAndHold(Duration::from_millis(600));

    assert_eq!(hold.kind(), "pointer");
    assert_eq!(hold.commands(false), Row::ActionClickCommands);
    assert_eq!(hold.commands(true), Row::ActionHumanInputCommands);
}

/// Discovery clicks check pointer readiness and always count their commands on
/// `C3.commands.click_to_enqueue`, even when human-like input is on (#1475).
#[test]
fn click_to_enqueue_checks_pointer_readiness_and_counts_on_its_own_row() {
    let click = Action::ClickToEnqueue;

    assert_eq!(click.kind(), "pointer");
    assert_eq!(click.commands(false), Row::ActionClickToEnqueueCommands);
    assert_eq!(click.commands(true), Row::ActionClickToEnqueueCommands);
}

fn test_human_input(seed: u64) -> PageHumanInput {
    PageHumanInput::with_style(
        Entropy::seeded(seed),
        Arc::new(Shapes::GhostCursor),
        InputStyle::default(),
    )
}

/// Drives `human::press_and_hold` over a scripted CDP connection, returning
/// the sequence of `(event_type, buttons)` dispatched by `Input.dispatchMouseEvent`
/// and whether `press_and_hold` succeeded.
async fn run_press_and_hold(fail_drag: bool) -> (Result<(), String>, Vec<(String, i64)>) {
    let (driver, mut played, mut connection) = played_page();
    let (mut order, _asks) = GestureOrder::new();
    let (tx, rx) = oneshot::channel();
    order.ask(tx, TurnPriority::Normal { arrival_epoch: 0 });
    let granted = rx.await.expect("gesture turn granted");
    let mut turn = Turn::granted(
        CdpPage::of(&driver),
        driver.worlds().clone(),
        "locator.press_and_hold",
        granted,
    );
    let input = test_human_input(42);
    let clock = Clock::system();
    let end = clock.now() + Duration::from_secs(5);
    let target = Point { x: 420.0, y: 260.0 };
    let viewport = Viewport {
        width: 1280.0,
        height: 720.0,
    };

    let mut events = Vec::new();
    let mut saw_down = false;
    let mut failed_once = false;
    let outcome = {
        let action = human::press_and_hold(
            &mut turn,
            Some(&input),
            human::HoldSpec {
                target,
                viewport,
                hold: Duration::from_millis(350),
            },
            human::PaceDeadline { clock: &clock, end },
        );
        tokio::pin!(action);

        loop {
            tokio::select! {
                biased;
                res = &mut action => break res.map_err(|error| error.code().to_owned()),
                () = &mut connection => panic!("scripted page connection ended early"),
                command = played.command() => {
                    let method = command["method"].as_str().unwrap_or_default().to_owned();
                    match method.as_str() {
                        "Input.dispatchMouseEvent" => {
                            let kind = command["params"]["type"].as_str().unwrap().to_owned();
                            let buttons = command["params"]["buttons"].as_i64().unwrap_or(0);
                            if kind == "mousePressed" {
                                saw_down = true;
                            }
                            events.push((kind.clone(), buttons));
                            if fail_drag && saw_down && kind == "mouseMoved" && !failed_once {
                                failed_once = true;
                                played.send(&[json!({
                                    "id": command["id"],
                                    "sessionId": replay::SESSION,
                                    "error": { "code": -32000, "message": "drag failed" }
                                })]).await;
                            } else {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                        "Page.createIsolatedWorld" => {
                            played.send(&[replay::answer(&command, json!({ "executionContextId": 1 }))]).await;
                        }
                        "Runtime.evaluate" => {
                            played.send(&[replay::answer(
                                &command,
                                json!({ "result": { "type": "object", "objectId": "guard-1" } }),
                            )]).await;
                        }
                        "Runtime.callFunctionOn" => {
                            played.send(&[replay::answer(
                                &command,
                                json!({ "result": { "type": "object", "value": { "state": "landed" } } }),
                            )]).await;
                        }
                        other => {
                            let _ = Value::String(other.to_owned());
                            played.send(&[replay::answer(&command, json!({}))]).await;
                        }
                    }
                }
            }
        }
    };
    drop((turn, driver, played));
    connection.await;
    (outcome, events)
}

/// Human-like press-and-hold sends approach moves, `mousePressed`, dragged
/// micro-tremors with the left button held (`buttons == 1`), and
/// `mouseReleased`; if a drag fails mid-hold, best-effort `mouseReleased`
/// still goes out so no button stays stuck down.
#[test]
fn press_and_hold_dispatches_approach_down_tremors_and_releases_on_error() {
    let runtime = goodfetch_test_support::runtime();
    let (ok, events) = runtime.block_on(run_press_and_hold(false));
    assert!(ok.is_ok(), "{ok:?}");
    let down_pos = events
        .iter()
        .position(|(kind, _)| kind == "mousePressed")
        .expect("mousePressed sent");
    let up_pos = events
        .iter()
        .position(|(kind, _)| kind == "mouseReleased")
        .expect("mouseReleased sent");
    assert!(
        down_pos >= 1,
        "expected approach moves before press: {events:?}"
    );
    assert!(
        up_pos > down_pos,
        "expected release after press: {events:?}"
    );
    assert!(
        events[..down_pos]
            .iter()
            .all(|(kind, _)| kind == "mouseMoved"),
        "expected only mouseMoved before press: {events:?}"
    );
    assert!(
        !events[down_pos + 1..up_pos].is_empty()
            && events[down_pos + 1..up_pos]
                .iter()
                .all(|(kind, buttons)| kind == "mouseMoved" && *buttons == 1),
        "expected dragged tremors with buttons=1 during hold: {events:?}"
    );

    let (failed, failed_events) = runtime.block_on(run_press_and_hold(true));
    assert!(failed.is_err(), "expected drag error to surface");
    assert_eq!(
        failed_events.last().map(|(kind, _)| kind.as_str()),
        Some("mouseReleased"),
        "expected best-effort mouseReleased after drag error: {failed_events:?}"
    );
}

#[derive(Debug)]
struct AdmitsAll;

impl NavigationGate for AdmitsAll {
    fn admit<'a>(&'a self, _navigation: &'a Navigation) -> Admission<'a> {
        Box::pin(async { Ok(Permit::unlimited()) })
    }

    fn sending<'a>(&'a self, _url: &'a str) -> Sending<'a> {
        Box::pin(async {})
    }

    fn judge_document<'a>(&'a self, _response: &'a DocumentResponse<'a>) -> DocumentJudgment<'a> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn reads_document_body(&self) -> bool {
        false
    }
}

#[derive(Debug)]
struct ToggleLease(watch::Receiver<bool>);

impl LeaseCheck for ToggleLease {
    fn check(&self) -> Result<(), LeaseEnded> {
        if *self.0.borrow() {
            Ok(())
        } else {
            Err(LeaseEnded::Lost)
        }
    }

    fn withheld(&self, _ended: LeaseEnded, method: &str) -> CallError {
        crate::errors::page_closed(&PageId(method.to_owned()))
    }
}

/// When the page's lease ends mid-hold, both the tremor drag and the leased
/// `pointer_up` fail without hitting CDP; `HeldPointer::drop` must stay armed
/// and fire unleased `pointer_up_best_effort` at the last drag coordinate so
/// the mouse button never stays stuck down and `C1.pending_orphans` stays 0.
#[test]
fn press_and_hold_releases_pointer_best_effort_when_lease_ends_mid_hold() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let (lease_tx, lease_rx) = watch::channel(true);
        let (driver, mut played, mut connection) = played_page();
        let driver = driver.with_value(PageValue::new(AdmitsAll, ToggleLease(lease_rx)), clock);
        let (mut order, _asks) = GestureOrder::new();
        let (tx, rx) = oneshot::channel();
        order.ask(tx, TurnPriority::Normal { arrival_epoch: 0 });
        let granted = rx.await.expect("gesture turn granted");
        let mut turn = Turn::granted(
            CdpPage::of(&driver),
            driver.worlds().clone(),
            "locator.press_and_hold",
            granted,
        );
        let input = test_human_input(42);
        let end = clock.now() + Duration::from_secs(10);
        let target = Point { x: 420.0, y: 260.0 };
        let viewport = Viewport {
            width: 1280.0,
            height: 720.0,
        };

        let mut pressed = false;
        let mut last_drag: Option<(f64, f64)> = None;
        let mut released_at: Option<(f64, f64)> = None;
        let outcome = {
            let action = human::press_and_hold(
                &mut turn,
                Some(&input),
                human::HoldSpec {
                    target,
                    viewport,
                    hold: Duration::from_secs(2),
                },
                human::PaceDeadline { clock: &clock, end },
            );
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut connection => panic!("scripted page connection ended early"),
                    command = played.command() => {
                        if command["method"] == "Input.dispatchMouseEvent" {
                            let kind = command["params"]["type"].as_str().unwrap();
                            let x = command["params"]["x"].as_f64().unwrap();
                            let y = command["params"]["y"].as_f64().unwrap();
                            match kind {
                                "mousePressed" => pressed = true,
                                "mouseMoved" if pressed => {
                                    last_drag = Some((x, y));
                                    // Expire the lease after the first tremor drag so the next
                                    // tremor drag and the leased `pointer_up` are both withheld.
                                    let _ = lease_tx.send(false);
                                }
                                "mouseReleased" => released_at = Some((x, y)),
                                _ => {}
                            }
                        }
                        played.send(&[replay::answer(&command, json!({}))]).await;
                    }
                }
            }
        };
        assert!(outcome.is_err(), "expected lease loss error: {outcome:?}");
        let expected_release = last_drag.expect("expected at least one tremor drag before expiry");

        // Drain the unleased best-effort `mouseReleased` queued by `HeldPointer::drop`.
        if released_at.is_none() {
            let deadline = tokio::time::sleep(Duration::from_millis(250));
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    biased;
                    () = &mut deadline => break,
                    () = &mut connection => break,
                    command = played.command() => {
                        if command["method"] == "Input.dispatchMouseEvent"
                            && command["params"]["type"] == "mouseReleased"
                        {
                            released_at = Some((
                                command["params"]["x"].as_f64().unwrap(),
                                command["params"]["y"].as_f64().unwrap(),
                            ));
                            break;
                        }
                    }
                }
            }
        }
        assert_eq!(
            released_at,
            Some(expected_release),
            "expected unleased best-effort mouseReleased at last drag coordinate"
        );
        let work = driver.work().clone();
        drop((turn, driver, played));
        connection.await;
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

enum ScriptedCheck {
    Reply { delay: Duration, value: Value },
    Hang,
}

struct ActRun {
    outcome: Result<Acted, CallError>,
    slices_ms: Vec<u64>,
    input_events: usize,
    elapsed: Duration,
}

/// Builds a `guard::Request` for `locator.click` on `#target` with `timeout`.
fn click_request<'a>(
    timeout: Duration,
    live: &'a LiveRun,
    owner: &'a PageOwner,
    page_id: &'a PageId,
    session_id: &'a SessionId,
) -> Request<'a> {
    Request {
        operation: "locator.click",
        locator: crate::locator::LocatorRef::plain("#target"),
        handle: None,
        action: Action::Click(super::ClickOptions::default()),
        force: false,
        window: Window {
            limit: SettingLimit {
                key: "timeout.action".to_owned(),
                value: json!(u64::try_from(timeout.as_millis()).expect("timeout fits u64")),
                layer: SettingsLayer::Run,
                origin: None,
            },
            duration: timeout,
            spent: Duration::ZERO,
            progress: Some(live.run.progress.clone()),
        },
        form: Form::Catalog,
        hiding: owner.hidden(&live.run.trace, (page_id, session_id)),
        owner,
        arrival_epoch: owner.locator_handler_epoch(),
        sent: SentMark {
            window: &live.run.send_window,
            lease: None,
        },
        human_input: None,
        test_id_attribute: goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
        trace: None,
    }
}

/// Drives `guard::act` against a scripted CDP page on a paused clock so
/// deadline slicing, post-deadline refusal, and `last` preservation are
/// verified deterministically without real wall-clock waits.
async fn run_act_scripted(timeout: Duration, checks: Vec<ScriptedCheck>) -> ActRun {
    let clock = Clock::paused(SystemTime::UNIX_EPOCH);
    let env = TestEnv::new();
    let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
    let (driver, mut played, mut connection) = played_page();
    let page_id = PageId("page-1".to_owned());
    let session_id = SessionId("s-1".to_owned());
    let cell = Arc::new(watch::Sender::new(page_id.clone()));
    let parts = page_owner_tests::parts(
        (&cell, &driver, &live),
        &Dialogs::default(),
        (
            started(cell.subscribe(), &driver, &live),
            hold_serving(&cell.subscribe(), &session_side()),
        ),
    );
    let session_tasks = TaskOwner::root(BlockingPolicy::Inline);
    let owner = PageOwner::start(
        (&session_tasks, session_tasks.child()),
        &tracing::Span::none(),
        (parts, GestureOrder::new().0),
        CallError::new(
            &CLOSED,
            "the page is closed",
            &json!({ "page_id": page_id }),
        ),
        &Metrics::default(),
    );
    let request = click_request(timeout, &live, &owner, &page_id, &session_id);

    let start = clock.now();
    let mut script = VecDeque::from(checks);
    let mut slices_ms = Vec::new();
    let mut input_events = 0usize;
    let mut pending_reply: Option<(tokio::time::Instant, Value, Value)> = None;

    let outcome = {
        let action = act(&driver, request, &clock);
        tokio::pin!(action);
        loop {
            let reply_due = async {
                match &pending_reply {
                    Some((at, _, _)) => clock.sleep_until(*at).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                biased;
                res = &mut action => break res,
                () = &mut engine => panic!("engine ended before guard::act finished"),
                () = &mut connection => panic!("scripted page connection ended early"),
                () = reply_due => {
                    let (_, command, value) = pending_reply.take().expect("pending reply");
                    played
                        .send(&[replay::answer(
                            &command,
                            json!({ "result": { "type": "object", "value": value } }),
                        )])
                        .await;
                }
                command = played.command() => {
                    match command["method"].as_str().unwrap_or_default() {
                        "Page.createIsolatedWorld" => {
                            played
                                .send(&[replay::answer(&command, json!({ "executionContextId": 1 }))])
                                .await;
                        }
                        "Runtime.evaluate" => {
                            played
                                .send(&[replay::answer(
                                    &command,
                                    json!({ "result": { "type": "object", "objectId": "guard-1" } }),
                                )])
                                .await;
                        }
                        "Runtime.callFunctionOn" => {
                            let slice = command["params"]["arguments"][0]["value"]["slice"]
                                .as_u64()
                                .expect("check argument carries slice");
                            slices_ms.push(slice);
                            if let Some(ScriptedCheck::Reply { delay, value }) = script.pop_front()
                            {
                                pending_reply = Some((clock.now() + delay, command, value));
                            }
                        }
                        method => {
                            if method == "Input.dispatchMouseEvent" {
                                input_events += 1;
                            }
                            played.send(&[replay::answer(&command, json!({}))]).await;
                        }
                    }
                }
            }
        }
    };
    let elapsed = clock.now().saturating_duration_since(start);
    session_tasks.cancel();
    session_tasks.stop().await;
    drop((owner, live, driver, played));
    tokio::join!(engine, connection);
    ActRun {
        outcome,
        slices_ms,
        input_events,
        elapsed,
    }
}

/// `guard::act` shrinks each check slice to the remaining budget (`remaining.min(SLICE)`),
/// never overshoots `timeout.action` by a full `SLICE`, and preserves the final
/// `receives_events` observation when a check finishes at or just past expiry.
#[test]
fn guard_act_caps_each_slice_to_remaining_time_and_preserves_last_step() {
    let runtime = goodfetch_test_support::runtime();
    let covered = || {
        json!({
            "state": "waiting",
            "step": "receives_events",
            "observed": "<div id=\"overlay\"></div> would receive the event",
        })
    };

    // 1. `timeout.action > SLICE` (1100 ms): slice 1 gets 1000 ms, slice 2 gets 90 ms (not 1000 ms).
    let run = runtime.block_on(run_act_scripted(
        Duration::from_millis(1_100),
        vec![
            ScriptedCheck::Reply {
                delay: Duration::from_millis(1_010),
                value: covered(),
            },
            ScriptedCheck::Reply {
                delay: Duration::from_millis(95),
                value: covered(),
            },
        ],
    ));
    assert_eq!(run.slices_ms, vec![1_000, 90]);
    assert_eq!(run.elapsed, Duration::from_millis(1_105));
    let error = run.outcome.expect_err("expected deadline_exceeded");
    assert_eq!(error.code(), "deadline_exceeded");
    let details = error.details().expect("deadline details");
    assert_eq!(
        details.get("waited_for"),
        Some(&json!("target_receives_events"))
    );
    assert!(
        error.message().contains("<div id=\"overlay\"></div>"),
        "expected covering element preserved: {}",
        error.message()
    );

    // 2. `timeout.action == SLICE` (1000 ms): check finishing at 1015 ms preserves `receives_events`.
    let exact = runtime.block_on(run_act_scripted(
        SLICE,
        vec![ScriptedCheck::Reply {
            delay: Duration::from_millis(1_015),
            value: covered(),
        }],
    ));
    assert_eq!(exact.slices_ms, vec![1_000]);
    let error = exact.outcome.expect_err("expected deadline_exceeded");
    assert_eq!(error.code(), "deadline_exceeded");
    let details = error.details().expect("deadline details");
    assert_eq!(
        details.get("waited_for"),
        Some(&json!("target_receives_events"))
    );
    assert!(
        error.message().contains("<div id=\"overlay\"></div>"),
        "expected covering element preserved at exact SLICE: {}",
        error.message()
    );
}

/// If `check.js` returns `armed` after `timeout.action` has elapsed, `guard::act`
/// refuses to dispatch any input and returns `deadline_exceeded`.
#[test]
fn guard_act_never_executes_action_after_deadline_expiry() {
    let runtime = goodfetch_test_support::runtime();
    let run = runtime.block_on(run_act_scripted(
        Duration::from_millis(500),
        vec![ScriptedCheck::Reply {
            delay: Duration::from_millis(505),
            value: json!({
                "state": "armed",
                "x": 10.0,
                "y": 20.0,
                "width": 1280.0,
                "height": 720.0,
            }),
        }],
    ));
    assert_eq!(run.slices_ms, vec![500]);
    assert_eq!(run.input_events, 0, "must not dispatch input past deadline");
    let error = run.outcome.expect_err("expected deadline_exceeded");
    assert_eq!(error.code(), "deadline_exceeded");
}

/// If slice 1 records `receives_events` and slice 2 hangs, `guard::act` beats
/// `act`'s outer `left + SLICE` timer and preserves `receives_events`.
#[test]
fn guard_act_preserves_last_step_when_later_slice_hangs() {
    let runtime = goodfetch_test_support::runtime();
    let run = runtime.block_on(run_act_scripted(
        Duration::from_millis(1_200),
        vec![
            ScriptedCheck::Reply {
                delay: Duration::from_millis(1_000),
                value: json!({
                    "state": "waiting",
                    "step": "receives_events",
                    "observed": "<div id=\"overlay\"></div> would receive the event",
                }),
            },
            ScriptedCheck::Hang,
        ],
    ));
    assert_eq!(run.slices_ms, vec![1_000, 200]);
    assert!(
        run.elapsed < Duration::from_millis(1_200) + SLICE,
        "expected grace timeout before outer left + SLICE: {:?}",
        run.elapsed
    );
    let error = run.outcome.expect_err("expected deadline_exceeded");
    assert_eq!(error.code(), "deadline_exceeded");
    let details = error.details().expect("deadline details");
    assert_eq!(
        details.get("waited_for"),
        Some(&json!("target_receives_events"))
    );
    assert!(
        error.message().contains("<div id=\"overlay\"></div>"),
        "expected covering element preserved on later hang: {}",
        error.message()
    );
}

/// When slice 1 records `receives_events` and slice 2 consumes the remaining
/// budget returning `attached`, the zero-budget isolated-world probe timeout
/// must report `target_attached`, not the stale `target_receives_events`.
#[test]
fn guard_act_reports_latest_attached_step_when_budget_expires_before_isolated_probe() {
    let runtime = goodfetch_test_support::runtime();
    let run = runtime.block_on(run_act_scripted(
        Duration::from_millis(1_000),
        vec![
            ScriptedCheck::Reply {
                delay: Duration::from_millis(200),
                value: json!({
                    "state": "waiting",
                    "step": "receives_events",
                    "observed": "<div id=\"danger\"></div> would receive the event",
                }),
            },
            ScriptedCheck::Reply {
                delay: Duration::from_millis(800),
                value: json!({
                    "state": "waiting",
                    "step": "attached",
                    "observed": "matched no element",
                }),
            },
        ],
    ));
    let error = run.outcome.expect_err("expected deadline_exceeded");
    assert_eq!(error.code(), "deadline_exceeded");
    let details = error.details().expect("deadline details");
    assert_eq!(
        details.get("waited_for"),
        Some(&json!("target_attached")),
        "expected target_attached, got: {details:?}"
    );
}

/// `GUARD_BUNDLE` derefs to a static `&str` as consumed by CDP
/// `Runtime.evaluate`, exposes all four guard entrypoints (`check`, `disarm`,
/// `setValue`, `settled`), and stays compact so one-time bundle installation
/// stays well within the guard heap budget.
#[test]
fn guard_bundle_is_compact_and_exposes_all_guard_entrypoints() {
    let bundle: &str = &GUARD_BUNDLE;
    let bundle_again: &str = &GUARD_BUNDLE;

    assert_ne!(bundle, "");
    assert!(
        std::ptr::eq(bundle.as_ptr(), bundle_again.as_ptr()),
        "GUARD_BUNDLE must point to static read-only storage"
    );
    assert!(std::str::from_utf8(bundle.as_bytes()).is_ok());
    assert!(bundle.starts_with("(()=>{"));
    assert!(bundle.ends_with("})()"));
    assert!(bundle.contains("function resolveLocator("));
    assert!(bundle.contains("async function check("));
    assert!(bundle.contains("function disarm()"));
    assert!(bundle.contains("function setValue(value)"));
    assert!(bundle.contains("check(arg)"));
    assert!(bundle.contains("disarm()"));
    assert!(bundle.contains("setValue(value)"));
    assert!(bundle.contains("settled()"));
    assert!(bundle.contains("takeEvalTarget(i)"));
    assert!(bundle.contains("getEvalItem(i,n)"));
    assert!(bundle.contains("dropEvalTarget(i)"));
    assert!(
        bundle.len() < 48_000,
        "expected compacted GUARD_BUNDLE < 48_000 bytes, got {} bytes",
        bundle.len()
    );
}

/// The compile-time JS compactor preserves string/template/regex literals,
/// division, ASI-sensitive newlines, and non-mergeable operator spaces while
/// stripping comments and redundant whitespace.
#[test]
fn js_compactor_preserves_literals_regexes_and_asi() {
    let sample = ["/* header\n   block comment */\n\
         function demo(a, b) {\n\
           // line comment\n\
           const s = \"a // not comment /* */  b\";\n\
           const t = `head ${a ? \"}\" : `nested ${b}`} tail`;\n\
           const r = /a[/]b\\//gi;\n\
           const d = a / 2 + a++ / 2;\n\
           const u = a - -b + +b;\n\
           if (r.test(s + t)) {\n\
             return\n\
             d + u\n\
           }\n\
           return /ok/.test(s);\n\
         }\n"];
    let len = compact_bundle_into(&sample, None);
    let mut buf = vec![0u8; len];
    assert_eq!(compact_bundle_into(&sample, Some(&mut buf)), len);
    let compacted = String::from_utf8(buf).expect("valid UTF-8");

    assert!(!compacted.contains("header"));
    assert!(!compacted.contains("line comment"));
    assert!(compacted.contains("\"a // not comment /* */  b\""));
    assert!(compacted.contains("`head ${a?\"}\":`nested ${b}`} tail`"));
    assert!(compacted.contains("/a[/]b\\//gi"));
    assert!(compacted.contains("a / 2 + a++ / 2"));
    assert!(compacted.contains("a - -b + +b"));
    assert!(compacted.contains("return\nd + u"));
    assert!(compacted.contains("return /ok/.test(s);"));
}

/// Helper to compact a single JS snippet via `compact_bundle_into`.
fn compact_snippet(source: &str) -> String {
    let parts = [source];
    let len = compact_bundle_into(&parts, None);
    let mut buf = vec![0u8; len];
    assert_eq!(compact_bundle_into(&parts, Some(&mut buf)), len);
    String::from_utf8(buf).expect("compacted JS is valid UTF-8")
}

/// Statement-header `)` (`if`/`while`/`for`/`with`) and block `}` allow a
/// following regex literal, whereas grouping `)` and object/function
/// expression `}` treat `/` as division.
#[test]
fn js_compactor_distinguishes_regex_after_statement_headers_and_blocks_from_division() {
    assert!(compact_snippet("if (x) /a  b/.test(s);").contains("/a  b/.test(s);"));
    assert!(compact_snippet("if (x) /a = b/.test(s);").contains("/a = b/.test(s);"));
    assert!(compact_snippet("while (x) /a  b/.test(s);").contains("/a  b/.test(s);"));
    assert!(
        compact_snippet("for (let i = 0; i < 1; i++) /a  b/.test(s);").contains("/a  b/.test(s);")
    );
    assert!(compact_snippet("with (x) /a  b/.test(s);").contains("/a  b/.test(s);"));
    assert!(compact_snippet("{ foo(); }\n/a  b/.test(s);").contains("/a  b/.test(s);"));

    let with_quote = compact_snippet("if (x) /a'b/.test(s);\n// comment\nconst y = 1;");
    assert!(with_quote.contains("/a'b/.test(s);"), "got: {with_quote}");
    assert!(!with_quote.contains("comment"), "got: {with_quote}");
    assert!(with_quote.contains("const y=1;"), "got: {with_quote}");

    let div_paren = compact_snippet("const d = (x) / 2; // comment\nconst e = (y) / 3;");
    assert!(!div_paren.contains("comment"), "got: {div_paren}");
    assert!(div_paren.contains("const e=(y) / 3;"), "got: {div_paren}");

    let div_obj = compact_snippet("const o = { a: 1 } / 2; // comment\nconst k = 1;");
    assert!(!div_obj.contains("comment"), "got: {div_obj}");
    assert!(div_obj.contains("const k=1;"), "got: {div_obj}");

    let div_fn =
        compact_snippet("const f = function() { return 1; } / 2; // comment\nconst k = 1;");
    assert!(!div_fn.contains("comment"), "got: {div_fn}");
    assert!(div_fn.contains("const k=1;"), "got: {div_fn}");
}

/// Template `${...}` interpolations scan regex literals and comments using the
/// same lexical rules so quotes or braces inside them never corrupt template
/// boundaries.
#[test]
fn js_compactor_handles_regexes_and_comments_inside_template_interpolations() {
    let quote_in_regex =
        compact_snippet("const t = `${s.replace(/'/g, \"x\")} end`;\nconst y = 1;");
    assert!(
        quote_in_regex.contains('`') && quote_in_regex.contains(" end`;"),
        "got: {quote_in_regex}"
    );
    assert!(quote_in_regex.contains("/'/g"), "got: {quote_in_regex}");
    assert!(
        quote_in_regex.contains("const y=1;"),
        "got: {quote_in_regex}"
    );

    let brace_in_regex =
        compact_snippet("const t = `${s.replace(/}/g, \"x\")} end`;\nconst y = 1;");
    assert!(
        brace_in_regex.contains("/}/g") && brace_in_regex.contains(" end`;"),
        "got: {brace_in_regex}"
    );
    assert!(
        brace_in_regex.contains("const y=1;"),
        "got: {brace_in_regex}"
    );

    let brace_in_comment = compact_snippet("const t = `${/* } */ a} end`;\nconst y = 1;");
    assert!(!brace_in_comment.contains("/*"), "got: {brace_in_comment}");
    assert!(
        brace_in_comment.contains("${a} end`;"),
        "got: {brace_in_comment}"
    );
    assert!(
        brace_in_comment.contains("const y=1;"),
        "got: {brace_in_comment}"
    );
}

/// Non-ASCII identifiers set division context (not regex), and unterminated
/// `/*` block comments consume cleanly through EOF without leaking the final
/// byte as code.
#[test]
fn js_compactor_handles_non_ascii_identifiers_and_unterminated_block_comments() {
    let non_ascii = compact_snippet("const π = 4;\nconst h = π / 2; // comment\nconst k = π / 3;");
    assert!(!non_ascii.contains("comment"), "got: {non_ascii}");
    assert!(non_ascii.contains("const π=4;"), "got: {non_ascii}");
    assert!(non_ascii.contains("const h=π / 2;"), "got: {non_ascii}");
    assert!(non_ascii.contains("const k=π / 3;"), "got: {non_ascii}");

    let unterminated = compact_snippet("const x = 1; /* abc");
    assert_eq!(unterminated, "const x=1;");
}

/// Block `}` elides redundant newlines, arrow-function `=> { ... }` preserves
/// ASI newlines, unary/multiplicative/quote operators drop redundant spaces,
/// and `* *` keeps its separator so exponentiation `**` is never formed.
#[test]
fn js_compactor_elides_block_newlines_and_operator_spaces_safely() {
    let block =
        compact_snippet("if (a) { b(); }\nconst c = a !== \"x\" ? a * 2 : a % 2;\nreturn \"ok\";");
    assert_eq!(block, "if(a){b();}const c=a!==\"x\"?a*2:a%2;return\"ok\";");

    let arrow_asi = compact_snippet("const f = () => {\n  return 1;\n}\nfoo();");
    assert_eq!(arrow_asi, "const f=()=>{return 1;}\nfoo();");

    let mul_sep = compact_snippet("const p = a * * b;");
    assert!(mul_sep.contains("* *"), "got: {mul_sep}");
}

/// Ternary `: { ... }` / `: function() { ... }`, named/`extends` class
/// expressions, and contextual `of` identifiers before `/` preserve ASI
/// newlines and division lexing while `for (... of /re/)` and statement-level
/// blocks still compact cleanly.
#[test]
fn js_compactor_preserves_asi_and_division_on_ternary_class_expr_and_of() {
    let ternary_obj =
        compact_snippet("function f(c) {\n  const x = c ? 1 : { a: 2 }\n  return x\n}");
    assert_eq!(ternary_obj, "function f(c){const x=c?1:{a:2}\nreturn x}");

    let ternary_both =
        compact_snippet("function f(c) {\n  const x = c ? { a: 1 } : { b: 2 }\n  foo()\n}");
    assert_eq!(ternary_both, "function f(c){const x=c?{a:1}:{b:2}\nfoo()}");

    let ternary_fn = compact_snippet(
        "function f(c) {\n  const x = c ? 1 : function() { return 2 }\n  return x\n}",
    );
    assert_eq!(
        ternary_fn,
        "function f(c){const x=c?1:function(){return 2}\nreturn x}"
    );

    let ternary_else = compact_snippet("if (c) a ? b : { x: 1 }\nelse foo()");
    assert_eq!(ternary_else, "if(c)a?b:{x:1}\nelse foo()");

    let ternary_div = compact_snippet(
        "function f(c) {\n  const x = c ? 1 : { a: 2 } / 2; // comment\n  const y = 1;\n}",
    );
    assert!(!ternary_div.contains("comment"), "got: {ternary_div}");
    assert!(ternary_div.contains("const y=1;"), "got: {ternary_div}");

    let opt_chain_ternary =
        compact_snippet("function f(a, b) {\n  const x = a?.b ?? b ? 1 : { k: 2 }\n  return x\n}");
    assert_eq!(
        opt_chain_ternary,
        "function f(a,b){const x=a?.b??b?1:{k:2}\nreturn x}"
    );

    let decimal_ternary =
        compact_snippet("function f(c) {\n  const x = c ? .5 : { k: 2 }\n  return x\n}");
    assert_eq!(
        decimal_ternary,
        "function f(c){const x=c? .5:{k:2}\nreturn x}"
    );

    let named_class =
        compact_snippet("function f() {\n  const C = class Foo {\n    m() {}\n  }\n  return C\n}");
    assert_eq!(
        named_class,
        "function f(){const C=class Foo{m(){}}\nreturn C}"
    );

    let extends_class = compact_snippet("const C = class extends Base {\n  m() {}\n}\nbar()");
    assert_eq!(extends_class, "const C=class extends Base{m(){}}\nbar()");

    let call_extends_class =
        compact_snippet("const C = class Foo extends getBase({ x: 1 }) {\n  m() {}\n}\nbar()");
    assert_eq!(
        call_extends_class,
        "const C=class Foo extends getBase({x:1}){m(){}}\nbar()"
    );

    let nested_class_expr = compact_snippet("const C = class extends class {} {}\nbar()");
    assert_eq!(nested_class_expr, "const C=class extends class{}{}\nbar()");

    let class_decl = compact_snippet("class Foo {\n  m() {}\n}\nbar()");
    assert_eq!(class_decl, "class Foo{m(){}}bar()");

    let of_div = compact_snippet("const of = 10;\nconst x = of / 2;\nconst z = 4 / 2;");
    assert_eq!(of_div, "const of=10;const x=of / 2;const z=4 / 2;");

    let if_of_div = compact_snippet("if (of / 2 > 1) /a  b/.test(s);");
    assert_eq!(if_of_div, "if(of / 2>1) /a  b/.test(s);");

    let for_of_regex = compact_snippet("for (const x of /a  b/.exec(s)) { use(x); }");
    assert_eq!(for_of_regex, "for(const x of /a  b/.exec(s)){use(x);}");
}

/// `check::argument` serializes the exact wire JSON expected by `check.js`,
/// omitting default/absent optional fields.
#[test]
fn check_argument_serializes_exact_wire_json() {
    let minimal = argument(
        Target::Locator("#submit", None, &[]),
        "pointer",
        Duration::from_millis(1_000),
        false,
        goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
        CheckExtras::default(),
    );
    assert_eq!(
        serde_json::to_value(&minimal).expect("minimal argument serializes"),
        json!({
            "action": "pointer",
            "events": [
                "pointerdown",
                "mousedown",
                "pointerup",
                "mouseup",
                "click",
                "auxclick",
                "dblclick",
                "contextmenu",
            ],
            "slice": 1000,
            "selector": "#submit",
        })
    );

    let by = LocatorBy::TestId {
        test_id: goodfetch_protocol::page::LocatorText::Text("cta".to_owned()),
    };
    let steps = [LocatorStep::First];
    let options = [SelectOption {
        value: Some("fr".to_owned()),
        label: None,
        index: None,
    }];
    let click_offsets = [[0.1, -0.05], [-0.12, 0.08]];
    let full = argument(
        Target::Locator("", Some(&by), &steps),
        "hover",
        Duration::from_millis(250),
        true,
        "data-qa",
        CheckExtras {
            force: true,
            events: &HOVER_EVENTS,
            options: Some(&options),
            file_count: Some(1),
            click_offsets: Some(&click_offsets),
            ..CheckExtras::default()
        },
    );
    assert_eq!(
        serde_json::to_value(&full).expect("full argument serializes"),
        json!({
            "action": "hover",
            "events": ["pointermove", "mousemove", "pointerenter", "mouseenter"],
            "slice": 250,
            "human_scroll": true,
            "click_offsets": click_offsets,
            "force": true,
            "options": options,
            "file_count": 1,
            "test_id_attribute": "data-qa",
            "selector": "",
            "by": by,
            "steps": steps,
        })
    );

    let handle_arg = argument(
        Target::Handle(42),
        "pointer",
        Duration::from_millis(500),
        false,
        goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
        CheckExtras::default(),
    );
    assert_eq!(
        serde_json::to_value(&handle_arg).expect("handle argument serializes"),
        json!({
            "action": "pointer",
            "events": [
                "pointerdown",
                "mousedown",
                "pointerup",
                "mouseup",
                "click",
                "auxclick",
                "dblclick",
                "contextmenu",
            ],
            "slice": 500,
            "handle": 42,
            "preserve_mutated": true,
        })
    );
}

/// `check::wait_argument` serializes the exact wire JSON expected by
/// `check.js`, omitting default/absent optional fields.
#[test]
fn wait_argument_serializes_exact_wire_json() {
    let wait_minimal = wait_argument(
        LocatorQueryRef {
            selector: ".row",
            by: None,
            steps: &[],
        },
        "visible",
        WaitBounds::default(),
        Duration::from_millis(1_000),
        goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
    );
    assert_eq!(
        serde_json::to_value(&wait_minimal).expect("minimal wait argument serializes"),
        json!({
            "selector": ".row",
            "action": "visible",
            "slice": 1000,
        })
    );

    let by = LocatorBy::TestId {
        test_id: goodfetch_protocol::page::LocatorText::Text("cta".to_owned()),
    };
    let steps = [LocatorStep::First];
    let wait_full = wait_argument(
        LocatorQueryRef {
            selector: "",
            by: Some(&by),
            steps: &steps,
        },
        "count",
        WaitBounds {
            min: Some(1),
            max: Some(5),
        },
        Duration::from_millis(750),
        "data-qa",
    );
    assert_eq!(
        serde_json::to_value(&wait_full).expect("full wait argument serializes"),
        json!({
            "selector": "",
            "action": "count",
            "slice": 750,
            "by": by,
            "steps": steps,
            "test_id_attribute": "data-qa",
            "min": 1,
            "max": 5,
        })
    );
}

/// Human-like typing actions (`Fill`, `PressSequentially`, and their Secret
/// counterparts) route command counts to `C3.commands.human_typing` when
/// human-like input is active and keep `C3.commands.fill` / `C3.commands.press`
/// when off (ADR 0140, #1022).
///
/// Covers: `story:8-44`, `setting:stealth.human_input`
#[test]
fn human_typing_actions_route_to_human_typing_row_and_keep_plain_rows_unchanged() {
    let fill = Action::Fill("hello".to_owned());
    assert_eq!(fill.commands(false), Row::ActionFillCommands);
    assert_eq!(fill.commands(true), Row::ActionHumanTypingCommands);

    let seq = Action::PressSequentially {
        text: "abc".to_owned(),
        delay: Duration::ZERO,
    };
    assert_eq!(seq.commands(false), Row::ActionPressCommands);
    assert_eq!(seq.commands(true), Row::ActionHumanTypingCommands);

    // Clear stays on plain fill even when human_input is enabled.
    assert_eq!(Action::Clear.commands(false), Row::ActionFillCommands);
    assert_eq!(Action::Clear.commands(true), Row::ActionFillCommands);
}

/// Builds a scripted `Turn` + `PageDriver` + `Played` + connection driver for
/// human-input dispatch tests.
async fn scripted_turn(
    operation: &'static str,
) -> (
    crate::cdp::driver::PageDriver,
    replay::Played,
    impl std::future::Future<Output = ()>,
    Turn,
    GestureOrder,
) {
    let (driver, played, connection) = played_page();
    let (mut order, _asks) = GestureOrder::new();
    let (tx, rx) = oneshot::channel();
    order.ask(tx, TurnPriority::Normal { arrival_epoch: 0 });
    let granted = rx.await.expect("gesture turn granted");
    let turn = Turn::granted(
        CdpPage::of(&driver),
        driver.worlds().clone(),
        operation,
        granted,
    );
    (driver, played, connection, turn, order)
}

/// Human-like click emits approach moves, a non-zero hover-settle pause before
/// `mousePressed`, and a non-zero log-normal button hold dwell before
/// `mouseReleased`, verified deterministically via the paused `Clock`.
#[test]
fn human_click_emits_hover_settle_and_press_dwell_using_clock() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection, mut turn, _order) =
            scripted_turn("locator.click").await;
        let input = test_human_input(7);
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let end = clock.now() + Duration::from_secs(5);
        let target = Point { x: 320.0, y: 240.0 };
        let viewport = Viewport {
            width: 1280.0,
            height: 720.0,
        };

        let mut events: Vec<(String, tokio::time::Instant, f64, f64)> = Vec::new();
        let outcome = {
            let action = human::click(&mut turn, &input, (target, viewport), (&clock, end));
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut connection => panic!("scripted page connection ended early"),
                    command = played.command() => {
                        let reply = match command["method"].as_str().unwrap_or_default() {
                            "Input.dispatchMouseEvent" => {
                                let kind = command["params"]["type"].as_str().unwrap().to_owned();
                                let x = command["params"]["x"].as_f64().unwrap();
                                let y = command["params"]["y"].as_f64().unwrap();
                                events.push((kind, clock.now(), x, y));
                                json!({})
                            }
                            "Page.createIsolatedWorld" => json!({ "executionContextId": 1 }),
                            "Runtime.evaluate" => {
                                json!({ "result": { "type": "object", "objectId": "guard-1" } })
                            }
                            "Runtime.callFunctionOn" => {
                                json!({ "result": { "type": "object", "value": { "state": "landed" } } })
                            }
                            _ => json!({}),
                        };
                        played.send(&[replay::answer(&command, reply)]).await;
                    }
                }
            }
        };
        assert!(outcome.is_ok(), "{outcome:?}");
        let down_idx = events
            .iter()
            .position(|(kind, ..)| kind == "mousePressed")
            .expect("mousePressed sent");
        let up_idx = events
            .iter()
            .position(|(kind, ..)| kind == "mouseReleased")
            .expect("mouseReleased sent");
        assert!(down_idx >= 1, "expected approach moves before mousePressed");
        assert_eq!(up_idx, down_idx + 1, "expected mouseReleased right after mousePressed");
        let hover_settle = events[down_idx].1.saturating_duration_since(events[down_idx - 1].1);
        let press_dwell = events[up_idx].1.saturating_duration_since(events[down_idx].1);
        assert!(
            (Duration::from_millis(35)..=Duration::from_millis(140)).contains(&hover_settle),
            "hover_settle={hover_settle:?}"
        );
        assert!(
            (Duration::from_millis(55)..=Duration::from_millis(135)).contains(&press_dwell),
            "press_dwell={press_dwell:?}"
        );
        assert_eq!((events[down_idx].2, events[down_idx].3), (target.x, target.y));
        assert_eq!((events[up_idx].2, events[up_idx].3), (target.x, target.y));

        let work = driver.work().clone();
        drop((turn, driver, played));
        connection.await;
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// Dropping a human-like click future mid-dwell (after `mousePressed` is
/// acknowledged, while sleeping in `press_dwell`) queues a best-effort
/// `mouseReleased` and leaves zero `C1.pending_orphans`.
#[test]
fn human_click_dropped_mid_dwell_releases_pointer_without_pending_orphans() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection, mut turn, _order) =
            scripted_turn("locator.click").await;
        let input = test_human_input(19);
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let end = clock.now() + Duration::from_secs(5);
        let target = Point { x: 400.0, y: 220.0 };
        let viewport = Viewport {
            width: 1280.0,
            height: 720.0,
        };

        let mut down_at = None;
        let mut cancelled_at = None;
        let released_at = {
            let mut action = Some(Box::pin(human::click(
                &mut turn,
                &input,
                (target, viewport),
                (&clock, end),
            )));
            let mut cancel_timer: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
            loop {
                tokio::select! {
                    biased;
                    res = async {
                        match action.as_mut() {
                            Some(fut) => fut.await,
                            None => std::future::pending().await,
                        }
                    } => panic!("expected cancellation before completion, got {res:?}"),
                    () = async {
                        match cancel_timer.as_mut() {
                            Some(sleep) => sleep.await,
                            None => std::future::pending().await,
                        }
                    } => {
                        cancel_timer = None;
                        cancelled_at = Some(clock.now());
                        // Drop the click future mid-dwell (10 ms into >= 55 ms press_dwell).
                        action = None;
                    }
                    () = &mut connection => panic!("scripted page connection ended early"),
                    command = played.command() => {
                        if command["method"] == "Input.dispatchMouseEvent" {
                            let kind = command["params"]["type"].as_str().unwrap().to_owned();
                            let x = command["params"]["x"].as_f64().unwrap();
                            let y = command["params"]["y"].as_f64().unwrap();
                            if kind == "mousePressed" {
                                down_at = Some(clock.now());
                                played.send(&[replay::answer(&command, json!({}))]).await;
                                cancel_timer = Some(Box::pin(tokio::time::sleep(
                                    Duration::from_millis(10),
                                )));
                            } else if kind == "mouseReleased" && cancelled_at.is_some() {
                                break (x, y);
                            } else {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        } else {
                            played.send(&[replay::answer(&command, json!({}))]).await;
                        }
                    }
                }
            }
        };
        assert_eq!(released_at, (target.x, target.y));
        assert_eq!(
            cancelled_at
                .unwrap()
                .saturating_duration_since(down_at.unwrap()),
            Duration::from_millis(10)
        );
        let work = driver.work().clone();
        drop((turn, driver, played));
        connection.await;
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// Human-like `fill` emits separated `keyDown` and `keyUp` events with
/// non-zero log-normal dwell, runs `verifyFill`, and leaves zero orphans.
#[test]
fn human_fill_emits_split_key_dwell_and_verifies_value() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection, mut turn, _order) =
            scripted_turn("locator.fill").await;
        let input = test_human_input(3);
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let end = clock.now() + Duration::from_secs(10);

        let mut key_events: Vec<(String, String, tokio::time::Instant)> = Vec::new();
        let mut saw_verify = false;
        let outcome = {
            let action = human::fill(&mut turn, &input, "ab", (&clock, end));
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut connection => panic!("scripted page connection ended early"),
                    command = played.command() => {
                        let reply = match command["method"].as_str().unwrap_or_default() {
                            "Input.dispatchKeyEvent" => {
                                let kind = command["params"]["type"].as_str().unwrap().to_owned();
                                let key = command["params"]["key"].as_str().unwrap().to_owned();
                                key_events.push((kind, key, clock.now()));
                                json!({})
                            }
                            "Page.createIsolatedWorld" => json!({ "executionContextId": 1 }),
                            "Runtime.callFunctionOn" => {
                                saw_verify = true;
                                json!({ "result": { "type": "boolean", "value": true } })
                            }
                            _ => json!({}),
                        };
                        played.send(&[replay::answer(&command, reply)]).await;
                    }
                }
            }
        };
        assert!(outcome.is_ok(), "{outcome:?}");
        assert!(saw_verify, "expected verifyFill call after human::fill");
        assert!(
            key_events.len() >= 4 && key_events.len().is_multiple_of(2),
            "{key_events:?}"
        );
        // Track active depressed keys by key name so bounded digraph overlap
        // (`keyDown(a) -> keyDown(b) -> keyUp(a) -> keyUp(b)`) is validated
        // alongside every key's mechanical dwell.
        let mut active: std::collections::HashMap<String, tokio::time::Instant> =
            std::collections::HashMap::new();
        for (kind, key, at) in &key_events {
            if kind == "keyDown" || kind == "rawKeyDown" {
                assert!(
                    active.len() < 2,
                    "bounded digraph overlap must hold at most 2 keys simultaneously: {key_events:?}"
                );
                assert!(
                    active.insert(key.clone(), *at).is_none(),
                    "duplicate keyDown for {key:?}: {key_events:?}"
                );
            } else {
                assert_eq!(kind, "keyUp", "unexpected key event kind: {key_events:?}");
                let down_at = active
                    .remove(key)
                    .unwrap_or_else(|| panic!("keyUp without keyDown for {key:?}: {key_events:?}"));
                let dwell = at.saturating_duration_since(down_at);
                assert!(
                    (Duration::from_millis(55)..=Duration::from_millis(120)).contains(&dwell),
                    "unexpected key dwell {dwell:?} for {key:?}"
                );
            }
        }
        assert!(active.is_empty(), "every pressed key must be released: {active:?}");
        let work = driver.work().clone();
        drop((turn, driver, played));
        connection.await;
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// Dropping a human-like `press_sequentially` future mid-dwell sends a
/// best-effort `keyUp` for the depressed key and leaves zero `C1.pending_orphans`.
#[test]
fn human_press_sequentially_dropped_mid_dwell_releases_key_without_pending_orphans() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection, mut turn, _order) =
            scripted_turn("locator.press_sequentially").await;
        let input = test_human_input(5);
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let end = clock.now() + Duration::from_secs(10);

        let mut dropped_key = None;
        let mut cancelled = false;
        let released_key = {
            let mut action = Some(Box::pin(human::press_sequentially(
                &mut turn,
                &input,
                "xy\n",
                (&clock, end),
            )));
            let mut cancel_timer: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
            loop {
                tokio::select! {
                    biased;
                    res = async {
                        match action.as_mut() {
                            Some(fut) => fut.await,
                            None => std::future::pending().await,
                        }
                    } => panic!("expected cancellation mid-dwell, got {res:?}"),
                    () = async {
                        match cancel_timer.as_mut() {
                            Some(sleep) => sleep.await,
                            None => std::future::pending().await,
                        }
                    } => {
                        cancel_timer = None;
                        cancelled = true;
                        // Drop the typing future mid-dwell (10 ms into >= 55 ms key dwell).
                        action = None;
                    }
                    () = &mut connection => panic!("scripted page connection ended early"),
                    command = played.command() => {
                        if command["method"] == "Input.dispatchKeyEvent" {
                            let kind = command["params"]["type"].as_str().unwrap().to_owned();
                            let key = command["params"]["key"].as_str().unwrap().to_owned();
                            if dropped_key.is_none() && (kind == "keyDown" || kind == "rawKeyDown") {
                                dropped_key = Some(key);
                                played.send(&[replay::answer(&command, json!({}))]).await;
                                cancel_timer = Some(Box::pin(tokio::time::sleep(
                                    Duration::from_millis(10),
                                )));
                            } else if kind == "keyUp" && cancelled {
                                break key;
                            } else {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        } else {
                            played.send(&[replay::answer(&command, json!({}))]).await;
                        }
                    }
                }
            }
        };
        assert!(cancelled);
        assert_eq!(Some(released_key), dropped_key);
        let work = driver.work().clone();
        drop((turn, driver, played));
        connection.await;
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// Human-like press-and-hold emits correlated OU tremor drag moves and fires
/// `mouseReleased` at the final tremor coordinate with zero snap-back to the
/// initial target coordinate.
#[test]
fn human_press_and_hold_releases_at_final_tremor_coordinate_without_snap_back() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection, mut turn, _order) =
            scripted_turn("locator.press_and_hold").await;
        let input = test_human_input(11);
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let end = clock.now() + Duration::from_secs(10);
        let target = Point { x: 400.0, y: 300.0 };
        let viewport = Viewport {
            width: 1280.0,
            height: 720.0,
        };

        let mut drag_points: Vec<(f64, f64)> = Vec::new();
        let mut released_at: Option<(f64, f64)> = None;
        let mut pressed = false;
        let outcome = {
            let action = human::press_and_hold(
                &mut turn,
                Some(&input),
                human::HoldSpec {
                    target,
                    viewport,
                    hold: Duration::from_secs(2),
                },
                human::PaceDeadline { clock: &clock, end },
            );
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut connection => panic!("scripted page connection ended early"),
                    command = played.command() => {
                        let reply = match command["method"].as_str().unwrap_or_default() {
                            "Input.dispatchMouseEvent" => {
                                let kind = command["params"]["type"].as_str().unwrap();
                                let x = command["params"]["x"].as_f64().unwrap();
                                let y = command["params"]["y"].as_f64().unwrap();
                                match kind {
                                    "mousePressed" => pressed = true,
                                    "mouseMoved" if pressed => drag_points.push((x, y)),
                                    "mouseReleased" => released_at = Some((x, y)),
                                    _ => {}
                                }
                                json!({})
                            }
                            "Page.createIsolatedWorld" => json!({ "executionContextId": 1 }),
                            "Runtime.evaluate" => {
                                json!({ "result": { "type": "object", "objectId": "guard-1" } })
                            }
                            "Runtime.callFunctionOn" => {
                                json!({ "result": { "type": "object", "value": { "state": "landed" } } })
                            }
                            _ => json!({}),
                        };
                        played.send(&[replay::answer(&command, reply)]).await;
                    }
                }
            }
        };
        assert!(outcome.is_ok(), "{outcome:?}");
        let last_drag = *drag_points.last().expect("expected OU tremor drag moves");
        assert_ne!(last_drag, (target.x, target.y));
        assert_eq!(released_at, Some(last_drag));
        let last_point = Point {
            x: last_drag.0,
            y: last_drag.1,
        };
        // Subsequent gestures continue from the final tremor coordinate.
        let followup_scroll = input
            .wheel_plan((0.0, 200.0), viewport, Duration::from_secs(1))
            .await;
        let scroll_dist = (followup_scroll.anchor.x - last_point.x)
            .hypot(followup_scroll.anchor.y - last_point.y);
        assert!(
            scroll_dist <= 10.0,
            "expected subsequent scroll anchor near final tremor {last_point:?}, got {:?}",
            followup_scroll.anchor
        );
        let followup_click = input
            .click_plan(last_point, viewport, Duration::from_secs(1))
            .await;
        assert_eq!(
            followup_click.approach.len(),
            1,
            "pointer already at final tremor coordinate needs no multi-step approach"
        );
        let work = driver.work().clone();
        drop((turn, driver, played));
        connection.await;
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// Human-like scroll anchors wheel events near the tracked pointer coordinate
/// rather than the fixed viewport center `(640, 360)`.
#[test]
fn human_scroll_anchors_near_tracked_pointer_instead_of_viewport_center() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection, turn, _order) =
            scripted_turn("locator.scroll").await;
        let input = PageHumanInput::with_style(
            Entropy::seeded(23),
            Arc::new(Shapes::GhostCursor),
            InputStyle {
                scroll: ScrollStyle::TrackpadInertial,
                ..InputStyle::default()
            },
        );
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let end = clock.now() + Duration::from_secs(10);
        let target = Point { x: 220.0, y: 160.0 };
        let viewport = Viewport {
            width: 1280.0,
            height: 720.0,
        };

        // First move pointer via a click plan so the tracked pointer sits at `target`.
        let _ = input
            .click_plan(target, viewport, Duration::from_secs(2))
            .await;

        let mut wheel_events: Vec<(f64, f64, f64)> = Vec::new();
        let outcome = {
            let action = human::scroll(
                &turn,
                &input,
                human::ScrollSpec {
                    delta: (0.0, 600.0),
                    viewport,
                    anchor_override: None,
                },
                human::PaceDeadline { clock: &clock, end },
            );
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut connection => panic!("scripted page connection ended early"),
                    command = played.command() => {
                        if command["method"] == "Input.dispatchMouseEvent"
                            && command["params"]["type"] == "mouseWheel"
                        {
                            wheel_events.push((
                                command["params"]["x"].as_f64().unwrap(),
                                command["params"]["y"].as_f64().unwrap(),
                                command["params"]["deltaY"].as_f64().unwrap(),
                            ));
                        }
                        played.send(&[replay::answer(&command, json!({}))]).await;
                    }
                }
            }
        };
        assert!(outcome.is_ok(), "{outcome:?}");
        assert!(wheel_events.len() >= 4, "{wheel_events:?}");
        for &(x, y, _) in &wheel_events {
            let dist = (x - target.x).hypot(y - target.y);
            assert!(
                dist <= 10.0,
                "expected wheel anchored near {target:?}, got ({x}, {y})"
            );
            assert_ne!((x, y), (640.0, 360.0));
        }
        let sum_dy: f64 = wheel_events.iter().map(|(_, _, dy)| *dy).sum();
        assert!((sum_dy - 600.0).abs() < 1e-6, "sum_dy={sum_dy}");
        drop((turn, driver, played));
        connection.await;
    });
}

#[test]
fn human_scroll_honors_child_frame_anchor_override() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection, turn, _order) =
            scripted_turn("locator.scroll").await;
        let input = PageHumanInput::with_style(
            Entropy::seeded(23),
            Arc::new(Shapes::GhostCursor),
            InputStyle {
                scroll: ScrollStyle::TrackpadInertial,
                ..InputStyle::default()
            },
        );
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let end = clock.now() + Duration::from_secs(10);
        let viewport = Viewport {
            width: 1280.0,
            height: 720.0,
        };
        let child_anchor = (840.0, 510.0);

        // Move the tracked pointer elsewhere so only `anchor_override` can produce `child_anchor`.
        let _ = input
            .click_plan(
                Point { x: 120.0, y: 90.0 },
                viewport,
                Duration::from_secs(2),
            )
            .await;

        let mut wheel_events: Vec<(f64, f64, f64)> = Vec::new();
        let outcome = {
            let action = human::scroll(
                &turn,
                &input,
                human::ScrollSpec {
                    delta: (0.0, 480.0),
                    viewport,
                    anchor_override: Some(child_anchor),
                },
                human::PaceDeadline { clock: &clock, end },
            );
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut connection => panic!("scripted page connection ended early"),
                    command = played.command() => {
                        if command["method"] == "Input.dispatchMouseEvent"
                            && command["params"]["type"] == "mouseWheel"
                        {
                            wheel_events.push((
                                command["params"]["x"].as_f64().unwrap(),
                                command["params"]["y"].as_f64().unwrap(),
                                command["params"]["deltaY"].as_f64().unwrap(),
                            ));
                        }
                        played.send(&[replay::answer(&command, json!({}))]).await;
                    }
                }
            }
        };
        assert!(outcome.is_ok(), "{outcome:?}");
        assert!(wheel_events.len() >= 4, "{wheel_events:?}");
        for &(x, y, _) in &wheel_events {
            assert_eq!((x, y), child_anchor);
        }
        let sum_dy: f64 = wheel_events.iter().map(|(_, _, dy)| *dy).sum();
        assert!((sum_dy - 480.0).abs() < 1e-6, "sum_dy={sum_dy}");
        drop((turn, driver, played));
        connection.await;
    });
}

/// Human-like scroll actions route to `Row::ActionHumanInputCommands` so
/// `C3.commands.scroll_collect` stays unpolluted when human-like input is on.
#[test]
fn human_scroll_actions_route_to_human_input_row_leaving_scroll_collect_clean() {
    assert_eq!(Action::Scroll.commands(true), Row::ActionHumanInputCommands);
    assert_eq!(
        Action::ScrollIntoViewIfNeeded.commands(true),
        Row::ActionHumanInputCommands
    );
    assert_eq!(Action::Tap.commands(true), Row::ActionHumanInputCommands);
    assert_eq!(
        Action::Scroll.commands(false),
        Row::ActionScrollCollectCommands
    );
    assert_eq!(
        Action::ScrollIntoViewIfNeeded.commands(false),
        Row::ActionScrollCollectCommands
    );
}

/// Android mobile stealth touch taps emit bounded `radiusX`, `radiusY`, and
/// `force` on native CDP `Input.dispatchTouchEvent` (`touchStart`) without
/// injecting page-world IMU shims.
#[test]
fn android_mobile_tap_emits_cdp_touch_contact_geometry() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection, mut turn, _order) =
            scripted_turn("locator.tap").await;
        let input = PageHumanInput::with_style(
            Entropy::seeded(31),
            Arc::new(Shapes::GhostCursor),
            InputStyle {
                mobile_touch: true,
                ..InputStyle::default()
            },
        );
        let contact = input.touch_contact().await.expect("Android touch contact");
        let contact = crate::cdp::TouchContact {
            radius_x: contact.radius_x,
            radius_y: contact.radius_y,
            force: contact.force,
        };
        let call = crate::errors::Call::Action {
            operation: "locator.tap",
        };
        let mut touch_start = None;
        let cdp = CdpPage::of(&driver);
        let outcome = {
            let action =
                cdp.touch_tap_with_contact((180.0, 320.0), Some(contact), turn.devices(), &call);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut connection => panic!("scripted page connection ended early"),
                    command = played.command() => {
                        if command["method"] == "Input.dispatchTouchEvent"
                            && command["params"]["type"] == "touchStart"
                        {
                            touch_start = Some(command["params"]["touchPoints"][0].clone());
                        }
                        played.send(&[replay::answer(&command, json!({}))]).await;
                    }
                }
            }
        };
        assert!(outcome.is_ok(), "{outcome:?}");
        let point = touch_start.expect("touchStart point sent");
        let rx = point["radiusX"].as_f64().expect("radiusX");
        let ry = point["radiusY"].as_f64().expect("radiusY");
        let force = point["force"].as_f64().expect("force");
        assert!((8.0..=18.0).contains(&rx), "rx={rx}");
        assert!((9.0..=20.0).contains(&ry), "ry={ry}");
        assert!((0.25..=0.85).contains(&force), "force={force}");
        drop((turn, driver, played));
        connection.await;
    });
}

/// A delayed single left `Action::Click` under `stealth.human_input` routes
/// through human-like press-and-hold (approach, press, correlated tremor
/// moves, and release at the final tremor coordinate) and counts on
/// `Row::ActionHumanInputCommands` (#4619).
#[test]
fn delayed_left_click_under_human_input_routes_to_human_press_and_hold() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (driver, mut played, mut connection, mut turn, _order) =
            scripted_turn("locator.click").await;
        let input = test_human_input(19);
        let opts = super::ClickOptions {
            button: super::MouseButton::Left,
            click_count: 1,
            delay: Duration::from_millis(250),
        };
        assert_eq!(
            Action::Click(opts).commands(true),
            Row::ActionHumanInputCommands
        );
        let target = Point { x: 240.0, y: 180.0 };
        let viewport = Viewport {
            width: 1280.0,
            height: 720.0,
        };
        let clock = Clock::paused(std::time::UNIX_EPOCH);
        let end = clock.now() + Duration::from_secs(5);
        let mut events: Vec<(String, f64, f64)> = Vec::new();
        let outcome = {
            let action = human::press_and_hold(
                &mut turn,
                Some(&input),
                human::HoldSpec {
                    target,
                    viewport,
                    hold: opts.delay,
                },
                human::PaceDeadline { clock: &clock, end },
            );
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut connection => panic!("scripted page connection ended early"),
                    command = played.command() => {
                        let answer = match command["method"].as_str().unwrap_or_default() {
                            "Input.dispatchMouseEvent" => {
                                let kind = command["params"]["type"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .to_owned();
                                let x = command["params"]["x"].as_f64().unwrap_or_default();
                                let y = command["params"]["y"].as_f64().unwrap_or_default();
                                events.push((kind, x, y));
                                json!({})
                            }
                            "Page.createIsolatedWorld" => json!({ "executionContextId": 1 }),
                            "Runtime.evaluate" => {
                                json!({ "result": { "type": "object", "objectId": "guard-1" } })
                            }
                            "Runtime.callFunctionOn" => {
                                json!({ "result": { "type": "object", "value": { "state": "landed" } } })
                            }
                            _ => json!({}),
                        };
                        played.send(&[replay::answer(&command, answer)]).await;
                    }
                }
            }
        };
        assert!(outcome.is_ok(), "{outcome:?}");
        let down_idx = events
            .iter()
            .position(|(k, _, _)| k == "mousePressed")
            .expect("mousePressed sent");
        let up_idx = events
            .iter()
            .position(|(k, _, _)| k == "mouseReleased")
            .expect("mouseReleased sent");
        assert!(down_idx > 0, "approach moves precede mousePressed");
        assert!(
            up_idx > down_idx + 1,
            "250ms hold emits OU tremor moves before mouseReleased: {events:?}"
        );
        drop((turn, driver, played));
        connection.await;
    });
}

fn scripted_identity_reply(
    command: &Value,
    check_calls: &mut usize,
    seen_expected: &mut Vec<Option<Value>>,
) -> Value {
    match command["method"].as_str().unwrap_or_default() {
        "Page.createIsolatedWorld" => json!({ "executionContextId": 1 }),
        "Runtime.evaluate" => json!({ "result": { "type": "object", "objectId": "guard-1" } }),
        "Runtime.callFunctionOn" => {
            let func = command["params"]["functionDeclaration"]
                .as_str()
                .unwrap_or_default();
            if func.contains("this.check(") {
                let arg = &command["params"]["arguments"][0]["value"];
                seen_expected.push(arg.get("expected_identity").cloned());
                *check_calls += 1;
                let value = if *check_calls == 1 {
                    json!({
                        "state": "armed", "x": 50.0, "y": 50.0,
                        "width": 1280.0, "height": 720.0, "forced": false,
                        "identity": {
                            "tag": "button", "role": "button",
                            "type": "submit", "name": "Save",
                        },
                    })
                } else {
                    json!({
                        "state": "armed", "x": 60.0, "y": 60.0,
                        "width": 1280.0, "height": 720.0, "forced": false,
                    })
                };
                json!({ "result": { "type": "object", "value": value } })
            } else {
                let state = if *check_calls == 1 {
                    json!({ "state": "suppressed", "observed": "target moved" })
                } else {
                    json!({ "state": "landed" })
                };
                json!({ "result": { "type": "object", "value": state } })
            }
        }
        _ => json!({}),
    }
}

/// `guard::act` locks `verified_identity` from the first protected `Armed`
/// observation and passes `expected_identity` to subsequent checks on retry
/// so a materially different substitute cannot be armed (#4782).
#[test]
fn guard_act_carries_verified_identity_across_protected_retries() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let page_id = PageId("page-1".to_owned());
        let session_id = SessionId("s-1".to_owned());
        let cell = Arc::new(watch::Sender::new(page_id.clone()));
        let parts = page_owner_tests::parts(
            (&cell, &driver, &live),
            &Dialogs::default(),
            (
                started(cell.subscribe(), &driver, &live),
                hold_serving(&cell.subscribe(), &session_side()),
            ),
        );
        let session_tasks = TaskOwner::root(BlockingPolicy::Inline);
        let owner = PageOwner::start(
            (&session_tasks, session_tasks.child()),
            &tracing::Span::none(),
            (parts, GestureOrder::new().0),
            CallError::new(
                &CLOSED,
                "the page is closed",
                &json!({ "page_id": page_id }),
            ),
            &Metrics::default(),
        );
        let request = click_request(Duration::from_millis(500), &live, &owner, &page_id, &session_id);
        let mut seen_expected = Vec::new();
        let mut check_calls = 0usize;

        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let reply = scripted_identity_reply(&command, &mut check_calls, &mut seen_expected);
                        played.send(&[replay::answer(&command, reply)]).await;
                    }
                }
            }
        };
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(
            seen_expected,
            vec![
                None,
                Some(json!({
                    "tag": "button",
                    "role": "button",
                    "type": "submit",
                    "name": "Save",
                })),
            ]
        );
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
    });
}

/// Answers one scripted CDP command for [`run_scripted_disarm`].
async fn handle_scripted_disarm_command(
    played: &mut replay::Played,
    command: &Value,
    disarm_reply: Option<&Value>,
    event_to_send: &mut Option<Value>,
    counts: &mut (usize, usize),
) {
    let method = command["method"].as_str().unwrap_or_default();
    match method {
        "Page.createIsolatedWorld" => {
            played
                .send(&[replay::answer(command, json!({ "executionContextId": 1 }))])
                .await;
        }
        "Runtime.evaluate" => {
            played
                .send(&[replay::answer(
                    command,
                    json!({ "result": { "type": "object", "objectId": "guard-1" } }),
                )])
                .await;
        }
        "DOM.getDocument" => {
            played
                .send(&[replay::answer(command, empty_dom_root())])
                .await;
        }
        "Input.dispatchMouseEvent" => {
            if command["params"]["type"] == "mousePressed" {
                counts.1 += 1;
            }
            played.send(&[replay::answer(command, json!({}))]).await;
        }
        "Runtime.callFunctionOn" => {
            let func = command["params"]["functionDeclaration"]
                .as_str()
                .unwrap_or_default();
            if func.contains("this.check(") {
                counts.0 += 1;
                let arg = &command["params"]["arguments"][0]["value"];
                if arg["action"] == "drag_target" {
                    // First target check records the last waiting state; second hangs so paused clock expires cleanly.
                    if counts.0 == 2 {
                        let value = json!({ "state": "waiting", "step": "attached", "observed": "no drop target" });
                        played
                            .send(&[replay::answer(
                                command,
                                json!({ "result": { "type": "object", "value": value } }),
                            )])
                            .await;
                    }
                } else {
                    let value = json!({ "state": "armed", "x": 50.0, "y": 50.0, "width": 1280.0, "height": 720.0, "forced": false });
                    played
                        .send(&[replay::answer(
                            command,
                            json!({ "result": { "type": "object", "value": value } }),
                        )])
                        .await;
                }
            } else if func.contains("this.disarm()") {
                match (event_to_send.take(), disarm_reply) {
                    (Some(ev), Some(reply)) => {
                        played
                            .send(&[
                                ev,
                                replay::answer(
                                    command,
                                    json!({ "result": { "type": "object", "value": reply } }),
                                ),
                            ])
                            .await;
                    }
                    (None, Some(reply)) => {
                        played
                            .send(&[replay::answer(
                                command,
                                json!({ "result": { "type": "object", "value": reply } }),
                            )])
                            .await;
                    }
                    (Some(ev), None) => {
                        played.send(&[ev]).await;
                    }
                    (None, None) => {}
                }
            } else {
                played.send(&[replay::answer(command, json!({}))]).await;
            }
        }
        _ => {
            played.send(&[replay::answer(command, json!({}))]).await;
        }
    }
}

/// Drives `guard::act` against a scripted CDP page where `disarm` replies with
/// `disarm_reply` (or sends an optional event before `disarm` returns
/// `missing`, or hangs on `disarm` when `disarm_reply` is `None`).
async fn run_scripted_disarm(
    request_action: Action,
    disarm_reply: Option<Value>,
    event_before_disarm: Option<Value>,
) -> (Result<Acted, CallError>, usize, usize) {
    let clock = Clock::paused(SystemTime::UNIX_EPOCH);
    let env = TestEnv::new();
    let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
    let (driver, mut played, mut connection) = played_page();
    let page_id = PageId("page-1".to_owned());
    let session_id = SessionId("s-1".to_owned());
    let cell = Arc::new(watch::Sender::new(page_id.clone()));
    let parts = page_owner_tests::parts(
        (&cell, &driver, &live),
        &Dialogs::default(),
        (
            started(cell.subscribe(), &driver, &live),
            hold_serving(&cell.subscribe(), &session_side()),
        ),
    );
    let session_tasks = TaskOwner::root(BlockingPolicy::Inline);
    let owner = PageOwner::start(
        (&session_tasks, session_tasks.child()),
        &tracing::Span::none(),
        (parts, GestureOrder::new().0),
        CallError::new(
            &CLOSED,
            "the page is closed",
            &json!({ "page_id": page_id }),
        ),
        &Metrics::default(),
    );
    let mut request = click_request(
        Duration::from_millis(200),
        &live,
        &owner,
        &page_id,
        &session_id,
    );
    request.action = request_action;

    let mut counts = (0usize, 0usize);
    let mut event_to_send = event_before_disarm;
    let outcome = {
        let action = act(&driver, request, &clock);
        tokio::pin!(action);
        loop {
            tokio::select! {
                biased;
                res = &mut action => break res,
                () = &mut engine => panic!("engine ended early"),
                () = &mut connection => panic!("connection ended early"),
                command = played.command() => {
                    handle_scripted_disarm_command(
                        &mut played,
                        &command,
                        disarm_reply.as_ref(),
                        &mut event_to_send,
                        &mut counts,
                    )
                    .await;
                }
            }
        }
    };
    session_tasks.cancel();
    session_tasks.stop().await;
    drop((owner, live, driver, played));
    tokio::join!(engine, connection);
    (outcome, counts.0, counts.1)
}

/// `Landed::Uncertain` never retries and returns a non-retryable
/// `deadline_exceeded` carrying `observed` (#4783).
#[test]
fn uncertain_disarm_stops_without_retry_and_is_non_retryable() {
    let runtime = goodfetch_test_support::runtime();
    let (outcome, checks, presses) = runtime.block_on(run_scripted_disarm(
        Action::Click(super::ClickOptions::default()),
        Some(json!({ "state": "uncertain", "observed": "release intercepted after press" })),
        None,
    ));
    let error = outcome.expect_err("uncertain disarm must fail");
    assert_eq!(error.code(), "deadline_exceeded");
    assert!(
        !error.retryable(),
        "uncertain outcome must not be retryable"
    );
    assert_eq!(
        error.details().and_then(|d| d.get("observed")),
        Some(&json!("release intercepted after press"))
    );
    assert_eq!(
        (checks, presses),
        (1, 1),
        "must never retry after uncertain"
    );
}

/// `Landed::Missing` resolves fail-closed as non-retryable uncertain when no
/// navigation occurred, as `Landed` when navigation was observed, and as
/// non-retryable `page_crashed` when the renderer crashed (#4783).
#[test]
fn missing_witness_resolves_against_navigation_and_crash_signals() {
    let runtime = goodfetch_test_support::runtime();

    let (no_nav, checks, presses) = runtime.block_on(run_scripted_disarm(
        Action::Click(super::ClickOptions::default()),
        Some(json!({ "state": "missing" })),
        None,
    ));
    let error = no_nav.expect_err("missing witness without nav must fail");
    assert_eq!(error.code(), "deadline_exceeded");
    assert!(!error.retryable());
    assert!(error.details().and_then(|d| d.get("observed")).is_some());
    assert_eq!((checks, presses), (1, 1));

    let (same_doc_nav, _, _) = runtime.block_on(run_scripted_disarm(
        Action::Click(super::ClickOptions::default()),
        Some(json!({ "state": "missing" })),
        Some(replay::event(
            "Page.navigatedWithinDocument",
            json!({ "frameId": replay::FRAME, "url": "https://site.test/#done", "navigationType": "fragment" }),
        )),
    ));
    assert!(
        same_doc_nav.is_ok(),
        "missing witness with navigation signal must resolve to Landed: {same_doc_nav:?}"
    );

    let (crashed, _, _) = runtime.block_on(run_scripted_disarm(
        Action::Click(super::ClickOptions::default()),
        Some(json!({ "state": "missing" })),
        Some(replay::event("Inspector.targetCrashed", json!({}))),
    ));
    let crash_err = crashed.expect_err("renderer crash must surface page_crashed");
    assert_eq!(crash_err.code(), "page_crashed");
    assert!(!crash_err.retryable());
}

/// A lost reply after input dispatch fails with non-retryable
/// `deadline_exceeded` carrying `observed` instead of a retryable pre-dispatch
/// timeout (#4783).
#[test]
fn lost_reply_after_dispatch_is_non_retryable_with_observed() {
    let runtime = goodfetch_test_support::runtime();
    let (outcome, checks, presses) = runtime.block_on(run_scripted_disarm(
        Action::Click(super::ClickOptions::default()),
        None,
        None,
    ));
    let error = outcome.expect_err("lost reply after dispatch must fail");
    assert_eq!(error.code(), "deadline_exceeded");
    assert!(
        !error.retryable(),
        "post-dispatch timeout must not be retryable"
    );
    assert!(
        error.details().and_then(|d| d.get("observed")).is_some(),
        "expected observed detail on post-dispatch lost reply: {:?}",
        error.details()
    );
    assert_eq!((checks, presses), (1, 1));
}

/// When drag Phase 1 lands `pointerdown` on the source and Phase 2 times out
/// waiting for the drop target, the error is non-retryable with `observed`
/// (#4783).
#[test]
fn drag_phase2_timeout_is_non_retryable_with_observed() {
    let runtime = goodfetch_test_support::runtime();
    let (outcome, _, presses) = runtime.block_on(run_scripted_disarm(
        Action::DragTo(goodfetch_protocol::page::Locator {
            page_id: PageId("page-1".to_owned()),
            selector: "#drop-zone".to_owned(),
            by: None,
            steps: Vec::new(),
            frames: Vec::new(),
        }),
        Some(json!({ "state": "landed" })),
        None,
    ));
    let error = outcome.expect_err("drag Phase 2 timeout must fail");
    assert_eq!(error.code(), "deadline_exceeded");
    assert!(
        !error.retryable(),
        "drag Phase 2 timeout must not be retryable"
    );
    assert!(
        error
            .details()
            .and_then(|d| d.get("observed"))
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("drag source press already landed")),
        "expected drag Phase 2 observed detail: {:?}",
        error.details()
    );
    assert_eq!(presses, 1);
}

/// `track_forced_dispatch` returns a [`ForcedDispatchGuard`] that reports
/// dispatched only when `mark_forced_dispatch` ran under `forced: true`, stays
/// armed across the post-action provenance await until `.disarm()`, fires
/// `on_cancel` on drop whenever dispatched (including after `mark_dispatched()`),
/// and skips `on_cancel` once disarmed or on pre-dispatch drop (#4783).
#[test]
fn track_forced_dispatch_tracks_and_fires_on_cancel_only_after_forced_dispatch() {
    use goodfetch_engine::sync::{AtomicU64, Ordering};

    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let cancel_calls = Arc::new(AtomicU64::new(0));

        // 1. Pre-dispatch failure: `dispatched() == false`, drop before disarm does NOT fire.
        let (res, guard) = super::track_forced_dispatch(
            true,
            async { Err::<(), &str>("target_unsupported") },
            || {
                cancel_calls.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        let dispatched = guard.dispatched();
        drop(guard);
        assert_eq!(
            (res, dispatched, cancel_calls.load(Ordering::SeqCst)),
            (Err("target_unsupported"), false, 0)
        );

        // 2. Post-dispatch failure disarmed after provenance finishes: `on_cancel` does NOT fire.
        let (res, guard) = super::track_forced_dispatch(
            true,
            async {
                super::mark_forced_dispatch(true);
                Err::<(), &str>("post_dispatch_err")
            },
            || {
                cancel_calls.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        let dispatched = guard.dispatched();
        guard.disarm();
        assert_eq!(
            (res, dispatched, cancel_calls.load(Ordering::SeqCst)),
            (Err("post_dispatch_err"), true, 0)
        );

        // 3. Cancelled during the post-action provenance await (dropped before `disarm()`):
        //    `on_cancel` MUST fire so provenance is never lost.
        let (res, guard) = super::track_forced_dispatch(
            true,
            async {
                super::mark_forced_dispatch(true);
                Err::<(), &str>("post_dispatch_err")
            },
            || {
                cancel_calls.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        assert_eq!((res, guard.dispatched()), (Err("post_dispatch_err"), true));
        drop(guard);
        assert_eq!(cancel_calls.load(Ordering::SeqCst), 1);

        // 4. `outcome.is_ok()` path: `guard.mark_dispatched()` arms cancellation
        //    during `trace::provenance(...).await` even if the inner future did not
        //    call `mark_forced_dispatch`; dropping before `disarm()` fires `on_cancel`.
        let (res, guard) = super::track_forced_dispatch(true, async { Ok::<(), &str>(()) }, || {
            cancel_calls.fetch_add(1, Ordering::SeqCst);
        })
        .await;
        assert_eq!((res, guard.dispatched()), (Ok(()), false));
        guard.mark_dispatched();
        drop(guard);
        assert_eq!(cancel_calls.load(Ordering::SeqCst), 2);

        // 5. Cancelled mid-future after `mark_forced_dispatch(true)`: fires `on_cancel`.
        let counter = Arc::clone(&cancel_calls);
        {
            let fut = super::track_forced_dispatch(
                true,
                async {
                    super::mark_forced_dispatch(true);
                    std::future::pending::<()>().await;
                },
                move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                },
            );
            tokio::pin!(fut);
            let _ = tokio::time::timeout(Duration::from_millis(10), &mut fut).await;
        }
        assert_eq!(cancel_calls.load(Ordering::SeqCst), 3);

        // 6. Cancelled mid-future BEFORE dispatch: does NOT fire `on_cancel`.
        let counter = Arc::clone(&cancel_calls);
        {
            let fut = super::track_forced_dispatch(
                true,
                async {
                    std::future::pending::<()>().await;
                },
                move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                },
            );
            tokio::pin!(fut);
            let _ = tokio::time::timeout(Duration::from_millis(10), &mut fut).await;
        }
        assert_eq!(cancel_calls.load(Ordering::SeqCst), 3);
    });
}

/// `CLICK_EVENTS` includes `auxclick` so middle-click interception suppresses
/// the full event sequence before any retry (#4783).
#[test]
fn click_events_includes_auxclick() {
    assert!(
        super::check::CLICK_EVENTS.contains(&"auxclick"),
        "CLICK_EVENTS must include auxclick: {:?}",
        super::check::CLICK_EVENTS
    );
}

/// When `during_epilogue` yields early because a cross-document navigation
/// started while `disarm()` was held, and `settle_gesture` ends on the SAME
/// document (e.g. aborted/stopped load or download), `guard::act` disarms the
/// armed guard bundle so subsequent non-guard input is never cancelled; when a
/// new document commits instead, no extra `disarm()` is sent (#4783).
#[rstest::rstest]
#[case::same_document(false)]
#[case::committed(true)]
fn during_epilogue_disarms_bundle_on_same_doc_end_and_skips_on_commit(#[case] committed: bool) {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
            let clock = Clock::paused(SystemTime::UNIX_EPOCH);
            let env = TestEnv::new();
            let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
            let (driver, mut played, mut connection) = played_page();
            let page_id = PageId("page-1".to_owned());
            let session_id = SessionId("s-1".to_owned());
            let cell = Arc::new(watch::Sender::new(page_id.clone()));
            let parts = page_owner_tests::parts(
                (&cell, &driver, &live),
                &Dialogs::default(),
                (
                    started(cell.subscribe(), &driver, &live),
                    hold_serving(&cell.subscribe(), &session_side()),
                ),
            );
            let session_tasks = TaskOwner::root(BlockingPolicy::Inline);
            let owner = PageOwner::start(
                (&session_tasks, session_tasks.child()),
                &tracing::Span::none(),
                (parts, GestureOrder::new().0),
                CallError::new(
                    &CLOSED,
                    "the page is closed",
                    &json!({ "page_id": page_id }),
                ),
                &Metrics::default(),
            );
            let request =
                click_request(Duration::from_secs(5), &live, &owner, &page_id, &session_id);

            let mut saw_barrier = false;
            let mut post_barrier_disarms = 0usize;
            let outcome = {
                let action = act(&driver, request, &clock);
                tokio::pin!(action);
                loop {
                    tokio::select! {
                        biased;
                        res = &mut action => break res,
                        () = &mut engine => panic!("engine ended early"),
                        () = &mut connection => panic!("connection ended early"),
                        command = played.command() => {
                            let method = command["method"].as_str().unwrap_or_default();
                            match method {
                                "Page.createIsolatedWorld" => {
                                    played
                                        .send(&[replay::answer(&command, json!({ "executionContextId": 1 }))])
                                        .await;
                                }
                                "Runtime.evaluate" => {
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "object", "objectId": "guard-1" } }),
                                        )])
                                        .await;
                                }
                                "Runtime.callFunctionOn" => {
                                    let func = command["params"]["functionDeclaration"]
                                        .as_str()
                                        .unwrap_or_default();
                                    if func.contains("this.check(") {
                                        let value = json!({
                                            "state": "armed", "x": 50.0, "y": 50.0,
                                            "width": 1280.0, "height": 720.0, "forced": false,
                                        });
                                        played
                                            .send(&[replay::answer(
                                                &command,
                                                json!({ "result": { "type": "object", "value": value } }),
                                            )])
                                            .await;
                                    } else if func.contains("this.disarm()") {
                                        if saw_barrier {
                                            post_barrier_disarms += 1;
                                            assert_eq!(
                                                command["params"]["objectId"].as_str(),
                                                Some("guard-1")
                                            );
                                            played
                                                .send(&[replay::answer(
                                                    &command,
                                                    json!({ "result": { "type": "object", "value": { "state": "landed" } } }),
                                                )])
                                                .await;
                                        } else {
                                            // Hold the first `disarm()` and start a cross-doc nav so
                                            // `during_epilogue` yields `None`, then finish as either
                                            // committed or aborted/stopped on the same document.
                                            let terminal = if committed {
                                                replay::event(
                                                    "Page.frameNavigated",
                                                    json!({
                                                        "frame": {
                                                            "id": replay::FRAME,
                                                            "loaderId": "loader-1",
                                                            "url": "https://site.test/next",
                                                            "domainAndRegistry": "site.test",
                                                            "securityOrigin": "https://site.test",
                                                            "mimeType": "text/html",
                                                            "secureContextType": "Secure",
                                                            "crossOriginIsolatedContextType": "NotIsolated",
                                                            "gatedAPIFeatures": [],
                                                        },
                                                        "type": "Navigation",
                                                    }),
                                                )
                                            } else {
                                                replay::event(
                                                    "Page.frameStoppedLoading",
                                                    json!({ "frameId": replay::FRAME }),
                                                )
                                            };
                                            played
                                                .send(&[
                                                    replay::event(
                                                        "Page.frameRequestedNavigation",
                                                        json!({
                                                            "frameId": replay::FRAME,
                                                            "reason": "anchorClick",
                                                            "url": "https://site.test/next",
                                                            "disposition": "currentTab",
                                                        }),
                                                    ),
                                                    replay::event(
                                                        "Page.frameStartedNavigating",
                                                        json!({
                                                            "frameId": replay::FRAME,
                                                            "url": "https://site.test/next",
                                                            "loaderId": "loader-1",
                                                            "navigationType": "differentDocument",
                                                        }),
                                                    ),
                                                    terminal,
                                                ])
                                                .await;
                                        }
                                    } else {
                                        played.send(&[replay::answer(&command, json!({}))]).await;
                                    }
                                }
                                "Runtime.getIsolateId" => {
                                    saw_barrier = true;
                                    played
                                        .send(&[replay::answer(&command, json!({ "id": "iso-1" }))])
                                        .await;
                                }
                                _ => {
                                    played.send(&[replay::answer(&command, json!({}))]).await;
                                }
                            }
                        }
                    }
                }
            };
            assert!(outcome.is_ok(), "committed={committed}: {outcome:?}");
            assert!(saw_barrier, "committed={committed}: expected getIsolateId barrier");
            let expected_disarms = usize::from(!committed);
            assert_eq!(
                post_barrier_disarms, expected_disarms,
                "committed={committed}: expected {expected_disarms} post-settlement disarm(s)"
            );
            session_tasks.cancel();
            session_tasks.stop().await;
            drop((owner, live, driver, played));
            tokio::join!(engine, connection);
        });
}

/// Dropping a `locator.drag_to` future mid-Phase 2 (while the left button is
/// held after dragging partway toward the target) queues a best-effort
/// `mouseReleased` at the last drag coordinate with zero `CdpPendingOrphans`
/// (#4783).
#[test]
fn drag_to_dropped_mid_phase2_releases_held_pointer_without_pending_orphans() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let page_id = PageId("page-1".to_owned());
        let session_id = SessionId("s-1".to_owned());
        let cell = Arc::new(watch::Sender::new(page_id.clone()));
        let parts = page_owner_tests::parts(
            (&cell, &driver, &live),
            &Dialogs::default(),
            (
                started(cell.subscribe(), &driver, &live),
                hold_serving(&cell.subscribe(), &session_side()),
            ),
        );
        let session_tasks = TaskOwner::root(BlockingPolicy::Inline);
        let owner = PageOwner::start(
            (&session_tasks, session_tasks.child()),
            &tracing::Span::none(),
            (parts, GestureOrder::new().0),
            CallError::new(
                &CLOSED,
                "the page is closed",
                &json!({ "page_id": page_id }),
            ),
            &Metrics::default(),
        );
        let mut request =
            click_request(Duration::from_secs(5), &live, &owner, &page_id, &session_id);
        request.action = Action::DragTo(goodfetch_protocol::page::Locator {
            page_id: page_id.clone(),
            selector: "#drop-zone".to_owned(),
            by: None,
            steps: Vec::new(),
            frames: Vec::new(),
        });

        let mut last_drag_pos: Option<(f64, f64)> = None;
        let mut drag_steps_seen = 0usize;
        let mut cancelled = false;
        let released_at = {
            let mut action = Some(Box::pin(act(&driver, request, &clock)));
            loop {
                tokio::select! {
                    biased;
                    res = async {
                        match action.as_mut() {
                            Some(fut) => fut.await,
                            None => std::future::pending().await,
                        }
                    } => panic!("expected drag cancellation mid-Phase 2, got {res:?}"),
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let method = command["method"].as_str().unwrap_or_default();
                        match method {
                            "Page.createIsolatedWorld" => {
                                played
                                    .send(&[replay::answer(&command, json!({ "executionContextId": 1 }))])
                                    .await;
                            }
                            "Runtime.evaluate" => {
                                played
                                    .send(&[replay::answer(
                                        &command,
                                        json!({ "result": { "type": "object", "objectId": "guard-1" } }),
                                    )])
                                    .await;
                            }
                            "DOM.getDocument" => {
                                played
                                    .send(&[replay::answer(&command, empty_dom_root())])
                                    .await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"]
                                    .as_str()
                                    .unwrap_or_default();
                                if func.contains("this.check(") {
                                    let arg = &command["params"]["arguments"][0]["value"];
                                    let (x, y) = if arg["action"] == "drag_target" {
                                        (250.0, 150.0)
                                    } else {
                                        (50.0, 50.0)
                                    };
                                    let value = json!({
                                        "state": "armed", "x": x, "y": y,
                                        "width": 1280.0, "height": 720.0, "forced": false,
                                    });
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "object", "value": value } }),
                                        )])
                                        .await;
                                } else if func.contains("this.disarm()") {
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "object", "value": { "state": "landed" } } }),
                                        )])
                                        .await;
                                } else {
                                    played.send(&[replay::answer(&command, json!({}))]).await;
                                }
                            }
                            "Input.dispatchMouseEvent" => {
                                let kind = command["params"]["type"].as_str().unwrap();
                                let buttons = command["params"]["buttons"].as_i64().unwrap_or(0);
                                let x = command["params"]["x"].as_f64().unwrap();
                                let y = command["params"]["y"].as_f64().unwrap();
                                if kind == "mouseMoved" && buttons == 1 {
                                    drag_steps_seen += 1;
                                    if drag_steps_seen == 2 {
                                        last_drag_pos = Some((x, y));
                                        played.send(&[replay::answer(&command, json!({}))]).await;
                                    } else if drag_steps_seen == 3 {
                                        // Cancel the drag future while step 3 is in flight,
                                        // without answering step 3 first; HeldPointer must
                                        // send best-effort mouseReleased at step 2's coords.
                                        cancelled = true;
                                        action = None;
                                        played.send(&[replay::answer(&command, json!({}))]).await;
                                    } else {
                                        played.send(&[replay::answer(&command, json!({}))]).await;
                                    }
                                } else if kind == "mouseReleased" && cancelled {
                                    break (x, y);
                                } else {
                                    played.send(&[replay::answer(&command, json!({}))]).await;
                                }
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };
        assert!(cancelled);
        assert_eq!(Some(released_at), last_drag_pos);
        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

#[derive(Clone, Copy)]
enum ForcedMutateMode {
    WorldGoneThenWait,
    CrashError,
    Unsupported,
    HangUntilDeadline,
}

/// Forced `mutates_in_check` actions (such as `SelectOption`) mark both
/// `dispatched` and `FORCED_DISPATCHED` before running `check_once`, keep them
/// across `WorldGone`, CDP errors, and hangs (producing non-retryable errors
/// with `observed` on timeout), and clear them on pre-mutation `Unsupported`
/// (#4783).
#[rstest::rstest]
#[case::world_gone_then_wait(ForcedMutateMode::WorldGoneThenWait)]
#[case::crash_error(ForcedMutateMode::CrashError)]
#[case::unsupported(ForcedMutateMode::Unsupported)]
#[case::hang_until_deadline(ForcedMutateMode::HangUntilDeadline)]
fn forced_mutates_in_check_tracks_dispatch_across_world_gone_error_hang_and_clears_on_unsupported(
    #[case] mode: ForcedMutateMode,
) {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
            let clock = Clock::paused(SystemTime::UNIX_EPOCH);
            let env = TestEnv::new();
            let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
            let (driver, mut played, mut connection) = played_page();
            let page_id = PageId("page-1".to_owned());
            let session_id = SessionId("s-1".to_owned());
            let cell = Arc::new(watch::Sender::new(page_id.clone()));
            let parts = page_owner_tests::parts(
                (&cell, &driver, &live),
                &Dialogs::default(),
                (
                    started(cell.subscribe(), &driver, &live),
                    hold_serving(&cell.subscribe(), &session_side()),
                ),
            );
            let session_tasks = TaskOwner::root(BlockingPolicy::Inline);
            let owner = PageOwner::start(
                (&session_tasks, session_tasks.child()),
                &tracing::Span::none(),
                (parts, GestureOrder::new().0),
                CallError::new(
                    &CLOSED,
                    "the page is closed",
                    &json!({ "page_id": page_id }),
                ),
                &Metrics::default(),
            );
            let mut request = click_request(
                Duration::from_millis(200),
                &live,
                &owner,
                &page_id,
                &session_id,
            );
            request.operation = "locator.select_option";
            request.force = true;
            request.action = Action::SelectOption(vec![SelectOption {
                value: Some("fr".to_owned()),
                label: None,
                index: None,
            }]);

            let mut check_calls = 0usize;
            let (outcome, forced_guard) = {
                let tracked = super::track_forced_dispatch(
                    true,
                    act(&driver, request, &clock),
                    || {},
                );
                tokio::pin!(tracked);
                loop {
                    tokio::select! {
                        biased;
                        res = &mut tracked => break res,
                        () = &mut engine => panic!("engine ended early"),
                        () = &mut connection => panic!("connection ended early"),
                        command = played.command() => {
                            let method = command["method"].as_str().unwrap_or_default();
                            match method {
                                "Page.createIsolatedWorld" => {
                                    played
                                        .send(&[replay::answer(&command, json!({ "executionContextId": 1 }))])
                                        .await;
                                }
                                "Runtime.evaluate" => {
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "object", "objectId": "guard-1" } }),
                                        )])
                                        .await;
                                }
                                "Runtime.callFunctionOn" => {
                                    check_calls += 1;
                                    match mode {
                                        ForcedMutateMode::WorldGoneThenWait if check_calls == 1 => {
                                            played
                                                .send(&[json!({
                                                    "id": command["id"],
                                                    "sessionId": replay::SESSION,
                                                    "error": {
                                                        "code": -32000,
                                                        "message": "Cannot find context with specified id",
                                                    },
                                                })])
                                                .await;
                                        }
                                        ForcedMutateMode::WorldGoneThenWait => {
                                            clock.sleep(Duration::from_millis(250)).await;
                                            let value = json!({
                                                "state": "waiting",
                                                "step": "attached",
                                                "observed": "no element matches",
                                            });
                                            played
                                                .send(&[replay::answer(
                                                    &command,
                                                    json!({ "result": { "type": "object", "value": value } }),
                                                )])
                                                .await;
                                        }
                                        ForcedMutateMode::CrashError => {
                                            played
                                                .send(&[json!({
                                                    "id": command["id"],
                                                    "sessionId": replay::SESSION,
                                                    "error": {
                                                        "code": -32000,
                                                        "message": "Target crashed",
                                                    },
                                                })])
                                                .await;
                                        }
                                        ForcedMutateMode::Unsupported => {
                                            let value = json!({
                                                "state": "unsupported",
                                                "accepts": "a <select> element",
                                                "found": "<div>",
                                            });
                                            played
                                                .send(&[replay::answer(
                                                    &command,
                                                    json!({ "result": { "type": "object", "value": value } }),
                                                )])
                                                .await;
                                        }
                                        ForcedMutateMode::HangUntilDeadline => {
                                            // Hold the reply; paused clock auto-advances to `left + SLICE`.
                                        }
                                    }
                                }
                                _ => {
                                    played.send(&[replay::answer(&command, json!({}))]).await;
                                }
                            }
                        }
                    }
                }
            };
            let forced_dispatched = forced_guard.dispatched();
            forced_guard.disarm();
            let error = outcome.expect_err("expected forced mutates_in_check scenario to fail");
            match mode {
                ForcedMutateMode::WorldGoneThenWait | ForcedMutateMode::HangUntilDeadline => {
                    assert_eq!(error.code(), "deadline_exceeded");
                    assert!(!error.retryable(), "must not be retryable: {error:?}");
                    assert!(
                        error.details().and_then(|d| d.get("observed")).is_some(),
                        "expected observed detail: {:?}",
                        error.details()
                    );
                    assert!(forced_dispatched, "expected forced_dispatched=true");
                }
                ForcedMutateMode::CrashError => {
                    assert!(!error.retryable(), "crash after dispatch must not be retryable");
                    assert!(forced_dispatched, "expected forced_dispatched=true on crash");
                }
                ForcedMutateMode::Unsupported => {
                    assert_eq!(error.code(), "target_unsupported");
                    assert!(
                        !forced_dispatched,
                        "pre-mutation target_unsupported must clear forced_dispatched"
                    );
                }
            }
            session_tasks.cancel();
            session_tasks.stop().await;
            drop((owner, live, driver, played));
            tokio::join!(engine, connection);
        });
}

/// Starts a [`PageOwner`] backed by `driver` and `live` for scripted guard tests.
fn start_guard_owner(
    driver: &crate::cdp::driver::PageDriver,
    live: &LiveRun,
) -> (TaskOwner, PageOwner, PageId, SessionId) {
    let (session_tasks, owner, _page_state, page_id, session_id) =
        start_guard_owner_with_state(driver, live, &Metrics::default());
    (session_tasks, owner, page_id, session_id)
}

#[derive(Debug)]
struct RetryableDeadlineLease(watch::Receiver<bool>);

impl LeaseCheck for RetryableDeadlineLease {
    fn check(&self) -> Result<(), LeaseEnded> {
        if *self.0.borrow() {
            Ok(())
        } else {
            Err(LeaseEnded::Lost)
        }
    }

    fn withheld(&self, _ended: LeaseEnded, method: &str) -> CallError {
        CallError::new(
            &goodfetch_protocol::connection::DEADLINE_EXCEEDED,
            format!("{method} timed out"),
            &goodfetch_protocol::connection::DeadlineExceededDetails {
                limit: SettingLimit {
                    key: "timeout.action".to_owned(),
                    value: json!(200),
                    layer: SettingsLayer::Run,
                    origin: None,
                },
                elapsed: 200,
                waited_for: goodfetch_protocol::connection::WaitedFor::BROWSER_ANSWER,
                ended_by: None,
                observed: None,
            },
        )
    }
}

/// C1: When a forced `mutates_in_check` action (`SelectOption`) probes a child
/// iframe/OOPIF via `CHECK_SCRIPT` and `call_in_typed` returns
/// `Err(Unanswered::Failed(_))` (e.g., `TargetGone`/crash/`TimedOut` instead of
/// `ContextGone`), `attempt` must keep `dispatched` and `FORCED_DISPATCHED`
/// latched so the resulting timeout is non-retryable with `observed` and forced
/// provenance is never dropped (#4783).
#[test]
fn forced_mutates_in_check_child_frame_failed_keeps_dispatched_and_provenance() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let (session_tasks, owner, page_id, session_id) = start_guard_owner(&driver, &live);
        let mut request = click_request(
            Duration::from_millis(200),
            &live,
            &owner,
            &page_id,
            &session_id,
        );
        request.operation = "locator.select_option";
        request.force = true;
        request.action = Action::SelectOption(vec![SelectOption {
            value: Some("fr".to_owned()),
            label: None,
            index: None,
        }]);

        let mut main_checks = 0usize;
        let mut child_checks = 0usize;
        let (outcome, forced_guard) = {
            let tracked = super::track_forced_dispatch(true, act(&driver, request, &clock), || {});
            tokio::pin!(tracked);
            loop {
                tokio::select! {
                    biased;
                    res = &mut tracked => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let method = command["method"].as_str().unwrap_or_default();
                        match method {
                            "Page.createIsolatedWorld" => {
                                let ctx = if command["params"]["frameId"] == "child-1" { 2 } else { 1 };
                                played
                                    .send(&[replay::answer(&command, json!({ "executionContextId": ctx }))])
                                    .await;
                            }
                            "Runtime.evaluate" => {
                                played
                                    .send(&[replay::answer(
                                        &command,
                                        json!({ "result": { "type": "object", "objectId": "guard-1" } }),
                                    )])
                                    .await;
                            }
                            "Page.getFrameTree" => {
                                played
                                    .send(&[replay::answer(
                                        &command,
                                        json!({
                                            "frameTree": {
                                                "frame": {
                                                    "id": replay::FRAME,
                                                    "loaderId": "loader-main",
                                                    "url": "https://site.test/",
                                                    "domainAndRegistry": "site.test",
                                                    "securityOrigin": "https://site.test",
                                                    "mimeType": "text/html",
                                                    "secureContextType": "Secure",
                                                    "crossOriginIsolatedContextType": "NotIsolated",
                                                    "gatedAPIFeatures": [],
                                                },
                                                "childFrames": [{
                                                    "frame": {
                                                        "id": "child-1",
                                                        "parentId": replay::FRAME,
                                                        "loaderId": "loader-child",
                                                        "url": "https://site.test/child",
                                                        "domainAndRegistry": "site.test",
                                                        "securityOrigin": "https://site.test",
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
                            }
                            "DOM.getDocument" => {
                                played
                                    .send(&[replay::answer(
                                        &command,
                                        child_frame_closed_root_dom("child-1", &[]),
                                    )])
                                    .await;
                            }
                            "Runtime.callFunctionOn" => {
                                if command["params"]["executionContextId"] == 2 {
                                    child_checks += 1;
                                    // Child iframe crashes/detaches while CHECK_SCRIPT runs ->
                                    // `targets.rs` maps this to `Unanswered::Failed(_)`.
                                    played
                                        .send(&[json!({
                                            "id": command["id"],
                                            "sessionId": replay::SESSION,
                                            "error": {
                                                "code": -32000,
                                                "message": "Target crashed",
                                            },
                                        })])
                                        .await;
                                } else {
                                    main_checks += 1;
                                    let value = if main_checks >= 2 {
                                        clock.sleep(Duration::from_millis(250)).await;
                                        json!({
                                            "state": "waiting",
                                            "step": "enabled",
                                            "observed": "<select> is disabled",
                                        })
                                    } else {
                                        json!({
                                            "state": "waiting",
                                            "step": "attached",
                                            "observed": "no element matches",
                                        })
                                    };
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "object", "value": value } }),
                                        )])
                                        .await;
                                }
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };
        let forced_dispatched = forced_guard.dispatched();
        forced_guard.disarm();
        assert!(child_checks >= 1, "expected child-frame CHECK_SCRIPT probe");
        let error = outcome.expect_err("expected child-frame post-mutation timeout to fail");
        assert_eq!(error.code(), "deadline_exceeded");
        assert!(
            !error.retryable(),
            "post-child-probe timeout must be non-retryable: {error:?}"
        );
        assert!(
            error.details().and_then(|d| d.get("observed")).is_some(),
            "expected observed detail after child-frame Failed: {:?}",
            error.details()
        );
        assert!(
            forced_dispatched,
            "forced_action provenance must remain armed after child-frame Failed"
        );
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
    });
}

#[derive(Clone, Copy)]
enum PostDispatchHelperFailure {
    HumanScroll,
    LiftHiding,
}

/// C2: After `mutating_world_gone` leaves `dispatched == true`, errors returned
/// by `human::scroll` (under `Seen::Scroll`) or `lift_hiding` (under
/// `Seen::Waiting { step: Visible }`) must go through `post_dispatch_error`,
/// producing non-retryable errors with `observed` on `deadline_exceeded` (#4783).
#[rstest::rstest]
#[case::human_scroll(PostDispatchHelperFailure::HumanScroll)]
#[case::lift_hiding(PostDispatchHelperFailure::LiftHiding)]
fn post_dispatch_errors_in_human_scroll_and_lift_hiding_are_non_retryable(
    #[case] mode: PostDispatchHelperFailure,
) {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (lease_tx, lease_rx) = watch::channel(true);
        let (driver, mut played, mut connection) = played_page();
        let driver = driver.with_value(
            PageValue::new(AdmitsAll, RetryableDeadlineLease(lease_rx)),
            clock,
        );
        let (session_tasks, owner, page_id, session_id) = start_guard_owner(&driver, &live);

        let sheets = Arc::new(crate::hiding::Sheets::new(&driver, &live.run.identity));
        if matches!(mode, PostDispatchHelperFailure::LiftHiding) {
            let target_session = crate::cdp::TargetSession(replay::SESSION.to_owned());
            let main_frame = replay::FRAME.to_owned();
            let install = sheets.set_consent(
                (&target_session, &main_frame),
                "#target { display: none !important; }".to_owned(),
                Some(1),
            );
            tokio::pin!(install);
            loop {
                tokio::select! {
                    biased;
                    res = &mut install => {
                        res.expect("consent sheet installed");
                        break;
                    }
                    () = &mut connection => panic!("connection ended early during sheet install"),
                    command = played.command() => {
                        let reply = if command["method"] == "CSS.createStyleSheet" {
                            replay::answer(&command, json!({ "styleSheetId": "sheet-1" }))
                        } else {
                            replay::answer(&command, json!({}))
                        };
                        played.send(&[reply]).await;
                    }
                }
            }
        }
        let hiding = crate::hiding::Hiding::new(None, Arc::clone(&sheets));

        let mut request = click_request(
            Duration::from_millis(500),
            &live,
            &owner,
            &page_id,
            &session_id,
        );
        request.hiding = hiding.hidden(&live.run.trace, (&page_id, &session_id));
        match mode {
            PostDispatchHelperFailure::HumanScroll => {
                request.operation = "locator.scroll_into_view_if_needed";
                request.action = Action::ScrollIntoViewIfNeeded;
                request.human_input = Some(test_human_input(7));
            }
            PostDispatchHelperFailure::LiftHiding => {
                request.operation = "locator.select_option";
                request.action = Action::SelectOption(vec![SelectOption {
                    value: Some("fr".to_owned()),
                    label: None,
                    index: None,
                }]);
            }
        }

        let mut check_calls = 0usize;
        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let method = command["method"].as_str().unwrap_or_default();
                        match method {
                            "Page.createIsolatedWorld" => {
                                played
                                    .send(&[replay::answer(&command, json!({ "executionContextId": 1 }))])
                                    .await;
                            }
                            "Runtime.evaluate" => {
                                played
                                    .send(&[replay::answer(
                                        &command,
                                        json!({ "result": { "type": "object", "objectId": "guard-1" } }),
                                    )])
                                    .await;
                            }
                            "Runtime.callFunctionOn" => {
                                check_calls += 1;
                                if check_calls == 1 {
                                    // Iteration 1: mutating check hits WorldGone -> latches dispatched=true.
                                    played
                                        .send(&[json!({
                                            "id": command["id"],
                                            "sessionId": replay::SESSION,
                                            "error": {
                                                "code": -32000,
                                                "message": "Cannot find context with specified id",
                                            },
                                        })])
                                        .await;
                                } else {
                                    // Iteration 2: return Scroll or Waiting{Visible} and immediately
                                    // trip the lease so `human::scroll` / `lift_hiding` fails with a
                                    // retryable `deadline_exceeded` (observed: None).
                                    let value = match mode {
                                        PostDispatchHelperFailure::HumanScroll => json!({
                                            "state": "scroll",
                                            "dx": 0.0,
                                            "dy": 400.0,
                                            "width": 1280.0,
                                            "height": 720.0,
                                        }),
                                        PostDispatchHelperFailure::LiftHiding => json!({
                                            "state": "waiting",
                                            "step": "visible",
                                            "observed": "<select> is not visible",
                                        }),
                                    };
                                    let _ = lease_tx.send(false);
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "object", "value": value } }),
                                        )])
                                        .await;
                                }
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };
        let error = outcome.expect_err("expected post-dispatch helper failure");
        assert_eq!(error.code(), "deadline_exceeded");
        assert!(
            !error.retryable(),
            "post-dispatch helper error must be non-retryable: {error:?}"
        );
        assert!(
            error.details().and_then(|d| d.get("observed")).is_some(),
            "post-dispatch deadline_exceeded must carry observed: {:?}",
            error.details()
        );
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
    });
}

#[derive(Clone, Copy)]
enum SetPickedMode {
    WorldGone,
    PreMutationGone,
}

/// C3: For picked inputs (`set_value: true`), `Unanswered::WorldGone` during
/// `setValue` fails closed immediately without retrying (non-retryable
/// `deadline_exceeded` with `observed` and `FORCED_DISPATCHED == true`),
/// whereas pre-mutation `ValueSet { gone: true }` clears BOTH `dispatched` and
/// `FORCED_DISPATCHED` so a subsequent timeout stays retryable without spurious
/// forced provenance (#4783).
#[rstest::rstest]
#[case::world_gone(SetPickedMode::WorldGone)]
#[case::pre_mutation_gone(SetPickedMode::PreMutationGone)]
fn set_picked_world_gone_fails_closed_without_retry_and_pre_mutation_gone_clears_forced_dispatch(
    #[case] mode: SetPickedMode,
) {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let (session_tasks, owner, page_id, session_id) = start_guard_owner(&driver, &live);
        let mut request = click_request(
            Duration::from_millis(200),
            &live,
            &owner,
            &page_id,
            &session_id,
        );
        request.operation = "locator.fill";
        request.force = true;
        request.action = Action::Fill("2026-12-13".to_owned());

        let mut check_calls = 0usize;
        let mut set_value_calls = 0usize;
        let (outcome, forced_guard) = {
            let tracked = super::track_forced_dispatch(true, act(&driver, request, &clock), || {});
            tokio::pin!(tracked);
            loop {
                tokio::select! {
                    biased;
                    res = &mut tracked => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let method = command["method"].as_str().unwrap_or_default();
                        match method {
                            "Page.createIsolatedWorld" => {
                                played
                                    .send(&[replay::answer(&command, json!({ "executionContextId": 1 }))])
                                    .await;
                            }
                            "Runtime.evaluate" => {
                                played
                                    .send(&[replay::answer(
                                        &command,
                                        json!({ "result": { "type": "object", "objectId": "guard-1" } }),
                                    )])
                                    .await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"]
                                    .as_str()
                                    .unwrap_or_default();
                                if func.contains("this.check(") {
                                    check_calls += 1;
                                    let value = if check_calls == 1 {
                                        json!({
                                            "state": "focused",
                                            "set_value": true,
                                            "frame_url": "https://site.test/",
                                        })
                                    } else {
                                        clock.sleep(Duration::from_millis(250)).await;
                                        json!({
                                            "state": "waiting",
                                            "step": "attached",
                                            "observed": "no element matches",
                                        })
                                    };
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "object", "value": value } }),
                                        )])
                                        .await;
                                } else if func.contains("this.setValue(") {
                                    set_value_calls += 1;
                                    match mode {
                                        SetPickedMode::WorldGone => {
                                            played
                                                .send(&[json!({
                                                    "id": command["id"],
                                                    "sessionId": replay::SESSION,
                                                    "error": {
                                                        "code": -32000,
                                                        "message": "Cannot find context with specified id",
                                                    },
                                                })])
                                                .await;
                                        }
                                        SetPickedMode::PreMutationGone => {
                                            played
                                                .send(&[replay::answer(
                                                    &command,
                                                    json!({
                                                        "result": {
                                                            "type": "object",
                                                            "value": { "set": false, "gone": true }
                                                        }
                                                    }),
                                                )])
                                                .await;
                                        }
                                    }
                                } else {
                                    played.send(&[replay::answer(&command, json!({}))]).await;
                                }
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };
        let forced_dispatched = forced_guard.dispatched();
        forced_guard.disarm();
        let error = outcome.expect_err("expected set_picked scenario to fail");
        assert_eq!(error.code(), "deadline_exceeded");
        match mode {
            SetPickedMode::WorldGone => {
                assert_eq!(
                    (check_calls, set_value_calls),
                    (1, 1),
                    "WorldGone during setValue must fail closed without retrying"
                );
                assert!(!error.retryable(), "WorldGone setValue must be non-retryable");
                assert!(
                    error.details().and_then(|d| d.get("observed")).is_some(),
                    "expected observed detail on setValue WorldGone: {:?}",
                    error.details()
                );
                assert!(
                    forced_dispatched,
                    "forced_action provenance must remain armed after setValue WorldGone"
                );
            }
            SetPickedMode::PreMutationGone => {
                assert_eq!(
                    (check_calls, set_value_calls),
                    (2, 1),
                    "pre-mutation ValueSet{{gone:true}} must retry"
                );
                assert!(
                    error.retryable(),
                    "timeout after pre-mutation ValueSet{{gone:true}} must stay retryable: {error:?}"
                );
                assert!(
                    error.details().and_then(|d| d.get("observed")).is_none(),
                    "pre-mutation timeout must not carry post-dispatch observed: {:?}",
                    error.details()
                );
                assert!(
                    !forced_dispatched,
                    "pre-mutation ValueSet{{gone:true}} must clear FORCED_DISPATCHED"
                );
            }
        }
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
    });
}

/// When a forced `mutates_in_check` action (`SelectOption`) finishes its main
/// check at or past `timeout.action` with `Waiting { step: Attached }` (proving
/// no mutation ran) and zero budget remains before isolated probing, it must
/// clear tentative dispatch and report retryable `target_attached` with no
/// spurious `forced_action` provenance (#4783).
#[test]
fn forced_mutates_in_check_waiting_attached_timeout_stays_retryable_without_spurious_provenance() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let (session_tasks, owner, page_id, session_id) = start_guard_owner(&driver, &live);
        let mut request = click_request(
            Duration::from_millis(200),
            &live,
            &owner,
            &page_id,
            &session_id,
        );
        request.operation = "locator.select_option";
        request.force = true;
        request.action = Action::SelectOption(vec![SelectOption {
            value: Some("fr".to_owned()),
            label: None,
            index: None,
        }]);

        let (outcome, forced_guard) = {
            let tracked = super::track_forced_dispatch(true, act(&driver, request, &clock), || {});
            tokio::pin!(tracked);
            loop {
                tokio::select! {
                    biased;
                    res = &mut tracked => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let method = command["method"].as_str().unwrap_or_default();
                        match method {
                            "Page.createIsolatedWorld" => {
                                played
                                    .send(&[replay::answer(&command, json!({ "executionContextId": 1 }))])
                                    .await;
                            }
                            "Runtime.evaluate" => {
                                played
                                    .send(&[replay::answer(
                                        &command,
                                        json!({ "result": { "type": "object", "objectId": "guard-1" } }),
                                    )])
                                    .await;
                            }
                            "Runtime.callFunctionOn" => {
                                clock.sleep(Duration::from_millis(205)).await;
                                let value = json!({
                                    "state": "waiting",
                                    "step": "attached",
                                    "observed": "no element matches",
                                });
                                played
                                    .send(&[replay::answer(
                                        &command,
                                        json!({ "result": { "type": "object", "value": value } }),
                                    )])
                                    .await;
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };
        let forced_dispatched = forced_guard.dispatched();
        forced_guard.disarm();
        let error = outcome.expect_err("expected missing target to time out");
        assert_eq!(error.code(), "deadline_exceeded");
        assert!(
            error.retryable(),
            "proved pre-mutation Waiting{{Attached}} timeout must be retryable: {error:?}"
        );
        let details = error.details().expect("deadline details");
        assert_eq!(details.get("waited_for"), Some(&json!("target_attached")));
        assert!(
            details.get("observed").is_none(),
            "proved pre-mutation timeout must not carry observed: {details:?}"
        );
        assert!(
            !forced_dispatched,
            "proved pre-mutation timeout must clear FORCED_DISPATCHED"
        );
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
    });
}

/// Starts a [`PageOwner`] backed by `driver`, `live`, and `metrics`, returning
/// its interception [`PageState`] so tests can drive `state.routed` directly.
fn start_guard_owner_with_state(
    driver: &crate::cdp::driver::PageDriver,
    live: &LiveRun,
    metrics: &Metrics,
) -> (
    TaskOwner,
    PageOwner,
    Arc<crate::interception::PageState>,
    PageId,
    SessionId,
) {
    let page_id = PageId("page-1".to_owned());
    let session_id = SessionId("s-1".to_owned());
    let cell = Arc::new(watch::Sender::new(page_id.clone()));
    let (interception, page_state) = hold_serving_with_state(&cell.subscribe(), &session_side());
    let parts = page_owner_tests::parts(
        (&cell, driver, live),
        &Dialogs::default(),
        (started(cell.subscribe(), driver, live), interception),
    );
    let session_tasks = TaskOwner::root(BlockingPolicy::Inline);
    let owner = PageOwner::start(
        (&session_tasks, session_tasks.child()),
        &tracing::Span::none(),
        (parts, GestureOrder::new().0),
        CallError::new(
            &CLOSED,
            "the page is closed",
            &json!({ "page_id": page_id }),
        ),
        metrics,
    );
    (session_tasks, owner, page_state, page_id, session_id)
}

/// While a route handler holds a request on the page (`state.routed > 0`), a
/// waiting gesture caps its check slice to `ROUTED_SLICE` (300 ms) and yields
/// `GestureTurn` between checks so a handler-sent gesture acquires the turn and
/// finishes; once `state.routed` returns to 0, the original gesture reacquires
/// its turn, restores the full `SLICE`, and lands (ADR 0085, `story:5-8`).
#[test]
fn guard_yields_turn_while_route_holds_request_so_handler_gesture_completes_and_resumes() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, page_state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);
        page_state.routed.send_replace(1);

        let mut g1_done: Option<Result<Acted, CallError>> = None;
        let mut g2_done: Option<Result<Acted, CallError>> = None;
        let mut check_log: Vec<(String, u64)> = Vec::new();
        let mut finish_order: Vec<&'static str> = Vec::new();
        {
            let g1_req =
                click_request(Duration::from_secs(5), &live, &owner, &page_id, &session_id);
            let mut g2_req =
                click_request(Duration::from_secs(5), &live, &owner, &page_id, &session_id);
            g2_req.locator = crate::locator::LocatorRef::plain("#helper");

            let mut g1 = Some(Box::pin(act(&driver, g1_req, &clock)));
            let mut g2 = Some(Box::pin(act(&driver, g2_req, &clock)));
            let mut g2_started = false;
            let mut target_checks = 0usize;

            while g1_done.is_none() || g2_done.is_none() {
                tokio::select! {
                    biased;
                    res = async {
                        match g1.as_mut() {
                            Some(fut) => fut.await,
                            None => std::future::pending().await,
                        }
                    } => {
                        g1 = None;
                        g1_done = Some(res);
                        finish_order.push("#target");
                    }
                    res = async {
                        if g2_started {
                            match g2.as_mut() {
                                Some(fut) => fut.await,
                                None => std::future::pending().await,
                            }
                        } else {
                            std::future::pending().await
                        }
                    } => {
                        g2 = None;
                        g2_done = Some(res);
                        finish_order.push("#helper");
                        // Simulate route handler fulfilling once its gesture completed.
                        page_state.routed.send_replace(0);
                    }
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let method = command["method"].as_str().unwrap_or_default();
                        match method {
                            "Page.createIsolatedWorld" => {
                                played
                                    .send(&[replay::answer(&command, json!({ "executionContextId": 1 }))])
                                    .await;
                            }
                            "Runtime.evaluate" => {
                                played
                                    .send(&[replay::answer(
                                        &command,
                                        json!({ "result": { "type": "object", "objectId": "guard-1" } }),
                                    )])
                                    .await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"]
                                    .as_str()
                                    .unwrap_or_default();
                                if func.contains("this.check(") {
                                    let arg = &command["params"]["arguments"][0]["value"];
                                    let selector = arg["selector"].as_str().unwrap_or_default().to_owned();
                                    let slice = arg["slice"].as_u64().expect("check carries slice");
                                    check_log.push((selector.clone(), slice));
                                    let value = if selector == "#target" {
                                        target_checks += 1;
                                        if target_checks == 1 {
                                            // Start Gesture 2 while Gesture 1 holds the turn.
                                            g2_started = true;
                                        }
                                        if *page_state.routed.borrow() > 0 {
                                            clock.sleep(Duration::from_millis(slice)).await;
                                            json!({
                                                "state": "waiting",
                                                "step": "enabled",
                                                "observed": "<button id=\"target\" disabled> is disabled",
                                            })
                                        } else {
                                            json!({
                                                "state": "armed",
                                                "x": 100.0,
                                                "y": 100.0,
                                                "width": 1280.0,
                                                "height": 720.0,
                                                "forced": false,
                                            })
                                        }
                                    } else {
                                        json!({
                                            "state": "armed",
                                            "x": 200.0,
                                            "y": 100.0,
                                            "width": 1280.0,
                                            "height": 720.0,
                                            "forced": false,
                                        })
                                    };
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "object", "value": value } }),
                                        )])
                                        .await;
                                } else if func.contains("this.disarm()") {
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "object", "value": { "state": "landed" } } }),
                                        )])
                                        .await;
                                } else {
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "undefined" } }),
                                        )])
                                        .await;
                                }
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        }

        assert!(
            g1_done.as_ref().is_some_and(Result::is_ok),
            "Gesture 1 must resume and succeed: {g1_done:?}"
        );
        assert!(
            g2_done.as_ref().is_some_and(Result::is_ok),
            "Gesture 2 must acquire yielded turn and succeed: {g2_done:?}"
        );
        assert_eq!(finish_order, vec!["#helper", "#target"]);
        assert_eq!(
            check_log,
            vec![
                ("#target".to_owned(), 300),
                ("#helper".to_owned(), 300),
                ("#target".to_owned(), 1_000),
            ],
            "expected routed slice cap on initial checks and full SLICE once routed==0"
        );
        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// When no route holds a request (`state.routed == 0`), a waiting gesture keeps
/// its single `PageOwner::turn` acquisition across multiple `Waiting` retries
/// (`ActionOwnerRoundTrips == 1` per gesture, zero C3 regression) and preserves
/// strict FIFO arrival order against a concurrent second gesture (`story:5-7`).
#[test]
fn guard_keeps_single_owner_round_trip_and_fifo_order_when_no_route_holds_request() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _page_state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);

        let mut g1_done: Option<Result<Acted, CallError>> = None;
        let mut g2_done: Option<Result<Acted, CallError>> = None;
        let mut check_log: Vec<(String, u64)> = Vec::new();
        let mut finish_order: Vec<&'static str> = Vec::new();
        {
            let g1_req =
                click_request(Duration::from_secs(5), &live, &owner, &page_id, &session_id);
            let mut g2_req =
                click_request(Duration::from_secs(5), &live, &owner, &page_id, &session_id);
            g2_req.locator = crate::locator::LocatorRef::plain("#second");

            let mut g1 = Some(Box::pin(act(&driver, g1_req, &clock)));
            let mut g2 = Some(Box::pin(act(&driver, g2_req, &clock)));
            let mut g2_started = false;
            let mut target_checks = 0usize;

            while g1_done.is_none() || g2_done.is_none() {
                tokio::select! {
                    biased;
                    res = async {
                        match g1.as_mut() {
                            Some(fut) => fut.await,
                            None => std::future::pending().await,
                        }
                    } => {
                        g1 = None;
                        g1_done = Some(res);
                        finish_order.push("#target");
                    }
                    res = async {
                        if g2_started {
                            match g2.as_mut() {
                                Some(fut) => fut.await,
                                None => std::future::pending().await,
                            }
                        } else {
                            std::future::pending().await
                        }
                    } => {
                        g2 = None;
                        g2_done = Some(res);
                        finish_order.push("#second");
                    }
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let method = command["method"].as_str().unwrap_or_default();
                        match method {
                            "Page.createIsolatedWorld" => {
                                played
                                    .send(&[replay::answer(&command, json!({ "executionContextId": 1 }))])
                                    .await;
                            }
                            "Runtime.evaluate" => {
                                played
                                    .send(&[replay::answer(
                                        &command,
                                        json!({ "result": { "type": "object", "objectId": "guard-1" } }),
                                    )])
                                    .await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"]
                                    .as_str()
                                    .unwrap_or_default();
                                if func.contains("this.check(") {
                                    let arg = &command["params"]["arguments"][0]["value"];
                                    let selector = arg["selector"].as_str().unwrap_or_default().to_owned();
                                    let slice = arg["slice"].as_u64().expect("check carries slice");
                                    check_log.push((selector.clone(), slice));
                                    let value = if selector == "#target" {
                                        target_checks += 1;
                                        if target_checks == 1 {
                                            g2_started = true;
                                        }
                                        if target_checks < 3 {
                                            json!({
                                                "state": "waiting",
                                                "step": "enabled",
                                                "observed": "<button id=\"target\" disabled> is disabled",
                                            })
                                        } else {
                                            json!({
                                                "state": "armed",
                                                "x": 100.0,
                                                "y": 100.0,
                                                "width": 1280.0,
                                                "height": 720.0,
                                                "forced": false,
                                            })
                                        }
                                    } else {
                                        json!({
                                            "state": "armed",
                                            "x": 200.0,
                                            "y": 100.0,
                                            "width": 1280.0,
                                            "height": 720.0,
                                            "forced": false,
                                        })
                                    };
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "object", "value": value } }),
                                        )])
                                        .await;
                                } else if func.contains("this.disarm()") {
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "object", "value": { "state": "landed" } } }),
                                        )])
                                        .await;
                                } else {
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "undefined" } }),
                                        )])
                                        .await;
                                }
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        }

        assert!(g1_done.as_ref().is_some_and(Result::is_ok), "{g1_done:?}");
        assert!(g2_done.as_ref().is_some_and(Result::is_ok), "{g2_done:?}");
        assert_eq!(finish_order, vec!["#target", "#second"]);
        assert_eq!(
            check_log,
            vec![
                ("#target".to_owned(), 1_000),
                ("#target".to_owned(), 1_000),
                ("#target".to_owned(), 1_000),
                ("#second".to_owned(), 1_000),
            ],
            "routed==0 must never yield between retries or shrink SLICE"
        );
        assert_eq!(
            metrics.counted_work().read(Row::ActionOwnerRoundTrips),
            2,
            "expected exactly 1 PageOwner::turn round trip per gesture when routed==0"
        );
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
    });
}

/// `locator.drag_to` yields `GestureTurn` between Phase 1 source checks while
/// `state.routed > 0`, and NEVER yields during Phase 2 while the primary mouse
/// button is held down (ADR 0085).
#[test]
fn drag_to_yields_in_phase_1_when_routed_but_never_in_phase_2() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, page_state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);
        page_state.routed.send_replace(1);

        let mut drag_done: Option<Result<Acted, CallError>> = None;
        let mut helper_done: Option<Result<Acted, CallError>> = None;
        let mut interloper_done: Option<Result<Acted, CallError>> = None;
        let mut check_log: Vec<(String, String, u64)> = Vec::new();
        {
            let mut drag_req =
                click_request(Duration::from_secs(5), &live, &owner, &page_id, &session_id);
            drag_req.operation = "locator.drag_to";
            drag_req.locator = crate::locator::LocatorRef::plain("#source");
            drag_req.action = Action::DragTo(goodfetch_protocol::page::Locator {
                page_id: page_id.clone(),
                selector: "#drop-zone".to_owned(),
                by: None,
                steps: Vec::new(),
                frames: Vec::new(),
            });

            let mut helper_req =
                click_request(Duration::from_secs(5), &live, &owner, &page_id, &session_id);
            helper_req.locator = crate::locator::LocatorRef::plain("#helper");

            let mut interloper_req =
                click_request(Duration::from_secs(5), &live, &owner, &page_id, &session_id);
            interloper_req.locator = crate::locator::LocatorRef::plain("#interloper");

            let mut drag = Some(Box::pin(act(&driver, drag_req, &clock)));
            let mut helper = Some(Box::pin(act(&driver, helper_req, &clock)));
            let mut interloper = Some(Box::pin(act(&driver, interloper_req, &clock)));
            let mut helper_started = false;
            let mut interloper_started = false;
            let mut source_checks = 0usize;
            let mut target_checks = 0usize;

            while drag_done.is_none() || helper_done.is_none() || interloper_done.is_none() {
                tokio::select! {
                    biased;
                    res = async {
                        match drag.as_mut() {
                            Some(fut) => fut.await,
                            None => std::future::pending().await,
                        }
                    } => {
                        drag = None;
                        drag_done = Some(res);
                    }
                    res = async {
                        if helper_started {
                            match helper.as_mut() {
                                Some(fut) => fut.await,
                                None => std::future::pending().await,
                            }
                        } else {
                            std::future::pending().await
                        }
                    } => {
                        helper = None;
                        helper_done = Some(res);
                        page_state.routed.send_replace(0);
                    }
                    res = async {
                        if interloper_started {
                            match interloper.as_mut() {
                                Some(fut) => fut.await,
                                None => std::future::pending().await,
                            }
                        } else {
                            std::future::pending().await
                        }
                    } => {
                        interloper = None;
                        interloper_done = Some(res);
                    }
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let method = command["method"].as_str().unwrap_or_default();
                        match method {
                            "Page.createIsolatedWorld" => {
                                played
                                    .send(&[replay::answer(&command, json!({ "executionContextId": 1 }))])
                                    .await;
                            }
                            "Runtime.evaluate" => {
                                played
                                    .send(&[replay::answer(
                                        &command,
                                        json!({ "result": { "type": "object", "objectId": "guard-1" } }),
                                    )])
                                    .await;
                            }
                            "DOM.getDocument" => {
                                played
                                    .send(&[replay::answer(&command, empty_dom_root())])
                                    .await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"]
                                    .as_str()
                                    .unwrap_or_default();
                                if func.contains("this.check(") {
                                    let arg = &command["params"]["arguments"][0]["value"];
                                    let action = arg["action"].as_str().unwrap_or_default().to_owned();
                                    let selector = arg["selector"].as_str().unwrap_or_default().to_owned();
                                    let slice = arg["slice"].as_u64().expect("check carries slice");
                                    check_log.push((action.clone(), selector.clone(), slice));
                                    let value = match action.as_str() {
                                        "drag_source" => {
                                            source_checks += 1;
                                            if source_checks == 1 {
                                                helper_started = true;
                                            }
                                            if *page_state.routed.borrow() > 0 {
                                                clock.sleep(Duration::from_millis(slice)).await;
                                                json!({
                                                    "state": "waiting",
                                                    "step": "visible",
                                                    "observed": "hidden",
                                                })
                                            } else {
                                                json!({
                                                    "state": "armed",
                                                    "x": 50.0,
                                                    "y": 50.0,
                                                    "width": 1280.0,
                                                    "height": 720.0,
                                                    "forced": false,
                                                })
                                            }
                                        }
                                        "drag_target" => {
                                            target_checks += 1;
                                            if target_checks == 1 {
                                                json!({
                                                    "state": "waiting",
                                                    "step": "visible",
                                                    "observed": "drop zone hidden",
                                                })
                                            } else {
                                                json!({
                                                    "state": "armed",
                                                    "x": 250.0,
                                                    "y": 150.0,
                                                    "width": 1280.0,
                                                    "height": 720.0,
                                                    "forced": false,
                                                })
                                            }
                                        }
                                        _ => json!({
                                            "state": "armed",
                                            "x": 300.0,
                                            "y": 100.0,
                                            "width": 1280.0,
                                            "height": 720.0,
                                            "forced": false,
                                        }),
                                    };
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "object", "value": value } }),
                                        )])
                                        .await;
                                } else if func.contains("this.disarm()") {
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "object", "value": { "state": "landed" } } }),
                                        )])
                                        .await;
                                } else {
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "undefined" } }),
                                        )])
                                        .await;
                                }
                            }
                            "Input.dispatchMouseEvent" => {
                                if command["params"]["type"] == "mousePressed"
                                    && helper_done.is_some()
                                    && !interloper_started
                                {
                                    // Entering Phase 2 with mouse held down: arm routed=1 and start a
                                    // competing gesture; Phase 2 must NOT yield until mouseReleased.
                                    page_state.routed.send_replace(1);
                                    interloper_started = true;
                                }
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        }

        assert!(drag_done.as_ref().is_some_and(Result::is_ok), "{drag_done:?}");
        assert!(
            helper_done.as_ref().is_some_and(Result::is_ok),
            "{helper_done:?}"
        );
        assert!(
            interloper_done.as_ref().is_some_and(Result::is_ok),
            "{interloper_done:?}"
        );
        assert_eq!(
            check_log,
            vec![
                ("drag_source".to_owned(), "#source".to_owned(), 300),
                ("pointer".to_owned(), "#helper".to_owned(), 300),
                ("drag_source".to_owned(), "#source".to_owned(), 1_000),
                ("drag_target".to_owned(), "#drop-zone".to_owned(), 1_000),
                ("drag_target".to_owned(), "#drop-zone".to_owned(), 1_000),
                ("pointer".to_owned(), "#interloper".to_owned(), 300),
            ],
            "Phase 1 must yield while routed>0; Phase 2 must keep turn and full SLICE while button is held"
        );
        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// While `state.routed > 0`, a `Seen::Scroll` retry under `stealth.human_input`
/// must keep `human_scrolled == true` across `yield_if_routed` so Iteration 2
/// falls back to `human_scroll: false` (`scrollAlign`) and completes instead of
/// livelocking until `timeout.action` expires (ADR 0085, `#3284`).
#[test]
fn guard_preserves_human_scrolled_across_routed_yield_and_falls_back_without_livelock() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, page_state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);
        page_state.routed.send_replace(1);

        let mut request =
            click_request(Duration::from_secs(5), &live, &owner, &page_id, &session_id);
        request.human_input = Some(test_human_input(7));

        let mut check_log: Vec<(bool, u64)> = Vec::new();
        let mut wheel_events = 0usize;
        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let method = command["method"].as_str().unwrap_or_default();
                        match method {
                            "Page.createIsolatedWorld" => {
                                played
                                    .send(&[replay::answer(&command, json!({ "executionContextId": 1 }))])
                                    .await;
                            }
                            "Runtime.evaluate" => {
                                played
                                    .send(&[replay::answer(
                                        &command,
                                        json!({ "result": { "type": "object", "objectId": "guard-1" } }),
                                    )])
                                    .await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"]
                                    .as_str()
                                    .unwrap_or_default();
                                if func.contains("this.check(") {
                                    let arg = &command["params"]["arguments"][0]["value"];
                                    let human_scroll = arg
                                        .get("human_scroll")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false);
                                    let slice = arg["slice"].as_u64().expect("check carries slice");
                                    check_log.push((human_scroll, slice));
                                    let value = if human_scroll {
                                        // Simulate an offscreen element (e.g. nested scroll container
                                        // or wheel preventDefault) that human wheel scroll cannot move.
                                        json!({
                                            "state": "scroll",
                                            "dx": 0.0,
                                            "dy": 400.0,
                                            "width": 1280.0,
                                            "height": 720.0,
                                        })
                                    } else {
                                        // Fallback `human_scroll: false` calls `scrollAlign` and arms.
                                        json!({
                                            "state": "armed",
                                            "x": 100.0,
                                            "y": 100.0,
                                            "width": 1280.0,
                                            "height": 720.0,
                                            "forced": false,
                                        })
                                    };
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "object", "value": value } }),
                                        )])
                                        .await;
                                } else if func.contains("this.disarm()") {
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "object", "value": { "state": "landed" } } }),
                                        )])
                                        .await;
                                } else {
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "undefined" } }),
                                        )])
                                        .await;
                                }
                            }
                            "Input.dispatchMouseEvent" => {
                                if command["params"]["type"] == "mouseWheel" {
                                    wheel_events += 1;
                                }
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        assert!(
            outcome.is_ok(),
            "Seen::Scroll under human_input + routed>0 must fall back cleanly instead of livelocking: {outcome:?}"
        );
        assert!(
            wheel_events > 0,
            "expected Iteration 1 to dispatch human wheel scroll"
        );
        assert_eq!(
            check_log,
            vec![(true, 300), (false, 300)],
            "expected human_scroll=true on Iteration 1 and fallback human_scroll=false after routed yield"
        );
        assert_eq!(
            metrics.counted_work().read(Row::ActionOwnerRoundTrips),
            2,
            "expected routed yield between Iteration 1 and Iteration 2"
        );
        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// While `state.routed > 0`, `guard::attempt` must keep `isolated_probed == true`
/// across `yield_if_routed` so Iteration 2 passes `SyncMode::AfterMiss` to
/// `ClosedShadowCache` and re-runs `DOM.getDocument` after backoff to discover
/// dynamically attached closed author shadow roots (`#3284`).
#[test]
fn guard_preserves_isolated_probed_across_routed_yield_for_closed_shadow_resync() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let driver = driver.with_progress(live.run.progress.clone(), clock);
        let metrics = Metrics::default();
        let (session_tasks, owner, page_state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);
        page_state.routed.send_replace(1);

        let request =
            click_request(Duration::from_secs(5), &live, &owner, &page_id, &session_id);

        let mut get_document_calls = 0usize;
        let mut closed_root_registered = false;
        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let method = command["method"].as_str().unwrap_or_default();
                        match method {
                            "Page.createIsolatedWorld" => {
                                played
                                    .send(&[replay::answer(&command, json!({ "executionContextId": 1 }))])
                                    .await;
                            }
                            "Runtime.evaluate" => {
                                played
                                    .send(&[replay::answer(
                                        &command,
                                        json!({ "result": { "type": "object", "objectId": "guard-1" } }),
                                    )])
                                    .await;
                            }
                            "Page.getFrameTree" => {
                                played
                                    .send(&[replay::answer(
                                        &command,
                                        json!({
                                            "frameTree": {
                                                "frame": {
                                                    "id": replay::FRAME,
                                                    "loaderId": "loader-main",
                                                    "url": "https://site.test/",
                                                    "domainAndRegistry": "site.test",
                                                    "securityOrigin": "https://site.test",
                                                    "mimeType": "text/html",
                                                    "secureContextType": "Secure",
                                                    "crossOriginIsolatedContextType": "NotIsolated",
                                                    "gatedAPIFeatures": [],
                                                },
                                                "childFrames": [],
                                            }
                                        }),
                                    )])
                                    .await;
                            }
                            "DOM.getDocument" => {
                                get_document_calls += 1;
                                let root = if get_document_calls == 1 {
                                    // Iteration 1: no closed shadow root attached yet.
                                    json!({
                                        "nodeId": 1,
                                        "backendNodeId": 1,
                                        "nodeType": 9,
                                        "nodeName": "#document",
                                        "localName": "",
                                        "nodeValue": "",
                                        "children": [],
                                    })
                                } else {
                                    // Iteration 2 (AfterMiss resync): closed shadow root attached.
                                    json!({
                                        "nodeId": 1,
                                        "backendNodeId": 1,
                                        "nodeType": 9,
                                        "nodeName": "#document",
                                        "localName": "",
                                        "nodeValue": "",
                                        "children": [{
                                            "nodeId": 2,
                                            "backendNodeId": 10,
                                            "nodeType": 1,
                                            "nodeName": "DIV",
                                            "localName": "div",
                                            "nodeValue": "",
                                            "shadowRoots": [{
                                                "nodeId": 3,
                                                "backendNodeId": 11,
                                                "nodeType": 11,
                                                "nodeName": "#document-fragment",
                                                "localName": "",
                                                "nodeValue": "",
                                                "shadowRootType": "closed",
                                                "children": [],
                                            }],
                                        }],
                                    })
                                };
                                played
                                    .send(&[replay::answer(&command, json!({ "root": root }))])
                                    .await;
                            }
                            "DOM.resolveNode" => {
                                let backend_id = command["params"]["backendNodeId"]
                                    .as_i64()
                                    .unwrap_or_default();
                                played
                                    .send(&[replay::answer(
                                        &command,
                                        json!({
                                            "object": {
                                                "type": "object",
                                                "objectId": format!("node-{backend_id}"),
                                            }
                                        }),
                                    )])
                                    .await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"]
                                    .as_str()
                                    .unwrap_or_default();
                                if func.contains("this.check(") {
                                    let value = if closed_root_registered {
                                        json!({
                                            "state": "armed",
                                            "x": 100.0,
                                            "y": 100.0,
                                            "width": 1280.0,
                                            "height": 720.0,
                                            "forced": false,
                                        })
                                    } else {
                                        let slice = command["params"]["arguments"][0]["value"]
                                            ["slice"]
                                            .as_u64()
                                            .expect("check carries slice");
                                        clock.sleep(Duration::from_millis(slice)).await;
                                        json!({
                                            "state": "waiting",
                                            "step": "attached",
                                            "observed": "no element matches #target",
                                        })
                                    };
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "object", "value": value } }),
                                        )])
                                        .await;
                                } else if func.contains("goodfetch.guard.closedRoots") {
                                    closed_root_registered = true;
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "undefined" } }),
                                        )])
                                        .await;
                                } else if func.contains("this.disarm()") {
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "object", "value": { "state": "landed" } } }),
                                        )])
                                        .await;
                                } else {
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "undefined" } }),
                                        )])
                                        .await;
                                }
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        assert!(
            outcome.is_ok(),
            "closed shadow root resync via SyncMode::AfterMiss must succeed across routed yield: {outcome:?}"
        );
        assert_eq!(
            get_document_calls, 2,
            "expected DOM.getDocument on Iteration 1 (Cached miss) and Iteration 2 (AfterMiss resync)"
        );
        assert!(
            closed_root_registered,
            "expected resynced closed shadow root to be registered in the guard isolated world"
        );
        assert_eq!(
            metrics.counted_work().read(Row::ActionOwnerRoundTrips),
            2,
            "expected routed yield between Iteration 1 and Iteration 2"
        );
        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

fn test_layout_metrics(width: i32, height: i32) -> Value {
    let w = f64::from(width);
    let h = f64::from(height);
    let layout = json!({
        "pageX": 0,
        "pageY": 0,
        "clientWidth": width,
        "clientHeight": height,
    });
    let visual = json!({
        "offsetX": 0.0,
        "offsetY": 0.0,
        "pageX": 0.0,
        "pageY": 0.0,
        "clientWidth": w,
        "clientHeight": h,
        "scale": 1.0,
    });
    let rect = json!({ "x": 0.0, "y": 0.0, "width": w, "height": h });
    json!({
        "layoutViewport": layout,
        "visualViewport": visual,
        "contentSize": rect,
        "cssLayoutViewport": layout,
        "cssVisualViewport": visual,
        "cssContentSize": rect,
    })
}

fn test_box_model(x: i32, y: i32, width: i32, height: i32) -> Value {
    let (xf, yf, wf, hf) = (
        f64::from(x),
        f64::from(y),
        f64::from(width),
        f64::from(height),
    );
    let quad = json!([xf, yf, xf + wf, yf, xf + wf, yf + hf, xf, yf + hf]);
    json!({
        "model": {
            "content": quad,
            "padding": quad,
            "border": quad,
            "margin": quad,
            "width": width,
            "height": height,
        }
    })
}

fn frame_owner_node(child_frame: &str) -> Value {
    json!({
        "node": {
            "nodeId": 2,
            "backendNodeId": 20,
            "nodeType": 1,
            "nodeName": "IFRAME",
            "localName": "iframe",
            "nodeValue": "",
            "frameId": child_frame,
        }
    })
}

fn empty_dom_root() -> Value {
    json!({
        "root": {
            "nodeId": 1,
            "backendNodeId": 1,
            "nodeType": 9,
            "nodeName": "#document",
            "localName": "",
            "nodeValue": "",
            "children": [],
        }
    })
}

fn frame_request<'a>(
    operation: &'static str,
    locator: &'a Locator,
    action: Action,
    timeout: Duration,
    live: &'a LiveRun,
    owner: &'a PageOwner,
    session_id: &'a SessionId,
) -> Request<'a> {
    let mut request = click_request(timeout, live, owner, &locator.page_id, session_id);
    request.operation = operation;
    request.locator = crate::locator::LocatorRef::of(locator);
    request.action = action;
    request
}

fn cdp_error_reply(command: &Value, message: &str) -> Value {
    json!({
        "id": command["id"],
        "sessionId": replay::SESSION,
        "error": { "code": -32000, "message": message },
    })
}

/// Covers: story:5-15
///
/// Detaching or replacing a target child frame between `Seen::Armed`
/// observation and `DOM.getFrameOwner` / pointer dispatch must disarm the
/// detached frame without sending any mouse event to the replacement frame
/// (ADR 0085, `#3285` AC 1).
#[test]
fn frame_locator_click_detach_or_replace_dispatches_nothing_to_replacement() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);
        let locator = FrameLocator::new(page_id.clone(), Some("#slot")).locator("#btn");
        let request = frame_request(
            "locator.click",
            &locator,
            Action::Click(super::ClickOptions::default()),
            Duration::from_millis(400),
            &live,
            &owner,
            &session_id,
        );

        let mut replaced = false;
        let mut mouse_events = 0usize;
        let mut disarms_on_frame_1 = 0usize;
        let mut disarms_on_frame_2 = 0usize;
        let mut checked_frames: Vec<&'static str> = Vec::new();

        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let reply = match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                let ctx = match command["params"]["frameId"].as_str().unwrap_or_default() {
                                    "frame-1" => 11,
                                    "frame-2" => 22,
                                    _ => 1,
                                };
                                replay::answer(&command, json!({ "executionContextId": ctx }))
                            }
                            "Runtime.evaluate" => {
                                let obj = match command["params"]["contextId"].as_i64().unwrap_or(1) {
                                    11 => "guard-frame-1",
                                    22 => "guard-frame-2",
                                    _ => "guard-main",
                                };
                                replay::answer(&command, json!({ "result": { "type": "object", "objectId": obj } }))
                            }
                            "DOM.describeNode" => {
                                let frame = if command["params"]["objectId"].as_str() == Some("owner-frame-2") {
                                    "frame-2"
                                } else {
                                    "frame-1"
                                };
                                replay::answer(&command, frame_owner_node(frame))
                            }
                            "DOM.getFrameOwner" => {
                                if command["params"]["frameId"].as_str() == Some("frame-1") && replaced {
                                    cdp_error_reply(&command, "No frame for given id found")
                                } else {
                                    replay::answer(&command, json!({ "backendNodeId": 20 }))
                                }
                            }
                            "DOM.getDocument" => replay::answer(&command, child_frame_closed_root_dom("frame-1", &[])),
                            "Runtime.callFunctionOn" => {
                                let obj = command["params"]["objectId"].as_str().unwrap_or_default();
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.resolve(") {
                                    let owner_id = if replaced { "owner-frame-2" } else { "owner-frame-1" };
                                    replay::answer(&command, json!({ "result": { "type": "object", "subtype": "node", "objectId": owner_id } }))
                                } else if func.contains("this.check(") {
                                    assert_ne!(obj, "guard-main", "frame locator must never check main frame");
                                    if obj == "guard-frame-1" {
                                        checked_frames.push("frame-1");
                                        replaced = true;
                                        replay::answer(&command, json!({
                                            "result": {
                                                "type": "object",
                                                "value": { "state": "armed", "x": 40.0, "y": 20.0, "width": 300.0, "height": 200.0, "forced": false }
                                            }
                                        }))
                                    } else {
                                        checked_frames.push("frame-2");
                                        let slice = command["params"]["arguments"][0]["value"]["slice"].as_u64().unwrap_or(50);
                                        clock.sleep(Duration::from_millis(slice)).await;
                                        replay::answer(&command, json!({
                                            "result": {
                                                "type": "object",
                                                "value": { "state": "waiting", "step": "attached", "observed": "no #btn in replacement" }
                                            }
                                        }))
                                    }
                                } else if func.contains("this.disarm()") {
                                    if obj == "guard-frame-1" {
                                        disarms_on_frame_1 += 1;
                                        cdp_error_reply(&command, "Cannot find context with specified id")
                                    } else {
                                        disarms_on_frame_2 += 1;
                                        replay::answer(&command, json!({ "result": { "type": "object", "value": { "state": "landed" } } }))
                                    }
                                } else {
                                    replay::answer(&command, json!({ "result": { "type": "undefined" } }))
                                }
                            }
                            "Input.dispatchMouseEvent" => {
                                mouse_events += 1;
                                replay::answer(&command, json!({}))
                            }
                            _ => replay::answer(&command, json!({})),
                        };
                        played.send(&[reply]).await;
                    }
                }
            }
        };

        let err = outcome.expect_err("detached/replaced target frame must not succeed");
        assert_eq!(err.code(), "deadline_exceeded", "{err:?}");
        assert_eq!(mouse_events, 0, "zero mouse input may dispatch to detached or replacement frame");
        assert_eq!(disarms_on_frame_1, 1, "expected best-effort disarm on detached frame-1");
        assert_eq!(disarms_on_frame_2, 0, "replacement frame-2 must never be disarmed");
        assert!(checked_frames.contains(&"frame-1") && checked_frames.contains(&"frame-2"));

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// Covers: story:5-15
///
/// Detaching or replacing a target child frame between `Seen::Focused`
/// observation and `setValue` / `Input.insertText` must keep follow-up calls
/// pinned to the detached frame context and dispatch nothing to the
/// replacement frame (ADR 0085, `#3285` AC 1).
#[test]
fn frame_locator_fill_detach_or_replace_dispatches_nothing_to_replacement() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);
        let locator = FrameLocator::new(page_id.clone(), Some("#slot")).locator("#field");
        let request = frame_request(
            "locator.fill",
            &locator,
            Action::Fill("secret-val".to_owned()),
            Duration::from_millis(400),
            &live,
            &owner,
            &session_id,
        );

        let mut replaced = false;
        let mut insert_text_calls = 0usize;
        let mut set_value_on_frame_1 = 0usize;
        let mut set_value_on_frame_2 = 0usize;

        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let reply = match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                let ctx = match command["params"]["frameId"].as_str().unwrap_or_default() {
                                    "frame-1" => 11,
                                    "frame-2" => 22,
                                    _ => 1,
                                };
                                replay::answer(&command, json!({ "executionContextId": ctx }))
                            }
                            "Runtime.evaluate" => {
                                let obj = match command["params"]["contextId"].as_i64().unwrap_or(1) {
                                    11 => "guard-frame-1",
                                    22 => "guard-frame-2",
                                    _ => "guard-main",
                                };
                                replay::answer(&command, json!({ "result": { "type": "object", "objectId": obj } }))
                            }
                            "DOM.describeNode" => {
                                let frame = if command["params"]["objectId"].as_str() == Some("owner-frame-2") {
                                    "frame-2"
                                } else {
                                    "frame-1"
                                };
                                replay::answer(&command, frame_owner_node(frame))
                            }
                            "DOM.getDocument" => replay::answer(&command, child_frame_closed_root_dom("frame-1", &[])),
                            "Runtime.callFunctionOn" => {
                                let obj = command["params"]["objectId"].as_str().unwrap_or_default();
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.resolve(") {
                                    let owner_id = if replaced { "owner-frame-2" } else { "owner-frame-1" };
                                    replay::answer(&command, json!({ "result": { "type": "object", "subtype": "node", "objectId": owner_id } }))
                                } else if func.contains("this.check(") {
                                    if obj == "guard-frame-1" {
                                        replaced = true;
                                        replay::answer(&command, json!({
                                            "result": { "type": "object", "value": { "state": "focused", "set_value": true, "password": false } }
                                        }))
                                    } else {
                                        let slice = command["params"]["arguments"][0]["value"]["slice"].as_u64().unwrap_or(50);
                                        clock.sleep(Duration::from_millis(slice)).await;
                                        replay::answer(&command, json!({
                                            "result": { "type": "object", "value": { "state": "waiting", "step": "attached", "observed": "no #field in replacement" } }
                                        }))
                                    }
                                } else if func.contains("this.setValue(") {
                                    if obj == "guard-frame-1" {
                                        set_value_on_frame_1 += 1;
                                        cdp_error_reply(&command, "Cannot find context with specified id")
                                    } else {
                                        set_value_on_frame_2 += 1;
                                        replay::answer(&command, json!({ "result": { "type": "object", "value": { "state": "done" } } }))
                                    }
                                } else {
                                    replay::answer(&command, json!({ "result": { "type": "undefined" } }))
                                }
                            }
                            "Input.insertText" => {
                                insert_text_calls += 1;
                                replay::answer(&command, json!({}))
                            }
                            _ => replay::answer(&command, json!({})),
                        };
                        played.send(&[reply]).await;
                    }
                }
            }
        };

        let err = outcome.expect_err("replaced fill frame must not succeed");
        assert_eq!(err.code(), "deadline_exceeded", "{err:?}");
        assert_eq!(set_value_on_frame_1, 1, "setValue must target pinned detached frame-1");
        assert_eq!(set_value_on_frame_2, 0, "setValue must never target replacement frame-2");
        assert_eq!(insert_text_calls, 0, "Input.insertText must never dispatch to replacement frame-2");

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// Covers: story:5-15
///
/// A frame-locator action whose owner frame never attaches expires at
/// `timeout.action` with `deadline_exceeded` (`waited_for: target_attached`),
/// never checks or falls back to the main frame, dispatches zero input, and
/// leaves zero `CdpPendingOrphans` (ADR 0085, `#3285` AC 1).
#[test]
fn frame_locator_deadline_exceeded_without_falling_back_to_main_frame() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);
        let locator = FrameLocator::new(page_id.clone(), Some("#missing-frame")).locator("#btn");
        let request = frame_request(
            "locator.click",
            &locator,
            Action::Click(super::ClickOptions::default()),
            Duration::from_millis(250),
            &live,
            &owner,
            &session_id,
        );

        let mut main_check_calls = 0usize;
        let mut mouse_events = 0usize;
        let start = clock.now();
        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let reply = match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                replay::answer(&command, json!({ "executionContextId": 1 }))
                            }
                            "Runtime.evaluate" => replay::answer(
                                &command,
                                json!({ "result": { "type": "object", "objectId": "guard-main" } }),
                            ),
                            "DOM.getDocument" => replay::answer(&command, empty_dom_root()),
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.check(") {
                                    main_check_calls += 1;
                                }
                                replay::answer(&command, json!({ "result": { "type": "object", "subtype": "null", "value": null } }))
                            }
                            "Input.dispatchMouseEvent" => {
                                mouse_events += 1;
                                replay::answer(&command, json!({}))
                            }
                            _ => replay::answer(&command, json!({})),
                        };
                        played.send(&[reply]).await;
                    }
                }
            }
        };

        let elapsed = clock.now().saturating_duration_since(start);
        let err = outcome.expect_err("absent frame must expire with deadline_exceeded");
        assert_eq!(err.code(), "deadline_exceeded", "{err:?}");
        assert_eq!(
            err.details().and_then(|d| d.get("waited_for")).and_then(Value::as_str),
            Some("target_attached"),
            "{err:?}"
        );
        assert!(elapsed >= Duration::from_millis(250), "elapsed={elapsed:?}");
        assert_eq!(main_check_calls, 0, "must never fall back to checking main frame");
        assert_eq!(mouse_events, 0, "must dispatch zero input on deadline");

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// Covers: story:5-15
///
/// Cancelling (dropping) an in-flight frame-locator action between observation
/// and input releases `PageOwner`'s gesture turn so a subsequent action on the
/// same page succeeds immediately, dispatches zero input for the cancelled
/// call, and leaves zero `CdpPendingOrphans` (ADR 0085, `#3285` AC 1).
#[test]
fn frame_locator_cancellation_mid_action_cleans_up_turn_without_orphans() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);

        let locator = FrameLocator::new(page_id.clone(), Some("#slot")).locator("#btn");
        let cancelled_req = frame_request(
            "locator.click",
            &locator,
            Action::Click(super::ClickOptions::default()),
            Duration::from_secs(5),
            &live,
            &owner,
            &session_id,
        );

        let mut cancelled_at_frame_owner = 0usize;
        let mut mouse_events_before_followup = 0usize;
        {
            let mut action = Some(Box::pin(act(&driver, cancelled_req, &clock)));
            loop {
                tokio::select! {
                    biased;
                    res = async {
                        match action.as_mut() {
                            Some(fut) => fut.await,
                            None => std::future::pending().await,
                        }
                    } => panic!("expected cancellation before completion, got {res:?}"),
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let method = command["method"].as_str().unwrap_or_default();
                        if method == "DOM.getFrameOwner" {
                            drop(action.take());
                            cancelled_at_frame_owner += 1;
                            played.send(&[replay::answer(&command, json!({ "backendNodeId": 20 }))]).await;
                            break;
                        }
                        let reply = match method {
                            "Page.createIsolatedWorld" => {
                                let ctx = if command["params"]["frameId"].as_str() == Some("frame-1") { 11 } else { 1 };
                                replay::answer(&command, json!({ "executionContextId": ctx }))
                            }
                            "Runtime.evaluate" => {
                                let obj = if command["params"]["contextId"].as_i64() == Some(11) { "guard-frame-1" } else { "guard-main" };
                                replay::answer(&command, json!({ "result": { "type": "object", "objectId": obj } }))
                            }
                            "DOM.describeNode" => replay::answer(&command, frame_owner_node("frame-1")),
                            "DOM.getDocument" => replay::answer(&command, child_frame_closed_root_dom("frame-1", &[])),
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.resolve(") {
                                    replay::answer(&command, json!({ "result": { "type": "object", "subtype": "node", "objectId": "owner-frame-1" } }))
                                } else if func.contains("this.check(") {
                                    replay::answer(&command, json!({
                                        "result": { "type": "object", "value": { "state": "armed", "x": 40.0, "y": 20.0, "width": 300.0, "height": 200.0, "forced": false } }
                                    }))
                                } else {
                                    replay::answer(&command, json!({ "result": { "type": "undefined" } }))
                                }
                            }
                            "Input.dispatchMouseEvent" => {
                                mouse_events_before_followup += 1;
                                replay::answer(&command, json!({}))
                            }
                            _ => replay::answer(&command, json!({})),
                        };
                        played.send(&[reply]).await;
                    }
                }
            }
        }
        assert_eq!(cancelled_at_frame_owner, 1);
        assert_eq!(mouse_events_before_followup, 0);

        let followup_req =
            click_request(Duration::from_secs(2), &live, &owner, &page_id, &session_id);
        let followup_outcome = {
            let action = act(&driver, followup_req, &clock);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let reply = if command["method"] == "Runtime.callFunctionOn" {
                            let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                            let value = if func.contains("this.check(") {
                                json!({ "state": "armed", "x": 50.0, "y": 50.0, "width": 1280.0, "height": 720.0, "forced": false })
                            } else {
                                json!({ "state": "landed" })
                            };
                            replay::answer(&command, json!({ "result": { "type": "object", "value": value } }))
                        } else {
                            replay::answer(&command, json!({}))
                        };
                        played.send(&[reply]).await;
                    }
                }
            }
        };
        assert!(followup_outcome.is_ok(), "{followup_outcome:?}");

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// Regression for closed-shadow retry `frame_ctx` refresh (`frames/polling.rs`):
/// when the child frame reloads its guard world (`11 -> 12`) before the retry
/// check returns `Seen::Focused`, follow-up `setValue` must run on `guard-12`
/// rather than the stale pre-retry context `guard-11`.
#[test]
fn frame_locator_closed_shadow_retry_refreshes_context_for_followup_calls() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);
        let locator = FrameLocator::new(page_id.clone(), Some("#slot")).locator("#field");
        let request = frame_request(
            "locator.fill",
            &locator,
            Action::Fill("hello".to_owned()),
            Duration::from_secs(2),
            &live,
            &owner,
            &session_id,
        );

        let mut frame1_worlds = 0usize;
        let mut frame1_checks = 0usize;
        let mut set_value_object: Option<String> = None;

        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let reply = match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                let ctx = if command["params"]["frameId"].as_str() == Some("frame-1") {
                                    frame1_worlds += 1;
                                    if frame1_worlds == 1 { 11 } else { 12 }
                                } else {
                                    1
                                };
                                replay::answer(&command, json!({ "executionContextId": ctx }))
                            }
                            "Runtime.evaluate" => {
                                let ctx = command["params"]["contextId"].as_i64().unwrap_or(1);
                                replay::answer(&command, json!({ "result": { "type": "object", "objectId": format!("guard-{ctx}") } }))
                            }
                            "DOM.describeNode" => replay::answer(&command, frame_owner_node("frame-1")),
                            "DOM.getDocument" => {
                                let closed_host = json!({
                                    "nodeId": 4, "backendNodeId": 10, "nodeType": 1,
                                    "nodeName": "DIV", "localName": "div", "nodeValue": "",
                                    "shadowRoots": [{
                                        "nodeId": 5, "backendNodeId": 11, "nodeType": 11,
                                        "nodeName": "#document-fragment", "localName": "", "nodeValue": "",
                                        "shadowRootType": "closed", "children": [],
                                    }],
                                });
                                let child_doc = json!({
                                    "nodeId": 3, "backendNodeId": 3, "nodeType": 9,
                                    "nodeName": "#document", "localName": "", "nodeValue": "",
                                    "children": [closed_host],
                                });
                                replay::answer(
                                    &command,
                                    json!({
                                        "root": {
                                            "nodeId": 1, "backendNodeId": 1, "nodeType": 9,
                                            "nodeName": "#document", "localName": "", "nodeValue": "",
                                            "children": [{
                                                "nodeId": 2, "backendNodeId": 2, "nodeType": 1,
                                                "nodeName": "IFRAME", "localName": "iframe", "nodeValue": "",
                                                "frameId": "frame-1",
                                                "contentDocument": child_doc,
                                            }],
                                        }
                                    }),
                                )
                            }
                            "DOM.resolveNode" => {
                                let bid = command["params"]["backendNodeId"].as_i64().unwrap_or(0);
                                replay::answer(&command, json!({ "object": { "type": "object", "objectId": format!("node-{bid}") } }))
                            }
                            "Runtime.callFunctionOn" => {
                                let obj = command["params"]["objectId"].as_str().unwrap_or_default().to_owned();
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.resolve(") {
                                    replay::answer(&command, json!({ "result": { "type": "object", "subtype": "node", "objectId": "owner-frame-1" } }))
                                } else if func.contains("this.check(") {
                                    frame1_checks += 1;
                                    if frame1_checks == 1 {
                                        replay::answer(&command, json!({
                                            "result": { "type": "object", "value": { "state": "waiting", "step": "attached", "observed": "not in light DOM" } }
                                        }))
                                    } else {
                                        assert_eq!(obj, "guard-12", "retry check must run on refreshed context 12");
                                        replay::answer(&command, json!({
                                            "result": { "type": "object", "value": { "state": "focused", "set_value": true, "password": false } }
                                        }))
                                    }
                                } else if func.contains("goodfetch.guard.closedRoots") {
                                    driver.worlds().forget_guard(replay::SESSION, "frame-1", 11);
                                    replay::answer(&command, json!({ "result": { "type": "undefined" } }))
                                } else if func.contains("this.setValue(") {
                                    set_value_object = Some(obj);
                                    replay::answer(&command, json!({ "result": { "type": "object", "value": { "set": true, "gone": false } } }))
                                } else {
                                    replay::answer(&command, json!({ "result": { "type": "undefined" } }))
                                }
                            }
                            _ => replay::answer(&command, json!({})),
                        };
                        played.send(&[reply]).await;
                    }
                }
            }
        };

        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(
            set_value_object.as_deref(),
            Some("guard-12"),
            "turn.focus_child_frame must store refreshed retried_ctx (12), not stale ctx (11)"
        );
        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// Regression for selector-less fallback `probe_child_frame_action`: a child
/// frame's `Seen::Scroll` must translate into main-viewport dimensions with
/// `anchor_override = visible_frame_center(...)` so wheel scrolls land inside
/// the child frame rather than the main frame's center.
#[test]
fn fallback_child_frame_scroll_sets_visible_frame_center_anchor() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);
        let mut request =
            click_request(Duration::from_secs(5), &live, &owner, &page_id, &session_id);
        request.human_input = Some(test_human_input(11));

        let mut wheel_anchors: Vec<(f64, f64)> = Vec::new();
        let mut child_probes = 0usize;

        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let reply = match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                let ctx = if command["params"]["frameId"].as_str() == Some("child-1") { 2 } else { 1 };
                                replay::answer(&command, json!({ "executionContextId": ctx }))
                            }
                            "Runtime.evaluate" => replay::answer(
                                &command,
                                json!({ "result": { "type": "object", "objectId": "guard-main" } }),
                            ),
                            "Page.getFrameTree" => replay::answer(&command, json!({
                                "frameTree": {
                                    "frame": {
                                        "id": replay::FRAME, "loaderId": "loader-main",
                                        "url": "https://site.test/", "domainAndRegistry": "site.test",
                                        "securityOrigin": "https://site.test", "mimeType": "text/html",
                                        "secureContextType": "Secure", "crossOriginIsolatedContextType": "NotIsolated",
                                        "gatedAPIFeatures": [],
                                    },
                                    "childFrames": [{
                                        "frame": {
                                            "id": "child-1", "parentId": replay::FRAME, "loaderId": "loader-child",
                                            "url": "https://site.test/child", "domainAndRegistry": "site.test",
                                            "securityOrigin": "https://site.test", "mimeType": "text/html",
                                            "secureContextType": "Secure", "crossOriginIsolatedContextType": "NotIsolated",
                                            "gatedAPIFeatures": [],
                                        }
                                    }],
                                }
                            })),
                            "DOM.getDocument" => replay::answer(&command, child_frame_closed_root_dom("child-1", &[])),
                            "DOM.getFrameOwner" => replay::answer(&command, json!({ "backendNodeId": 20 })),
                            "DOM.getBoxModel" => replay::answer(&command, test_box_model(400, 300, 300, 200)),
                            "Page.getLayoutMetrics" => replay::answer(&command, test_layout_metrics(1280, 720)),
                            "Runtime.callFunctionOn" => {
                                let ctx = command["params"]["executionContextId"].as_i64();
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if ctx == Some(2) && func.contains("return await check(") {
                                    child_probes += 1;
                                    let value = if child_probes == 1 {
                                        json!({ "state": "scroll", "dx": 0.0, "dy": 200.0, "width": 300.0, "height": 200.0 })
                                    } else {
                                        json!({ "state": "armed", "x": 50.0, "y": 40.0, "width": 300.0, "height": 200.0, "forced": false })
                                    };
                                    replay::answer(&command, json!({ "result": { "type": "object", "value": value } }))
                                } else if func.contains("this.check(") {
                                    replay::answer(&command, json!({
                                        "result": { "type": "object", "value": { "state": "waiting", "step": "attached", "observed": "not in main frame" } }
                                    }))
                                } else if func.contains("this.disarm()") {
                                    replay::answer(&command, json!({ "result": { "type": "object", "value": { "state": "landed" } } }))
                                } else {
                                    replay::answer(&command, json!({ "result": { "type": "undefined" } }))
                                }
                            }
                            "Input.dispatchMouseEvent" => {
                                if command["params"]["type"] == "mouseWheel" {
                                    wheel_anchors.push((
                                        command["params"]["x"].as_f64().unwrap(),
                                        command["params"]["y"].as_f64().unwrap(),
                                    ));
                                }
                                replay::answer(&command, json!({}))
                            }
                            _ => replay::answer(&command, json!({})),
                        };
                        played.send(&[reply]).await;
                    }
                }
            }
        };

        assert!(outcome.is_ok(), "{outcome:?}");
        assert!(!wheel_anchors.is_empty(), "expected human wheel scroll inside child frame");
        for (ax, ay) in &wheel_anchors {
            assert!(
                (*ax - 550.0).abs() < 1e-6 && (*ay - 400.0).abs() < 1e-6,
                "fallback child-frame scroll must anchor over child frame center (550, 400), got ({ax}, {ay})"
            );
        }
        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// Short timeouts (`<= base_slice + WAIT_SLICE_HEADROOM`) reserve headroom when
/// closed roots were cached `None` so fallback closed-root and child-frame
/// probes can still run before deadline, while longer timeouts and normal
/// checks preserve `base_slice` (`SLICE` / `ROUTED_SLICE`).
#[test]
fn slice_with_probe_headroom_reserves_headroom_for_first_isolated_probe() {
    assert_eq!(
        super::slice_with_probe_headroom(Duration::from_millis(750), SLICE, true, true),
        Duration::from_millis(250)
    );
    assert_eq!(
        super::slice_with_probe_headroom(Duration::from_millis(1_200), SLICE, true, true),
        Duration::from_millis(250)
    );
    assert_eq!(
        super::slice_with_probe_headroom(Duration::from_millis(1_201), SLICE, true, true),
        SLICE
    );
    assert_eq!(
        super::slice_with_probe_headroom(Duration::from_secs(5), SLICE, true, true),
        SLICE
    );
    assert_eq!(
        super::slice_with_probe_headroom(
            Duration::from_secs(5),
            Duration::from_millis(300),
            true,
            true
        ),
        Duration::from_millis(300)
    );
    assert_eq!(
        super::slice_with_probe_headroom(Duration::from_millis(200), SLICE, true, true),
        Duration::from_millis(100)
    );
    assert_eq!(
        super::slice_with_probe_headroom(Duration::from_millis(200), SLICE, true, false),
        Duration::from_millis(200)
    );
    assert_eq!(
        super::slice_with_probe_headroom(Duration::from_millis(750), SLICE, false, true),
        Duration::from_millis(750)
    );
    assert_eq!(
        super::slice_with_probe_headroom(Duration::from_secs(5), SLICE, false, false),
        Duration::from_secs(1)
    );
    assert_eq!(
        super::slice_with_probe_headroom(
            Duration::from_secs(5),
            Duration::from_millis(300),
            false,
            false
        ),
        Duration::from_millis(300)
    );
}

/// Proves C2 command budgets through the real `guard::count` (0-match) and
/// `guard::ask(IsHidden)` entry points under `SyncMode::Cached` /
/// `SyncMode::AfterMiss` (wait budgets are covered by the parameterized
/// `guard_wait_meets_c2_command_budgets_by_state` test):
/// - Normal document (0 closed roots cached): steady-state `count` and
///   `ask(IsHidden)` send **1 CDP command** (`Runtime.callFunctionOn`), 0
///   `DOM.getDocument`, 0 `DOM.resolveNode`.
/// - Closed-root document (closed author roots cached): steady-state `count`
///   and `ask(IsHidden)` send **1 CDP command** (`Runtime.callFunctionOn`),
///   and an `AfterMiss` re-sync triggered by `dom_mutated` runs
///   `DOM.getDocument` without re-resolving already-registered closed roots.
#[test]
fn guard_count_ask_and_wait_meet_c2_command_budgets_on_normal_and_closed_root_docs() {
    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let page_id = PageId("page-1".to_owned());
        let cell = Arc::new(watch::Sender::new(page_id.clone()));
        let parts = page_owner_tests::parts(
            (&cell, &driver, &live),
            &Dialogs::default(),
            (
                started(cell.subscribe(), &driver, &live),
                hold_serving(&cell.subscribe(), &session_side()),
            ),
        );
        let session_tasks = TaskOwner::root(BlockingPolicy::Inline);
        let owner = PageOwner::start(
            (&session_tasks, session_tasks.child()),
            &tracing::Span::none(),
            (parts, GestureOrder::new().0),
            CallError::new(
                &CLOSED,
                "the page is closed",
                &json!({ "page_id": page_id }),
            ),
            &Metrics::default(),
        );

        let mut next_ctx = 0i64;
        let mut closed_roots: Vec<i64> = Vec::new();
        let mut commands: Vec<String> = Vec::new();
        let mut resolved_nodes: Vec<i64> = Vec::new();

        macro_rules! run_op {
            ($fut:expr, $reply_val:expr) => {{
                let fut = $fut;
                tokio::pin!(fut);
                let reply_val: Value = $reply_val;
                loop {
                    tokio::select! {
                        biased;
                        res = &mut fut => break res,
                        () = &mut engine => panic!("engine ended early"),
                        () = &mut connection => panic!("connection ended early"),
                        command = played.command() => {
                            let method = command["method"].as_str().unwrap_or_default().to_owned();
                            commands.push(method.clone());
                            let response = match method.as_str() {
                                "Page.createIsolatedWorld" => {
                                    next_ctx += 1;
                                    replay::answer(&command, json!({ "executionContextId": next_ctx }))
                                }
                                "Page.getFrameTree" => replay::answer(&command, json!({
                                    "frameTree": {
                                        "frame": {
                                            "id": replay::FRAME,
                                            "loaderId": "loader-1",
                                            "url": "https://site.test/",
                                            "domainAndRegistry": "site.test",
                                            "securityOrigin": "https://site.test",
                                            "mimeType": "text/html",
                                            "secureContextType": "Secure",
                                            "crossOriginIsolatedContextType": "NotIsolated",
                                            "gatedAPIFeatures": [],
                                        },
                                        "childFrames": [],
                                    }
                                })),
                                "Runtime.evaluate" => replay::answer(
                                    &command,
                                    json!({ "result": { "type": "object", "objectId": format!("guard-{next_ctx}") } }),
                                ),
                                "DOM.getDocument" => {
                                    let children: Vec<Value> = closed_roots
                                        .iter()
                                        .enumerate()
                                        .map(|(i, &bid)| {
                                            let base = 10 + i64::try_from(i).unwrap_or(0) * 2;
                                            json!({
                                                "nodeId": base,
                                                "backendNodeId": base,
                                                "nodeType": 1,
                                                "nodeName": "DIV",
                                                "localName": "div",
                                                "nodeValue": "",
                                                "shadowRoots": [{
                                                    "nodeId": base + 1,
                                                    "backendNodeId": bid,
                                                    "nodeType": 11,
                                                    "nodeName": "#document-fragment",
                                                    "localName": "",
                                                    "nodeValue": "",
                                                    "shadowRootType": "closed",
                                                }]
                                            })
                                        })
                                        .collect();
                                    replay::answer(&command, json!({
                                        "root": {
                                            "nodeId": 1,
                                            "backendNodeId": 1,
                                            "nodeType": 9,
                                            "nodeName": "#document",
                                            "localName": "",
                                            "nodeValue": "",
                                            "children": children,
                                        }
                                    }))
                                }
                                "DOM.resolveNode" => {
                                    let bid = command["params"]["backendNodeId"].as_i64().unwrap_or(0);
                                    resolved_nodes.push(bid);
                                    replay::answer(&command, json!({
                                        "object": { "type": "object", "objectId": format!("closed-{bid}") }
                                    }))
                                }
                                "Runtime.callFunctionOn" => {
                                    let is_register = command["params"]["functionDeclaration"]
                                        .as_str()
                                        .is_some_and(|s| s.contains("goodfetch.guard.closedRoots"));
                                    if is_register {
                                        replay::answer(&command, json!({ "result": { "type": "undefined" } }))
                                    } else {
                                        replay::answer(&command, json!({
                                            "result": { "type": "object", "value": reply_val }
                                        }))
                                    }
                                }
                                _ => replay::answer(&command, json!({})),
                            };
                            played.send(&[response]).await;
                        }
                    }
                }
            }};
        }

        let missing = crate::locator::LocatorRef {
            selector: "#missing",
            by: None,
            steps: &[],
            frames: &[],
        };
        let test_id = goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE;

        // Warm normal document (caches zero closed roots in `ClosedShadowSlot::Guard`).
        let warmed = run_op!(
            super::count(&owner, "locator.count", missing, test_id),
            json!({ "state": "count", "count": 0 })
        )
        .expect("warmup count");
        assert_eq!(warmed, 0);

        // 1. Normal document steady-state reads must each be 1 CDP command.
        let before = commands.len();
        let n = run_op!(
            super::count(&owner, "locator.count", missing, test_id),
            json!({ "state": "count", "count": 0 })
        )
        .expect("normal 0-match count");
        assert_eq!(n, 0);
        assert_eq!(
            &commands[before..],
            ["Runtime.callFunctionOn"],
            "normal doc 0-match guard::count must send 1 CDP command"
        );

        let before = commands.len();
        let hidden = run_op!(
            super::ask(
                &owner,
                "locator.is_hidden",
                missing,
                test_id,
                Form::Rust,
                super::Question::IsHidden,
            ),
            json!({ "state": "answer", "value": true })
        )
        .expect("normal is_hidden");
        assert!(hidden);
        assert_eq!(
            &commands[before..],
            ["Runtime.callFunctionOn"],
            "normal doc guard::ask(IsHidden) must send 1 CDP command"
        );

        // 2. Navigate to a document holding closed author shadow roots.
        closed_roots = vec![100, 101];
        let mut nav_sub = driver.events();
        played
            .send(&[json!({
                "method": "Page.frameNavigated",
                "sessionId": replay::SESSION,
                "params": {
                    "frame": {
                        "id": replay::FRAME,
                        "loaderId": "loader-2",
                        "url": "https://closed.test/",
                        "domainAndRegistry": "closed.test",
                        "securityOrigin": "https://closed.test",
                        "mimeType": "text/html",
                        "adFrameStatus": { "adFrameType": "none" },
                        "secureContextType": "Secure",
                        "crossOriginIsolatedContextType": "NotIsolated",
                        "gatedAPIFeatures": [],
                    },
                    "type": "Navigation"
                }
            })])
            .await;
        let _ = run_op!(nav_sub.next(), json!({}));

        // Warm closed-root document (registers roots 100, 101 once).
        let _ = run_op!(
            super::count(&owner, "locator.count", missing, test_id),
            json!({ "state": "count", "count": 0 })
        )
        .expect("closed-root warmup count");
        assert_eq!(resolved_nodes, vec![100, 101]);

        // Steady-state closed-root reads under `SyncMode::Cached` send 1 CDP command.
        let before = commands.len();
        let n = run_op!(
            super::count(&owner, "locator.count", missing, test_id),
            json!({ "state": "count", "count": 0 })
        )
        .expect("closed-root 0-match count");
        assert_eq!(n, 0);
        assert_eq!(
            &commands[before..],
            ["Runtime.callFunctionOn"],
            "closed-root steady-state guard::count must hit SyncMode::Cached (1 cmd)"
        );

        let before = commands.len();
        let hidden = run_op!(
            super::ask(
                &owner,
                "locator.is_hidden",
                missing,
                test_id,
                Form::Rust,
                super::Question::IsHidden,
            ),
            json!({ "state": "answer", "value": true })
        )
        .expect("closed-root is_hidden");
        assert!(hidden);
        assert_eq!(
            &commands[before..],
            ["Runtime.callFunctionOn"],
            "closed-root steady-state guard::ask(IsHidden) must hit SyncMode::Cached (1 cmd)"
        );

        // 3. `dom_mutated` triggers `SyncMode::AfterMiss` re-sync without re-resolving existing pairs.
        let before = commands.len();
        let resolved_before = resolved_nodes.len();
        let n = run_op!(
            super::count(&owner, "locator.count", missing, test_id),
            json!({ "state": "count", "count": 0, "dom_mutated": true })
        )
        .expect("closed-root AfterMiss count");
        assert_eq!(n, 0);
        assert_eq!(
            &commands[before..],
            [
                "Runtime.callFunctionOn",
                "DOM.getDocument",
                "Runtime.callFunctionOn"
            ],
            "dom_mutated must run SyncMode::AfterMiss re-sync and re-check without DOM.resolveNode"
        );
        assert_eq!(
            resolved_nodes.len(),
            resolved_before,
            "SyncMode::AfterMiss must not re-resolve already-registered closed-root pairs"
        );

        drop(nav_sub);
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
    });
}

/// Named parameterized C2 budget cases for `guard::wait` (`hidden`, `detached`,
/// `count`) on normal and closed-root documents under `SyncMode::Cached`
/// (ADR 0140, `#3286`).
#[rstest::rstest]
#[case::normal_hidden(
    false,
    "locator.wait_for",
    crate::guard::Awaited::State(goodfetch_protocol::page::waits::ElementState::Hidden),
    json!({ "state": "ready" }),
    2
)]
#[case::normal_detached(
    false,
    "locator.wait_for",
    crate::guard::Awaited::State(goodfetch_protocol::page::waits::ElementState::Detached),
    json!({ "state": "ready" }),
    2
)]
#[case::normal_count(
    false,
    "locator.wait_for_count",
    crate::guard::Awaited::Count(goodfetch_protocol::page::waits::Count { min: Some(0), max: Some(0) }),
    json!({ "state": "ready", "count": 0 }),
    2
)]
#[case::closed_hidden(
    true,
    "locator.wait_for",
    crate::guard::Awaited::State(goodfetch_protocol::page::waits::ElementState::Hidden),
    json!({ "state": "ready" }),
    3
)]
#[case::closed_detached(
    true,
    "locator.wait_for",
    crate::guard::Awaited::State(goodfetch_protocol::page::waits::ElementState::Detached),
    json!({ "state": "ready" }),
    3
)]
#[case::closed_count(
    true,
    "locator.wait_for_count",
    crate::guard::Awaited::Count(goodfetch_protocol::page::waits::Count { min: Some(0), max: Some(0) }),
    json!({ "state": "ready", "count": 0 }),
    3
)]
fn guard_wait_meets_c2_command_budgets_by_state(
    #[case] has_closed_roots: bool,
    #[case] operation: &'static str,
    #[case] awaited: super::Awaited,
    #[case] reply: Value,
    #[case] max_commands: usize,
) {
    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, _page_id, _session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);

        let closed_roots: Vec<i64> = if has_closed_roots {
            vec![100, 101]
        } else {
            Vec::new()
        };
        let mut next_ctx = 0i64;
        let mut commands: Vec<String> = Vec::new();
        let mut resolved_nodes: Vec<i64> = Vec::new();

        macro_rules! run_op {
            ($fut:expr, $reply_val:expr) => {{
                let fut = $fut;
                tokio::pin!(fut);
                let reply_val: Value = $reply_val;
                loop {
                    tokio::select! {
                        biased;
                        res = &mut fut => break res,
                        () = &mut engine => panic!("engine ended early"),
                        () = &mut connection => panic!("connection ended early"),
                        command = played.command() => {
                            let method = command["method"].as_str().unwrap_or_default().to_owned();
                            commands.push(method.clone());
                            let response = match method.as_str() {
                                "Page.createIsolatedWorld" => {
                                    next_ctx += 1;
                                    replay::answer(&command, json!({ "executionContextId": next_ctx }))
                                }
                                "Runtime.evaluate" => replay::answer(
                                    &command,
                                    json!({ "result": { "type": "object", "objectId": format!("guard-{next_ctx}") } }),
                                ),
                                "DOM.getDocument" => {
                                    let children: Vec<Value> = closed_roots
                                        .iter()
                                        .enumerate()
                                        .map(|(i, &bid)| {
                                            let base = 10 + i64::try_from(i).unwrap_or(0) * 2;
                                            json!({
                                                "nodeId": base,
                                                "backendNodeId": base,
                                                "nodeType": 1,
                                                "nodeName": "DIV",
                                                "localName": "div",
                                                "nodeValue": "",
                                                "shadowRoots": [{
                                                    "nodeId": base + 1,
                                                    "backendNodeId": bid,
                                                    "nodeType": 11,
                                                    "nodeName": "#document-fragment",
                                                    "localName": "",
                                                    "nodeValue": "",
                                                    "shadowRootType": "closed",
                                                }]
                                            })
                                        })
                                        .collect();
                                    replay::answer(&command, json!({
                                        "root": {
                                            "nodeId": 1,
                                            "backendNodeId": 1,
                                            "nodeType": 9,
                                            "nodeName": "#document",
                                            "localName": "",
                                            "nodeValue": "",
                                            "children": children,
                                        }
                                    }))
                                }
                                "DOM.resolveNode" => {
                                    let bid = command["params"]["backendNodeId"].as_i64().unwrap_or(0);
                                    resolved_nodes.push(bid);
                                    replay::answer(&command, json!({
                                        "object": { "type": "object", "objectId": format!("closed-{bid}") }
                                    }))
                                }
                                "Runtime.callFunctionOn" => {
                                    let is_register = command["params"]["functionDeclaration"]
                                        .as_str()
                                        .is_some_and(|s| s.contains("goodfetch.guard.closedRoots"));
                                    if is_register {
                                        replay::answer(&command, json!({ "result": { "type": "undefined" } }))
                                    } else {
                                        replay::answer(&command, json!({
                                            "result": { "type": "object", "value": reply_val }
                                        }))
                                    }
                                }
                                _ => replay::answer(&command, json!({})),
                            };
                            played.send(&[response]).await;
                        }
                    }
                }
            }};
        }

        let missing = crate::locator::LocatorRef::plain("#missing");
        let test_id = goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE;
        let _ = run_op!(
            super::count(&owner, "locator.count", missing, test_id),
            json!({ "state": "count", "count": 0 })
        )
        .expect("warmup count");
        let resolved_after_warmup = resolved_nodes.len();

        let before = commands.len();
        let _ = run_op!(
            super::wait(
                &driver,
                super::Wait {
                    operation,
                    locator: missing,
                    awaited,
                    window: None,
                    form: Form::Rust,
                    owner: &owner,
                    test_id_attribute: test_id,
                },
                &clock,
            ),
            reply
        )
        .expect("steady-state wait ready");
        let sent = &commands[before..];
        assert!(
            !sent
                .iter()
                .any(|m| m == "DOM.getDocument" || m == "DOM.resolveNode"),
            "steady-state {operation} must not re-sync or re-resolve: {sent:?}"
        );
        assert_eq!(resolved_nodes.len(), resolved_after_warmup);
        assert!(
            sent.len() <= max_commands,
            "steady-state {operation} exceeded <= {max_commands} CDP commands: {sent:?}"
        );

        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
    });
}

/// Covers: story:5-17
///
/// Detaching or replacing a closed author shadow root host between
/// `Seen::Armed` observation and pointer landing must report suppressed on the
/// detached target, re-sync the replacement closed root, preserve strict
/// uniqueness (`target_not_unique`) and deadline (`deadline_exceeded`), and
/// never dispatch pointer input to the replacement context (ADR 0121, `#3286`
/// AC 1).
#[rstest::rstest]
#[case::replaced_missing(false, "deadline_exceeded")]
#[case::replaced_ambiguous(true, "target_not_unique")]
fn closed_shadow_click_detach_or_replace_preserves_uniqueness_deadline_and_no_replacement_dispatch(
    #[case] replacement_ambiguous: bool,
    #[case] expected_code: &'static str,
) {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);
        let request = click_request(
            Duration::from_millis(450),
            &live,
            &owner,
            &page_id,
            &session_id,
        );

        let mut closed_root_id = 100i64;
        let mut replaced = false;
        let mut checks = 0usize;
        let mut mouse_down_coords: Vec<(f64, f64)> = Vec::new();
        let mut disarms = 0usize;
        let mut resolved_roots: Vec<i64> = Vec::new();

        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let reply = match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                replay::answer(&command, json!({ "executionContextId": 1 }))
                            }
                            "Runtime.evaluate" => replay::answer(
                                &command,
                                json!({ "result": { "type": "object", "objectId": "guard-main" } }),
                            ),
                            "DOM.getDocument" => replay::answer(
                                &command,
                                json!({
                                    "root": {
                                        "nodeId": 1,
                                        "backendNodeId": 1,
                                        "nodeType": 9,
                                        "nodeName": "#document",
                                        "localName": "",
                                        "nodeValue": "",
                                        "children": [{
                                            "nodeId": 10,
                                            "backendNodeId": if replaced { 20 } else { 10 },
                                            "nodeType": 1,
                                            "nodeName": "DIV",
                                            "localName": "div",
                                            "nodeValue": "",
                                            "shadowRoots": [{
                                                "nodeId": 11,
                                                "backendNodeId": closed_root_id,
                                                "nodeType": 11,
                                                "nodeName": "#document-fragment",
                                                "localName": "",
                                                "nodeValue": "",
                                                "shadowRootType": "closed",
                                            }]
                                        }]
                                    }
                                }),
                            ),
                            "DOM.resolveNode" => {
                                let bid = command["params"]["backendNodeId"].as_i64().unwrap_or(0);
                                resolved_roots.push(bid);
                                replay::answer(
                                    &command,
                                    json!({ "object": { "type": "object", "objectId": format!("closed-{bid}") } }),
                                )
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"]
                                    .as_str()
                                    .unwrap_or_default();
                                if func.contains("goodfetch.guard.closedRoots") {
                                    replay::answer(&command, json!({ "result": { "type": "undefined" } }))
                                } else if func.contains("this.check(") {
                                    checks += 1;
                                    if checks == 1 {
                                        // First check misses before closed-root sync registers root 100.
                                        replay::answer(&command, json!({
                                            "result": {
                                                "type": "object",
                                                "value": { "state": "waiting", "step": "attached", "observed": "no element matches" }
                                            }
                                        }))
                                    } else if !replaced {
                                        // Recheck after closed-root sync arms on original closed root 100.
                                        replay::answer(&command, json!({
                                            "result": {
                                                "type": "object",
                                                "value": { "state": "armed", "x": 40.0, "y": 20.0, "width": 300.0, "height": 200.0, "forced": false }
                                            }
                                        }))
                                    } else {
                                        let slice = command["params"]["arguments"][0]["value"]["slice"]
                                            .as_u64()
                                            .unwrap_or(50)
                                            .min(100);
                                        clock.sleep(Duration::from_millis(slice)).await;
                                        if replacement_ambiguous {
                                            replay::answer(&command, json!({
                                                "result": {
                                                    "type": "object",
                                                    "value": {
                                                        "state": "waiting",
                                                        "step": "unique",
                                                        "observed": "2 elements match",
                                                        "dom_mutated": true,
                                                        "matches": [
                                                            "<button id=\"light-btn\">Light</button>",
                                                            "<button id=\"replacement-closed-btn\">Replacement</button>"
                                                        ]
                                                    }
                                                }
                                            }))
                                        } else {
                                            replay::answer(&command, json!({
                                                "result": {
                                                    "type": "object",
                                                    "value": {
                                                        "state": "waiting",
                                                        "step": "attached",
                                                        "observed": "original closed target detached",
                                                        "dom_mutated": true
                                                    }
                                                }
                                            }))
                                        }
                                    }
                                } else if func.contains("this.disarm()") {
                                    disarms += 1;
                                    // Original closed host was detached/replaced between arming and landing.
                                    replaced = true;
                                    closed_root_id = 200;
                                    replay::answer(&command, json!({
                                        "result": {
                                            "type": "object",
                                            "value": {
                                                "state": "suppressed",
                                                "observed": "the closed shadow target detached before the pointer landed"
                                            }
                                        }
                                    }))
                                } else {
                                    replay::answer(&command, json!({ "result": { "type": "undefined" } }))
                                }
                            }
                            "Input.dispatchMouseEvent" => {
                                if command["params"]["type"].as_str() == Some("mousePressed") {
                                    let x = command["params"]["x"].as_f64().unwrap_or(0.0);
                                    let y = command["params"]["y"].as_f64().unwrap_or(0.0);
                                    mouse_down_coords.push((x, y));
                                }
                                replay::answer(&command, json!({}))
                            }
                            _ => replay::answer(&command, json!({})),
                        };
                        played.send(&[reply]).await;
                    }
                }
            }
        };

        let err = outcome.expect_err("detached/replaced closed shadow target must not succeed");
        assert_eq!(err.code(), expected_code, "{err:?}");
        assert_eq!(
            disarms, 1,
            "original armed closed-root gesture must disarm exactly once"
        );
        assert_eq!(
            mouse_down_coords,
            vec![(40.0, 20.0)],
            "zero mouse input may dispatch after replacement"
        );
        assert!(
            resolved_roots.contains(&100) && resolved_roots.contains(&200),
            "both original (100) and replacement (200) closed roots must be synced: {resolved_roots:?}"
        );

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// Covers: story:5-17
///
/// Cancelling an in-flight guarded click on a closed shadow root target while
/// `check` is waiting leaves zero CDP pending orphans and lets subsequent
/// closed-shadow operations on the same page succeed cleanly (ADR 0121, `#3286`
/// AC 1).
#[test]
fn closed_shadow_click_cancellation_leaves_no_orphans_and_preserves_page() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);
        let request = click_request(
            Duration::from_secs(5),
            &live,
            &owner,
            &page_id,
            &session_id,
        );

        let mut mouse_events = 0usize;

        // Start click, let closed root 100 register, then cancel while the
        // guard's check call is in flight.
        let cancelled_check_cmd = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            let mut checks = 0usize;
            loop {
                tokio::select! {
                    biased;
                    _ = &mut action => panic!("cancelled click should not complete"),
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let method = command["method"].as_str().unwrap_or_default();
                        match method {
                            "Page.createIsolatedWorld" => {
                                played.send(&[replay::answer(&command, json!({ "executionContextId": 1 }))]).await;
                            }
                            "Runtime.evaluate" => {
                                played.send(&[replay::answer(&command, json!({ "result": { "type": "object", "objectId": "guard-main" } }))]).await;
                            }
                            "DOM.getDocument" => {
                                played.send(&[replay::answer(&command, json!({
                                    "root": {
                                        "nodeId": 1, "backendNodeId": 1, "nodeType": 9, "nodeName": "#document", "localName": "", "nodeValue": "",
                                        "children": [{
                                            "nodeId": 10, "backendNodeId": 10, "nodeType": 1, "nodeName": "DIV", "localName": "div", "nodeValue": "",
                                            "shadowRoots": [{
                                                "nodeId": 11, "backendNodeId": 100, "nodeType": 11, "nodeName": "#document-fragment", "localName": "", "nodeValue": "",
                                                "shadowRootType": "closed",
                                            }]
                                        }]
                                    }
                                }))]).await;
                            }
                            "DOM.resolveNode" => {
                                played.send(&[replay::answer(&command, json!({ "object": { "type": "object", "objectId": "closed-100" } }))]).await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("goodfetch.guard.closedRoots") {
                                    played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                } else if func.contains("this.check(") {
                                    checks += 1;
                                    if checks == 1 {
                                        played.send(&[replay::answer(&command, json!({
                                            "result": { "type": "object", "value": { "state": "waiting", "step": "attached", "observed": "missing before sync" } }
                                        }))]).await;
                                    } else {
                                        break command;
                                    }
                                } else {
                                    played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                }
                            }
                            "Input.dispatchMouseEvent" => {
                                mouse_events += 1;
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };
        // `action` was dropped (cancelled) while `this.check(` was in flight.
        assert_eq!(mouse_events, 0, "cancelled action must dispatch zero mouse events");
        played
            .send(&[replay::answer(
                &cancelled_check_cmd,
                json!({ "result": { "type": "object", "value": { "state": "waiting", "step": "attached", "observed": "late reply" } } }),
            )])
            .await;

        // Subsequent closed-shadow read on the same page succeeds cleanly.
        let counted = {
            let count_fut = super::count(
                &owner,
                "locator.count",
                crate::locator::LocatorRef::plain("#target"),
                goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
            );
            tokio::pin!(count_fut);
            loop {
                tokio::select! {
                    biased;
                    res = &mut count_fut => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let reply = if command["method"].as_str() == Some("Runtime.callFunctionOn") {
                            replay::answer(&command, json!({ "result": { "type": "object", "value": { "state": "count", "count": 1 } } }))
                        } else {
                            replay::answer(&command, json!({}))
                        };
                        played.send(&[reply]).await;
                    }
                }
            }
        }
        .expect("follow-up closed-shadow count succeeds after cancellation");
        assert_eq!(counted, 1);

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

fn closed_root_dom(root_ids: &[i64]) -> Value {
    let children: Vec<Value> = root_ids
        .iter()
        .enumerate()
        .map(|(i, &bid)| {
            let base = 10 + i64::try_from(i).unwrap_or(0) * 2;
            json!({
                "nodeId": base,
                "backendNodeId": base,
                "nodeType": 1,
                "nodeName": "DIV",
                "localName": "div",
                "nodeValue": "",
                "shadowRoots": [{
                    "nodeId": base + 1,
                    "backendNodeId": bid,
                    "nodeType": 11,
                    "nodeName": "#document-fragment",
                    "localName": "",
                    "nodeValue": "",
                    "shadowRootType": "closed",
                }]
            })
        })
        .collect();
    json!({
        "root": {
            "nodeId": 1,
            "backendNodeId": 1,
            "nodeType": 9,
            "nodeName": "#document",
            "localName": "",
            "nodeValue": "",
            "children": children,
        }
    })
}

/// B1 invariant: `CALL_CLEAR_MUTATED` fires immediately before
/// `DOM.getDocument(pierce: true)` on `SyncMode::Cached` resyncs (initial sync
/// and post-invalidation resync), and fires zero times on cache `Hit` or
/// `SyncMode::AfterMiss` resyncs (where `CALL_CHECK` already drained the
/// observer).
#[test]
fn closed_shadow_cached_resync_clears_mutated_before_get_document_only_on_cached_resync() {
    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, _page_id, _session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);

        let mut trace: Vec<&'static str> = Vec::new();
        let mut clear_calls = 0usize;

        macro_rules! run_count {
            ($reply_val:expr) => {{
                let fut = super::count(
                    &owner,
                    "locator.count",
                    crate::locator::LocatorRef::plain("#target"),
                    goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
                );
                tokio::pin!(fut);
                let reply_val: Value = $reply_val;
                let mut replied_once = false;
                loop {
                    tokio::select! {
                        biased;
                        res = &mut fut => break res,
                        () = &mut engine => panic!("engine ended early"),
                        () = &mut connection => panic!("connection ended early"),
                        command = played.command() => {
                            let reply = match command["method"].as_str().unwrap_or_default() {
                                "Page.createIsolatedWorld" => {
                                    replay::answer(&command, json!({ "executionContextId": 1 }))
                                }
                                "Runtime.evaluate" => replay::answer(
                                    &command,
                                    json!({ "result": { "type": "object", "objectId": "guard-1" } }),
                                ),
                                "DOM.getDocument" => {
                                    trace.push("DOM.getDocument");
                                    replay::answer(&command, closed_root_dom(&[100]))
                                }
                                "DOM.resolveNode" => {
                                    let bid = command["params"]["backendNodeId"].as_i64().unwrap_or(0);
                                    replay::answer(
                                        &command,
                                        json!({ "object": { "type": "object", "objectId": format!("closed-{bid}") } }),
                                    )
                                }
                                "Runtime.callFunctionOn" => {
                                    let func = command["params"]["functionDeclaration"]
                                        .as_str()
                                        .unwrap_or_default();
                                    if func == "function(){this.clearMutated()}" {
                                        clear_calls += 1;
                                        trace.push("clearMutated");
                                        replay::answer(&command, json!({ "result": { "type": "undefined" } }))
                                    } else if func.contains("goodfetch.guard.closedRoots") {
                                        trace.push("register");
                                        replay::answer(&command, json!({ "result": { "type": "undefined" } }))
                                    } else if func.contains("this.check(") {
                                        trace.push("check");
                                        let val = if !replied_once {
                                            replied_once = true;
                                            reply_val.clone()
                                        } else {
                                            json!({ "state": "count", "count": 1 })
                                        };
                                        replay::answer(
                                            &command,
                                            json!({ "result": { "type": "object", "value": val } }),
                                        )
                                    } else {
                                        replay::answer(&command, json!({ "result": { "type": "undefined" } }))
                                    }
                                }
                                _ => replay::answer(&command, json!({})),
                            };
                            played.send(&[reply]).await;
                        }
                    }
                }
            }};
        }

        // 1. Cold SyncMode::Cached resync: CALL_CLEAR_MUTATED immediately precedes DOM.getDocument.
        let n = run_count!(json!({ "state": "count", "count": 1 })).expect("cold count");
        assert_eq!(n, 1);
        assert_eq!(
            clear_calls, 1,
            "cold Cached resync must call clearMutated once: {trace:?}"
        );
        let clear_pos = trace
            .iter()
            .position(|&e| e == "clearMutated")
            .expect("clearMutated recorded");
        let doc_pos = trace
            .iter()
            .position(|&e| e == "DOM.getDocument")
            .expect("DOM.getDocument recorded");
        assert_eq!(
            clear_pos + 1,
            doc_pos,
            "clearMutated must fire immediately before DOM.getDocument: {trace:?}"
        );

        // 2. Steady-state SyncMode::Cached Hit: 0 clearMutated, 0 DOM.getDocument.
        trace.clear();
        clear_calls = 0;
        let n = run_count!(json!({ "state": "count", "count": 1 })).expect("hit count");
        assert_eq!(n, 1);
        assert_eq!(clear_calls, 0);
        assert_eq!(trace, vec!["check"]);

        // 3. SyncMode::AfterMiss triggered by dom_mutated: 0 clearMutated.
        trace.clear();
        clear_calls = 0;
        let n = run_count!(json!({ "state": "count", "count": 1, "dom_mutated": true }))
            .expect("after-miss count");
        assert_eq!(n, 1);
        assert_eq!(
            clear_calls, 0,
            "AfterMiss must not call clearMutated: {trace:?}"
        );
        assert_eq!(trace, vec!["check", "DOM.getDocument", "check"]);

        // 4. Dirty SyncMode::Cached resync (e.g. after World::Main script): clearMutated fires before DOM.getDocument.
        CdpPage::of(&driver).invalidate_closed_shadow_roots(None);
        trace.clear();
        clear_calls = 0;
        let n = run_count!(json!({ "state": "count", "count": 1 })).expect("dirty cached count");
        assert_eq!(n, 1);
        assert_eq!(
            clear_calls, 1,
            "dirty Cached resync must call clearMutated once: {trace:?}"
        );
        assert_eq!(
            trace,
            vec!["clearMutated", "DOM.getDocument", "register", "check"]
        );

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// B1 regression: when `pre_sync.probed == true`, either a Window A/B light-DOM
/// mutation (`dom_mutated: true`) or an existing-host `DOM.shadowRootPushed`
/// epoch bump (even with `dom_mutated: false`) between `DOM.getDocument` and
/// `CALL_CHECK` must trigger `SyncMode::AfterMiss` resync, discover the new
/// closed root, surface `target_not_unique`, and dispatch zero clicks.
#[rstest::rstest]
#[case::window_ab_dom_mutated(false)]
#[case::shadow_root_pushed_epoch_bump(true)]
fn closed_shadow_window_ab_mutation_or_epoch_bump_rechecks_and_blocks_click(
    #[case] via_epoch_bump: bool,
) {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);

        // Warm root 100 so closed roots are cached present, then dirty the cache
        // so `act`'s `pre_sync` runs `SyncMode::Cached` resync (`pre_sync.probed == true`).
        {
            let warm = super::count(
                &owner,
                "locator.count",
                crate::locator::LocatorRef::plain("#target"),
                goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
            );
            tokio::pin!(warm);
            loop {
                tokio::select! {
                    biased;
                    res = &mut warm => { res.expect("warmup count"); break; }
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let reply = match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => replay::answer(&command, json!({ "executionContextId": 1 })),
                            "Runtime.evaluate" => replay::answer(&command, json!({ "result": { "type": "object", "objectId": "guard-1" } })),
                            "DOM.getDocument" => replay::answer(&command, closed_root_dom(&[100])),
                            "DOM.resolveNode" => replay::answer(&command, json!({ "object": { "type": "object", "objectId": "closed-100" } })),
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.check(") {
                                    replay::answer(&command, json!({ "result": { "type": "object", "value": { "state": "count", "count": 1 } } }))
                                } else {
                                    replay::answer(&command, json!({ "result": { "type": "undefined" } }))
                                }
                            }
                            _ => replay::answer(&command, json!({})),
                        };
                        played.send(&[reply]).await;
                    }
                }
            }
        }
        CdpPage::of(&driver).invalidate_closed_shadow_roots(None);

        let mut ev_sub = driver.events();
        let request = click_request(
            Duration::from_millis(450),
            &live,
            &owner,
            &page_id,
            &session_id,
        );

        let mut root_200_attached = false;
        let mut get_doc_calls = 0usize;
        let mut check_calls = 0usize;
        let mut clear_before_first_doc = false;
        let mut saw_clear = false;
        let mut resolved_roots: Vec<i64> = Vec::new();
        let mut mouse_events = 0usize;
        let mut pending_check_reply: Option<Value> = None;

        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                let wait_epoch_ev = async {
                    if pending_check_reply.is_some() {
                        ev_sub.next().await
                    } else {
                        std::future::pending().await
                    }
                };
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    Some(_ev) = wait_epoch_ev => {
                        let reply = pending_check_reply.take().expect("pending check reply");
                        played.send(&[reply]).await;
                    }
                    command = played.command() => {
                        let method = command["method"].as_str().unwrap_or_default();
                        match method {
                            "DOM.getDocument" => {
                                get_doc_calls += 1;
                                if get_doc_calls == 1 {
                                    clear_before_first_doc = saw_clear;
                                }
                                let roots: &[i64] = if root_200_attached { &[100, 200] } else { &[100] };
                                played.send(&[replay::answer(&command, closed_root_dom(roots))]).await;
                            }
                            "DOM.resolveNode" => {
                                let bid = command["params"]["backendNodeId"].as_i64().unwrap_or(0);
                                resolved_roots.push(bid);
                                played.send(&[replay::answer(
                                    &command,
                                    json!({ "object": { "type": "object", "objectId": format!("closed-{bid}") } }),
                                )]).await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func == "function(){this.clearMutated()}" {
                                    saw_clear = true;
                                    played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                } else if func.contains("this.check(") {
                                    check_calls += 1;
                                    if check_calls == 1 {
                                        root_200_attached = true;
                                        let check_reply = replay::answer(&command, json!({
                                            "result": {
                                                "type": "object",
                                                "value": {
                                                    "state": "armed",
                                                    "x": 40.0,
                                                    "y": 20.0,
                                                    "width": 300.0,
                                                    "height": 200.0,
                                                    "forced": false,
                                                    "dom_mutated": !via_epoch_bump,
                                                }
                                            }
                                        }));
                                        if via_epoch_bump {
                                            pending_check_reply = Some(check_reply);
                                            played.send(&[json!({
                                                "method": "DOM.shadowRootPushed",
                                                "sessionId": replay::SESSION,
                                                "params": {
                                                    "hostId": 10,
                                                    "root": {
                                                        "nodeId": 12,
                                                        "backendNodeId": 200,
                                                        "nodeType": 11,
                                                        "nodeName": "#document-fragment",
                                                        "localName": "",
                                                        "nodeValue": "",
                                                        "shadowRootType": "closed",
                                                    }
                                                }
                                            })]).await;
                                        } else {
                                            played.send(&[check_reply]).await;
                                        }
                                    } else {
                                        let slice = command["params"]["arguments"][0]["value"]["slice"]
                                            .as_u64()
                                            .unwrap_or(0)
                                            .min(100);
                                        if slice > 0 {
                                            clock.sleep(Duration::from_millis(slice)).await;
                                        }
                                        played.send(&[replay::answer(&command, json!({
                                            "result": {
                                                "type": "object",
                                                "value": {
                                                    "state": "waiting",
                                                    "step": "unique",
                                                    "observed": "2 elements match",
                                                    "matches": [
                                                        "<button id=\"light\">Light</button>",
                                                        "<button id=\"closed-200\">Closed</button>"
                                                    ]
                                                }
                                            }
                                        }))]).await;
                                    }
                                } else {
                                    played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                }
                            }
                            "Input.dispatchMouseEvent" => {
                                mouse_events += 1;
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        drop(ev_sub);
        let err = outcome.expect_err("Window A/B duplicate must raise target_not_unique");
        assert_eq!(err.code(), "target_not_unique", "{err:?}");
        assert!(
            clear_before_first_doc,
            "CALL_CLEAR_MUTATED must precede pre_sync DOM.getDocument"
        );
        assert_eq!(
            mouse_events, 0,
            "zero clicks may dispatch when closed root appeared after pre_sync"
        );
        assert!(
            get_doc_calls >= 2,
            "expected pre_sync + AfterMiss DOM.getDocument, got {get_doc_calls}"
        );
        assert!(
            resolved_roots.contains(&200),
            "AfterMiss resync must discover new closed root 200: {resolved_roots:?}"
        );

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// B1 back-to-back race guard: when the post-`AfterMiss` recheck `CALL_CHECK`
/// also reports `dom_mutated: true` on `Seen::Armed`, the guard must disarm
/// immediately without dispatching input and re-verify on the next iteration.
#[test]
fn closed_shadow_back_to_back_mutation_on_recheck_disarms_and_reverifies() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);

        // Warm root 100, then invalidate so `pre_sync` probes cleanly.
        {
            let warm = super::count(
                &owner,
                "locator.count",
                crate::locator::LocatorRef::plain("#target"),
                goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
            );
            tokio::pin!(warm);
            loop {
                tokio::select! {
                    biased;
                    res = &mut warm => { res.expect("warmup count"); break; }
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let reply = match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => replay::answer(&command, json!({ "executionContextId": 1 })),
                            "Runtime.evaluate" => replay::answer(&command, json!({ "result": { "type": "object", "objectId": "guard-1" } })),
                            "DOM.getDocument" => replay::answer(&command, closed_root_dom(&[100])),
                            "DOM.resolveNode" => replay::answer(&command, json!({ "object": { "type": "object", "objectId": "closed-100" } })),
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.check(") {
                                    replay::answer(&command, json!({ "result": { "type": "object", "value": { "state": "count", "count": 1 } } }))
                                } else {
                                    replay::answer(&command, json!({ "result": { "type": "undefined" } }))
                                }
                            }
                            _ => replay::answer(&command, json!({})),
                        };
                        played.send(&[reply]).await;
                    }
                }
            }
        }
        CdpPage::of(&driver).invalidate_closed_shadow_roots(None);

        let request = click_request(
            Duration::from_secs(2),
            &live,
            &owner,
            &page_id,
            &session_id,
        );

        let mut check_calls = 0usize;
        let mut events: Vec<&'static str> = Vec::new();
        let mut mouse_down_coords: Vec<(f64, f64)> = Vec::new();

        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let reply = match command["method"].as_str().unwrap_or_default() {
                            "DOM.getDocument" => {
                                let roots: &[i64] = if check_calls == 0 { &[100] } else { &[100, 200] };
                                replay::answer(&command, closed_root_dom(roots))
                            }
                            "DOM.resolveNode" => {
                                let bid = command["params"]["backendNodeId"].as_i64().unwrap_or(0);
                                replay::answer(
                                    &command,
                                    json!({ "object": { "type": "object", "objectId": format!("closed-{bid}") } }),
                                )
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.check(") {
                                    check_calls += 1;
                                    events.push("check");
                                    let val = match check_calls {
                                        1 | 2 => json!({
                                            "state": "armed",
                                            "x": 40.0,
                                            "y": 20.0,
                                            "width": 300.0,
                                            "height": 200.0,
                                            "forced": false,
                                            "dom_mutated": true,
                                        }),
                                        _ => json!({
                                            "state": "armed",
                                            "x": 80.0,
                                            "y": 90.0,
                                            "width": 300.0,
                                            "height": 200.0,
                                            "forced": false,
                                            "dom_mutated": false,
                                        }),
                                    };
                                    replay::answer(&command, json!({ "result": { "type": "object", "value": val } }))
                                } else if func.contains("this.disarm()") {
                                    events.push("disarm");
                                    replay::answer(&command, json!({ "result": { "type": "object", "value": { "state": "landed" } } }))
                                } else {
                                    replay::answer(&command, json!({ "result": { "type": "undefined" } }))
                                }
                            }
                            "Input.dispatchMouseEvent" => {
                                if command["params"]["type"].as_str() == Some("mousePressed") {
                                    events.push("mousePressed");
                                    mouse_down_coords.push((
                                        command["params"]["x"].as_f64().unwrap_or(0.0),
                                        command["params"]["y"].as_f64().unwrap_or(0.0),
                                    ));
                                }
                                replay::answer(&command, json!({}))
                            }
                            _ => replay::answer(&command, json!({})),
                        };
                        played.send(&[reply]).await;
                    }
                }
            }
        };

        assert!(
            outcome.is_ok(),
            "re-verified click should succeed: {outcome:?}"
        );
        assert_eq!(
            check_calls, 3,
            "expected initial + mutated recheck + clean re-verify"
        );
        assert_eq!(
            mouse_down_coords,
            vec![(80.0, 90.0)],
            "click must land only at re-verified coordinates, never stale (40, 20)"
        );
        assert_eq!(
            events,
            vec!["check", "check", "disarm", "check", "mousePressed", "disarm"],
            "back-to-back mutation on recheck must disarm before re-verifying and dispatching input"
        );

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// B3: `wait_poll_slice` caps the first unanswered poll to `FIRST_PROBE_SLICE`
/// (250 ms) and reserves `WAIT_SLICE_HEADROOM` (or half of remaining time on
/// sub-400 ms budgets) below every finite deadline while leaving unbounded
/// waits (`None`) at `base_slice`.
#[rstest::rstest]
#[case::unbounded(None, 1_000, 1_000)]
#[case::short_50ms(Some(50), 25, 25)]
#[case::headroom_threshold_400ms(Some(400), 200, 200)]
#[case::one_second_1000ms(Some(1_000), 250, 800)]
#[case::boundary_1015ms(Some(1_015), 250, 815)]
#[case::boundary_1050ms(Some(1_050), 250, 850)]
#[case::just_below_full_slice_1199ms(Some(1_199), 250, 999)]
#[case::full_slice_threshold_1200ms(Some(1_200), 250, 1_000)]
#[case::long_5000ms(Some(5_000), 250, 1_000)]
fn wait_poll_slice_reserves_headroom_across_timeout_boundaries(
    #[case] remaining_ms: Option<u64>,
    #[case] expected_unanswered: u64,
    #[case] expected_answered: u64,
) {
    let remaining = remaining_ms.map(Duration::from_millis);
    let unanswered = super::wait_poll_slice(remaining, SLICE, false);
    let answered = super::wait_poll_slice(remaining, SLICE, true);
    assert_eq!(
        unanswered,
        Duration::from_millis(expected_unanswered),
        "remaining={remaining_ms:?}, answered=false"
    );
    assert_eq!(
        answered,
        Duration::from_millis(expected_answered),
        "remaining={remaining_ms:?}, answered=true"
    );
}

/// B3 regression: at boundary `timeout = 1020 ms`, when `pre_sync` consumes
/// `40 ms` and `check.js` overshoots each `slice` by `20 ms`, both
/// `guard::wait` (main frame) and `frames::wait` (child frame) reserve enough
/// headroom to receive `Step::Unique` before the outer deadline cancels them,
/// returning `target_not_unique` instead of `deadline_exceeded`.
#[rstest::rstest]
#[case::main_frame(false)]
#[case::child_frame(true)]
fn boundary_timeout_wait_for_reports_target_not_unique_not_deadline_exceeded(
    #[case] in_child_frame: bool,
) {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, _session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);

        let timeout = Duration::from_millis(1_020);
        let frame_locator = FrameLocator::new(page_id, Some("#same")).locator(".dup-item");
        let locator = if in_child_frame {
            crate::locator::LocatorRef::of(&frame_locator)
        } else {
            crate::locator::LocatorRef::plain(".dup-item")
        };
        let wait = super::Wait {
            operation: "locator.wait_for",
            locator,
            awaited: super::Awaited::State(goodfetch_protocol::page::waits::ElementState::Visible),
            window: Some(Window {
                limit: SettingLimit {
                    key: "timeout.wait".to_owned(),
                    value: json!(1_020),
                    layer: SettingsLayer::Run,
                    origin: None,
                },
                duration: timeout,
                spent: Duration::ZERO,
                progress: Some(live.run.progress.clone()),
            }),
            form: Form::Catalog,
            owner: &owner,
            test_id_attribute: goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
        };

        let child_dom_with_closed = || {
            let closed_host = json!({
                "nodeId": 4, "backendNodeId": 10, "nodeType": 1,
                "nodeName": "DIV", "localName": "div", "nodeValue": "",
                "shadowRoots": [{
                    "nodeId": 5, "backendNodeId": 100, "nodeType": 11,
                    "nodeName": "#document-fragment", "localName": "", "nodeValue": "",
                    "shadowRootType": "closed",
                }],
            });
            let child_doc = json!({
                "nodeId": 3, "backendNodeId": 3, "nodeType": 9,
                "nodeName": "#document", "localName": "", "nodeValue": "",
                "children": [closed_host],
            });
            json!({
                "root": {
                    "nodeId": 1, "backendNodeId": 1, "nodeType": 9,
                    "nodeName": "#document", "localName": "", "nodeValue": "",
                    "children": [{
                        "nodeId": 2, "backendNodeId": 2, "nodeType": 1,
                        "nodeName": "IFRAME", "localName": "iframe", "nodeValue": "",
                        "frameId": "frame-1",
                        "contentDocument": child_doc,
                    }],
                }
            })
        };

        let mut slices_ms: Vec<u64> = Vec::new();
        let mut pending_reply: Option<(tokio::time::Instant, Value)> = None;

        let outcome = {
            let fut = super::wait(&driver, wait, &clock);
            tokio::pin!(fut);
            loop {
                let reply_due = async {
                    match &pending_reply {
                        Some((at, _)) => clock.sleep_until(*at).await,
                        None => std::future::pending::<()>().await,
                    }
                };
                tokio::select! {
                    biased;
                    res = &mut fut => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    () = reply_due => {
                        let (_, reply) = pending_reply.take().expect("pending reply");
                        played.send(&[reply]).await;
                    }
                    command = played.command() => {
                        match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                let ctx = if command["params"]["frameId"].as_str() == Some("frame-1") {
                                    11
                                } else {
                                    1
                                };
                                played.send(&[replay::answer(&command, json!({ "executionContextId": ctx }))]).await;
                            }
                            "Runtime.evaluate" => {
                                let obj = if command["params"]["contextId"].as_i64() == Some(11) {
                                    "guard-frame-1"
                                } else {
                                    "guard-main"
                                };
                                played.send(&[replay::answer(&command, json!({ "result": { "type": "object", "objectId": obj } }))]).await;
                            }
                            "DOM.describeNode" => {
                                played.send(&[replay::answer(&command, frame_owner_node("frame-1"))]).await;
                            }
                            "DOM.getDocument" => {
                                let payload = if in_child_frame {
                                    child_dom_with_closed()
                                } else {
                                    closed_root_dom(&[100])
                                };
                                assert!(pending_reply.is_none(), "expected sequential CDP calls");
                                pending_reply = Some((
                                    clock.now() + Duration::from_millis(40),
                                    replay::answer(&command, payload),
                                ));
                            }
                            "DOM.resolveNode" => {
                                let bid = command["params"]["backendNodeId"].as_i64().unwrap_or(0);
                                played.send(&[replay::answer(
                                    &command,
                                    json!({ "object": { "type": "object", "objectId": format!("closed-{bid}") } }),
                                )]).await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.resolve(") {
                                    played.send(&[replay::answer(&command, json!({
                                        "result": { "type": "object", "subtype": "node", "objectId": "owner-frame-1" }
                                    }))]).await;
                                } else if func.contains("this.check(") {
                                    let slice = command["params"]["arguments"][0]["value"]["slice"]
                                        .as_u64()
                                        .expect("wait check carries slice");
                                    slices_ms.push(slice);
                                    assert!(pending_reply.is_none(), "expected sequential CDP calls");
                                    pending_reply = Some((
                                        clock.now() + Duration::from_millis(slice + 20),
                                        replay::answer(&command, json!({
                                            "result": {
                                                "type": "object",
                                                "value": {
                                                    "state": "waiting",
                                                    "step": "unique",
                                                    "observed": "2 elements match",
                                                    "matches": [
                                                        "<button class=\"dup-item\">Light</button>",
                                                        "<button class=\"dup-item\">Closed</button>"
                                                    ]
                                                }
                                            }
                                        })),
                                    ));
                                } else {
                                    played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                }
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        let err = outcome.expect_err("persistent duplicate must fail with target_not_unique");
        assert_eq!(
            err.code(),
            "target_not_unique",
            "expected target_not_unique, never deadline_exceeded (slices={slices_ms:?}): {err:?}"
        );
        assert_eq!(
            slices_ms.first().copied(),
            Some(250),
            "first unanswered wait poll must cap at FIRST_PROBE_SLICE (250 ms): {slices_ms:?}"
        );

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// Warms `ClosedShadowCache` via `guard::count` with the given closed-root
/// backend IDs so subsequent tests start with a populated cache.
async fn warm_closed_roots_cache(
    _driver: &crate::cdp::driver::PageDriver,
    owner: &PageOwner,
    played: &mut replay::Played,
    engine: &mut Served,
    connection: &mut (impl std::future::Future<Output = ()> + Unpin),
    roots: &[i64],
) {
    let warm = super::count(
        owner,
        "locator.count",
        crate::locator::LocatorRef::plain(".w-dup"),
        goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
    );
    tokio::pin!(warm);
    loop {
        tokio::select! {
            biased;
            res = &mut warm => {
                res.expect("warmup count");
                break;
            }
            () = &mut *engine => panic!("engine ended early"),
            () = &mut *connection => panic!("connection ended early"),
            command = played.command() => {
                let reply = match command["method"].as_str().unwrap_or_default() {
                    "Page.createIsolatedWorld" => {
                        replay::answer(&command, json!({ "executionContextId": 1 }))
                    }
                    "Runtime.evaluate" => replay::answer(
                        &command,
                        json!({ "result": { "type": "object", "objectId": "guard-1" } }),
                    ),
                    "DOM.getDocument" => replay::answer(&command, closed_root_dom(roots)),
                    "DOM.resolveNode" => {
                        let bid = command["params"]["backendNodeId"].as_i64().unwrap_or(0);
                        replay::answer(
                            &command,
                            json!({ "object": { "type": "object", "objectId": format!("closed-{bid}") } }),
                        )
                    }
                    "Runtime.callFunctionOn" => {
                        let func = command["params"]["functionDeclaration"]
                            .as_str()
                            .unwrap_or_default();
                        if func.contains("this.check(") {
                            replay::answer(
                                &command,
                                json!({ "result": { "type": "object", "value": { "state": "count", "count": 1 } } }),
                            )
                        } else {
                            replay::answer(&command, json!({ "result": { "type": "undefined" } }))
                        }
                    }
                    _ => replay::answer(&command, json!({})),
                };
                played.send(&[reply]).await;
            }
        }
    }
}

/// R3 B1 regression: when `guard::wait` Poll 1 returns `Seen::Waiting { step: Visible }`
/// with `dom_mutated: true` (after a detached closed shadow duplicate was appended
/// to `document.body`) and Poll 2 sees the light element unhide with `dom_mutated: false`,
/// `guard::wait` must note the mutation, resync closed roots on Poll 1, discover the
/// new closed root, and raise `target_not_unique` instead of returning false `Ok`.
#[rstest::rstest]
#[case::with_seed_closed(true)]
#[case::no_seed_closed(false)]
fn wait_for_visible_mutated_during_waiting_resyncs_closed_shadow_and_raises_target_not_unique(
    #[case] with_seed_closed: bool,
) {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, _page_id, _session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);

        let initial_roots: &[i64] = if with_seed_closed { &[100] } else { &[] };
        warm_closed_roots_cache(
            &driver,
            &owner,
            &mut played,
            &mut engine,
            &mut connection,
            initial_roots,
        )
        .await;

        let timeout = Duration::from_millis(1_500);
        let wait = super::Wait {
            operation: "locator.wait_for",
            locator: crate::locator::LocatorRef::plain(".w-dup"),
            awaited: super::Awaited::State(goodfetch_protocol::page::waits::ElementState::Visible),
            window: Some(Window {
                limit: SettingLimit {
                    key: "timeout.wait".to_owned(),
                    value: json!(1_500),
                    layer: SettingsLayer::Run,
                    origin: None,
                },
                duration: timeout,
                spent: Duration::ZERO,
                progress: Some(live.run.progress.clone()),
            }),
            form: Form::Catalog,
            owner: &owner,
            test_id_attribute: goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
        };

        let mut root_200_appended = false;
        let mut root_200_registered = false;
        let mut check_calls = 0usize;
        let mut get_doc_calls = 0usize;

        let outcome = {
            let fut = super::wait(&driver, wait, &clock);
            tokio::pin!(fut);
            loop {
                tokio::select! {
                    biased;
                    res = &mut fut => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let reply = match command["method"].as_str().unwrap_or_default() {
                            "DOM.getDocument" => {
                                get_doc_calls += 1;
                                let roots: Vec<i64> = match (with_seed_closed, root_200_appended) {
                                    (true, true) => vec![100, 200],
                                    (true, false) => vec![100],
                                    (false, true) => vec![200],
                                    (false, false) => vec![],
                                };
                                replay::answer(&command, closed_root_dom(&roots))
                            }
                            "DOM.resolveNode" => {
                                let bid = command["params"]["backendNodeId"].as_i64().unwrap_or(0);
                                if bid == 200 {
                                    root_200_registered = true;
                                }
                                replay::answer(
                                    &command,
                                    json!({ "object": { "type": "object", "objectId": format!("closed-{bid}") } }),
                                )
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"]
                                    .as_str()
                                    .unwrap_or_default();
                                if func.contains("this.check(") {
                                    check_calls += 1;
                                    let slice = command["params"]["arguments"][0]["value"]["slice"]
                                        .as_u64()
                                        .unwrap_or(0);
                                    clock.sleep(Duration::from_millis(slice.max(1))).await;
                                    let val = if check_calls == 1 {
                                        // Poll 1: light button hidden, detached closed root 200 appended during slice.
                                        root_200_appended = true;
                                        json!({
                                            "state": "waiting",
                                            "step": "visible",
                                            "observed": "<button id=\"w-light\">Light</button> is not visible",
                                            "dom_mutated": true,
                                        })
                                    } else if root_200_registered {
                                        json!({
                                            "state": "waiting",
                                            "step": "unique",
                                            "observed": "2 elements match",
                                            "matches": [
                                                "<button id=\"w-light\">Light</button>",
                                                "<button class=\"w-dup\">Closed Visible</button>"
                                            ],
                                            "dom_mutated": false,
                                        })
                                    } else {
                                        // Poll 2+ if root 200 was missed: light button unhides via CSS -> false Ready!
                                        json!({
                                            "state": "ready",
                                            "dom_mutated": false,
                                        })
                                    };
                                    replay::answer(&command, json!({ "result": { "type": "object", "value": val } }))
                                } else {
                                    replay::answer(&command, json!({ "result": { "type": "undefined" } }))
                                }
                            }
                            _ => replay::answer(&command, json!({})),
                        };
                        played.send(&[reply]).await;
                    }
                }
            }
        };

        let err = outcome.expect_err("appended closed duplicate must fail with target_not_unique");
        assert_eq!(err.code(), "target_not_unique", "{err:?}");
        assert!(
            root_200_registered,
            "AfterMiss resync must discover and register closed root 200 (get_doc_calls={get_doc_calls})"
        );

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

fn child_frame_closed_root_dom(frame_id: &str, root_ids: &[i64]) -> Value {
    let children: Vec<Value> = root_ids
        .iter()
        .enumerate()
        .map(|(i, &bid)| {
            let base = 10 + i64::try_from(i).unwrap_or(0) * 2;
            json!({
                "nodeId": base,
                "backendNodeId": base,
                "nodeType": 1,
                "nodeName": "DIV",
                "localName": "div",
                "nodeValue": "",
                "shadowRoots": [{
                    "nodeId": base + 1,
                    "backendNodeId": bid,
                    "nodeType": 11,
                    "nodeName": "#document-fragment",
                    "localName": "",
                    "nodeValue": "",
                    "shadowRootType": "closed",
                }],
            })
        })
        .collect();
    json!({
        "root": {
            "nodeId": 1,
            "backendNodeId": 1,
            "nodeType": 9,
            "nodeName": "#document",
            "localName": "",
            "nodeValue": "",
            "children": [{
                "nodeId": 2,
                "backendNodeId": 2,
                "nodeType": 1,
                "nodeName": "IFRAME",
                "localName": "iframe",
                "nodeValue": "",
                "frameId": frame_id,
                "contentDocument": {
                    "nodeId": 3,
                    "backendNodeId": 3,
                    "nodeType": 9,
                    "nodeName": "#document",
                    "localName": "",
                    "nodeValue": "",
                    "children": children,
                },
            }],
        }
    })
}

/// Drains best-effort `this.disarm()` calls queued on `Drop` until
/// `expected_bundle` has been disarmed at least `min_count` times.
async fn drain_disarms(
    played: &mut replay::Played,
    engine: &mut Served,
    connection: &mut (impl std::future::Future<Output = ()> + Unpin),
    disarm_targets: &mut Vec<String>,
    expected_bundle: &str,
    min_count: usize,
) {
    let seen_count = |targets: &[String]| targets.iter().filter(|o| *o == expected_bundle).count();
    if seen_count(disarm_targets) >= min_count {
        return;
    }
    let _ = tokio::time::timeout(Duration::from_millis(250), async {
        loop {
            tokio::select! {
                biased;
                () = &mut *engine => panic!("engine ended early"),
                () = &mut *connection => panic!("connection ended early"),
                command = played.command() => {
                    if command["method"].as_str() == Some("Runtime.callFunctionOn")
                        && command["params"]["functionDeclaration"]
                            .as_str()
                            .is_some_and(|f| f.contains("this.disarm()"))
                        && let Some(obj) = command["params"]["objectId"].as_str()
                    {
                        disarm_targets.push(obj.to_owned());
                        if seen_count(disarm_targets) >= min_count {
                            break;
                        }
                    }
                }
            }
        }
    })
    .await;
}

#[derive(Clone, Copy)]
enum RecheckPath {
    MainClick,
    MainClickEmptyWarm,
    DragSource,
    DragTarget,
    ChildFrameClick,
}

#[derive(Clone, Copy, Debug)]
enum RecheckFailure {
    TimeoutOnSync,
    TimeoutOnRecheck,
    ZeroRemaining,
    WorldGone,
    NoValue,
    ScriptFailed,
    GetDocumentError,
    ResolveNodeError,
    RegisterRootsError,
}

/// R3 B3 + R4 N2 regression: when an initial `CALL_CHECK` returns
/// `Seen::Armed { forced: false }` with `dom_mutated: true` and the subsequent
/// `mutated_recheck` fails via timeout, zero remaining budget, `WorldGone`,
/// `Ok(None)`, script error, `DOM.getDocument` error, partial `DOM.resolveNode`
/// error, or `REGISTER_CLOSED_ROOTS` error, EVERY action path (`guard::attempt`,
/// `guard::drag` source & target, and `frames::check_action`) must fail closed
/// (zero input dispatched at stale armed coordinates `(40, 20)`) and send
/// best-effort `this.disarm()` so capture listeners never leak.
#[rstest::rstest]
#[case::main_timeout_sync(RecheckPath::MainClick, RecheckFailure::TimeoutOnSync)]
#[case::main_timeout_recheck(RecheckPath::MainClick, RecheckFailure::TimeoutOnRecheck)]
#[case::main_zero_remaining(RecheckPath::MainClick, RecheckFailure::ZeroRemaining)]
#[case::main_world_gone(RecheckPath::MainClick, RecheckFailure::WorldGone)]
#[case::main_no_value(RecheckPath::MainClick, RecheckFailure::NoValue)]
#[case::main_script_failed(RecheckPath::MainClick, RecheckFailure::ScriptFailed)]
#[case::main_get_document_error(RecheckPath::MainClick, RecheckFailure::GetDocumentError)]
#[case::main_resolve_node_error(RecheckPath::MainClick, RecheckFailure::ResolveNodeError)]
#[case::main_register_roots_error(RecheckPath::MainClick, RecheckFailure::RegisterRootsError)]
#[case::main_empty_warm_get_document_error(
    RecheckPath::MainClickEmptyWarm,
    RecheckFailure::GetDocumentError
)]
#[case::main_empty_warm_resolve_node_error(
    RecheckPath::MainClickEmptyWarm,
    RecheckFailure::ResolveNodeError
)]
#[case::main_empty_warm_register_roots_error(
    RecheckPath::MainClickEmptyWarm,
    RecheckFailure::RegisterRootsError
)]
#[case::drag_source_timeout_sync(RecheckPath::DragSource, RecheckFailure::TimeoutOnSync)]
#[case::drag_source_timeout_recheck(RecheckPath::DragSource, RecheckFailure::TimeoutOnRecheck)]
#[case::drag_source_zero_remaining(RecheckPath::DragSource, RecheckFailure::ZeroRemaining)]
#[case::drag_source_world_gone(RecheckPath::DragSource, RecheckFailure::WorldGone)]
#[case::drag_source_no_value(RecheckPath::DragSource, RecheckFailure::NoValue)]
#[case::drag_source_script_failed(RecheckPath::DragSource, RecheckFailure::ScriptFailed)]
#[case::drag_source_get_document_error(RecheckPath::DragSource, RecheckFailure::GetDocumentError)]
#[case::drag_source_resolve_node_error(RecheckPath::DragSource, RecheckFailure::ResolveNodeError)]
#[case::drag_source_register_roots_error(
    RecheckPath::DragSource,
    RecheckFailure::RegisterRootsError
)]
#[case::drag_target_timeout_sync(RecheckPath::DragTarget, RecheckFailure::TimeoutOnSync)]
#[case::drag_target_timeout_recheck(RecheckPath::DragTarget, RecheckFailure::TimeoutOnRecheck)]
#[case::drag_target_zero_remaining(RecheckPath::DragTarget, RecheckFailure::ZeroRemaining)]
#[case::drag_target_world_gone(RecheckPath::DragTarget, RecheckFailure::WorldGone)]
#[case::drag_target_no_value(RecheckPath::DragTarget, RecheckFailure::NoValue)]
#[case::drag_target_script_failed(RecheckPath::DragTarget, RecheckFailure::ScriptFailed)]
#[case::drag_target_get_document_error(RecheckPath::DragTarget, RecheckFailure::GetDocumentError)]
#[case::drag_target_resolve_node_error(RecheckPath::DragTarget, RecheckFailure::ResolveNodeError)]
#[case::drag_target_register_roots_error(
    RecheckPath::DragTarget,
    RecheckFailure::RegisterRootsError
)]
#[case::frame_timeout_sync(RecheckPath::ChildFrameClick, RecheckFailure::TimeoutOnSync)]
#[case::frame_timeout_recheck(RecheckPath::ChildFrameClick, RecheckFailure::TimeoutOnRecheck)]
#[case::frame_zero_remaining(RecheckPath::ChildFrameClick, RecheckFailure::ZeroRemaining)]
#[case::frame_world_gone(RecheckPath::ChildFrameClick, RecheckFailure::WorldGone)]
#[case::frame_no_value(RecheckPath::ChildFrameClick, RecheckFailure::NoValue)]
#[case::frame_script_failed(RecheckPath::ChildFrameClick, RecheckFailure::ScriptFailed)]
#[case::frame_get_document_error(RecheckPath::ChildFrameClick, RecheckFailure::GetDocumentError)]
#[case::frame_resolve_node_error(RecheckPath::ChildFrameClick, RecheckFailure::ResolveNodeError)]
#[case::frame_register_roots_error(
    RecheckPath::ChildFrameClick,
    RecheckFailure::RegisterRootsError
)]
fn mutated_recheck_failure_fails_closed_and_disarms_armed_listeners(
    #[case] path: RecheckPath,
    #[case] failure: RecheckFailure,
) {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);

        if !matches!(path, RecheckPath::ChildFrameClick) {
            let warm_roots: &[i64] = if matches!(path, RecheckPath::MainClickEmptyWarm) {
                &[]
            } else {
                &[100]
            };
            warm_closed_roots_cache(
                &driver,
                &owner,
                &mut played,
                &mut engine,
                &mut connection,
                warm_roots,
            )
            .await;
        }

        let start_time = clock.now();
        let timeout = Duration::from_millis(500);
        let frame_locator = FrameLocator::new(page_id.clone(), Some("#same")).locator("#target");
        let mut request = click_request(timeout, &live, &owner, &page_id, &session_id);
        match path {
            RecheckPath::MainClick | RecheckPath::MainClickEmptyWarm => {}
            RecheckPath::DragSource | RecheckPath::DragTarget => {
                request.operation = "locator.drag_to";
                request.action = Action::DragTo(Locator {
                    page_id: page_id.clone(),
                    selector: "#drop".to_owned(),
                    by: None,
                    steps: Vec::new(),
                    frames: Vec::new(),
                });
            }
            RecheckPath::ChildFrameClick => {
                request.locator = crate::locator::LocatorRef::of(&frame_locator);
            }
        }

        let is_sync_error = matches!(
            failure,
            RecheckFailure::GetDocumentError
                | RecheckFailure::ResolveNodeError
                | RecheckFailure::RegisterRootsError
        );
        let mut target_check_calls = 0usize;
        let mut get_doc_calls = 0usize;
        let mut recheck_doc_held = false;
        let mut sync_err_injected = false;
        let mut root_200_resolved = false;
        let mut root_200_registered = false;
        let mut released_object_groups: Vec<String> = Vec::new();
        let mut disarm_targets: Vec<String> = Vec::new();
        let mut mouse_events: Vec<(String, f64, f64)> = Vec::new();

        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                let ctx = if command["params"]["frameId"].as_str() == Some("frame-1") {
                                    11
                                } else {
                                    1
                                };
                                played.send(&[replay::answer(&command, json!({ "executionContextId": ctx }))]).await;
                            }
                            "Runtime.evaluate" => {
                                let obj = if command["params"]["contextId"].as_i64() == Some(11) {
                                    "guard-frame-1"
                                } else {
                                    "guard-1"
                                };
                                played.send(&[replay::answer(&command, json!({ "result": { "type": "object", "objectId": obj } }))]).await;
                            }
                            "DOM.describeNode" => {
                                played.send(&[replay::answer(&command, frame_owner_node("frame-1"))]).await;
                            }
                            "DOM.getBoxModel" => {
                                played.send(&[replay::answer(&command, json!({
                                    "model": { "content": [0.0, 0.0, 300.0, 0.0, 300.0, 200.0, 0.0, 200.0] }
                                }))]).await;
                            }
                            "Page.getLayoutMetrics" => {
                                played.send(&[replay::answer(&command, json!({
                                    "cssVisualViewport": { "clientWidth": 1280.0, "clientHeight": 720.0 }
                                }))]).await;
                            }
                            "DOM.getDocument" => {
                                get_doc_calls += 1;
                                if target_check_calls >= 1 && matches!(failure, RecheckFailure::TimeoutOnSync) {
                                    recheck_doc_held = true;
                                    clock.sleep(timeout + Duration::from_millis(50)).await;
                                    continue;
                                }
                                if target_check_calls == 1
                                    && !sync_err_injected
                                    && matches!(failure, RecheckFailure::GetDocumentError)
                                {
                                    sync_err_injected = true;
                                    played.send(&[json!({
                                        "id": command["id"],
                                        "sessionId": replay::SESSION,
                                        "error": { "code": -32000, "message": "DOM.getDocument failed" }
                                    })]).await;
                                    continue;
                                }
                                let roots: &[i64] = if target_check_calls >= 1 {
                                    match failure {
                                        RecheckFailure::ResolveNodeError => &[100, 200, 201],
                                        RecheckFailure::RegisterRootsError
                                        | RecheckFailure::GetDocumentError => &[100, 200],
                                        _ => &[100],
                                    }
                                } else {
                                    &[100]
                                };
                                let payload = if matches!(path, RecheckPath::ChildFrameClick) {
                                    child_frame_closed_root_dom("frame-1", roots)
                                } else {
                                    closed_root_dom(roots)
                                };
                                played.send(&[replay::answer(&command, payload)]).await;
                            }
                            "DOM.resolveNode" => {
                                let bid = command["params"]["backendNodeId"].as_i64().unwrap_or(0);
                                if target_check_calls == 1
                                    && !sync_err_injected
                                    && matches!(failure, RecheckFailure::ResolveNodeError)
                                    && bid == 201
                                {
                                    sync_err_injected = true;
                                    played.send(&[json!({
                                        "id": command["id"],
                                        "sessionId": replay::SESSION,
                                        "error": { "code": -32000, "message": "Could not find node" }
                                    })]).await;
                                    continue;
                                }
                                if bid == 200 && (sync_err_injected || !matches!(failure, RecheckFailure::ResolveNodeError)) {
                                    root_200_resolved = true;
                                }
                                played.send(&[replay::answer(
                                    &command,
                                    json!({ "object": { "type": "object", "objectId": format!("closed-{bid}") } }),
                                )]).await;
                            }
                            "Runtime.releaseObjectGroup" => {
                                if let Some(group) = command["params"]["objectGroup"].as_str() {
                                    released_object_groups.push(group.to_owned());
                                }
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.resolve(") {
                                    played.send(&[replay::answer(&command, json!({
                                        "result": { "type": "object", "subtype": "node", "objectId": "owner-frame-1" }
                                    }))]).await;
                                } else if func.contains("this.disarm()") {
                                    if let Some(obj) = command["params"]["objectId"].as_str() {
                                        disarm_targets.push(obj.to_owned());
                                    }
                                    played.send(&[replay::answer(&command, json!({
                                        "result": { "type": "object", "value": { "state": "landed" } }
                                    }))]).await;
                                } else if func.contains("goodfetch.guard.closedRoots") {
                                    if target_check_calls == 1
                                        && !sync_err_injected
                                        && matches!(failure, RecheckFailure::RegisterRootsError)
                                    {
                                        sync_err_injected = true;
                                        root_200_resolved = false;
                                        played.send(&[replay::answer(&command, json!({
                                            "result": { "type": "object", "subtype": "error" },
                                            "exceptionDetails": {
                                                "exceptionId": 1,
                                                "text": "Uncaught TypeError: register closed roots failed",
                                                "lineNumber": 0,
                                                "columnNumber": 0,
                                            }
                                        }))]).await;
                                    } else {
                                        if root_200_resolved {
                                            root_200_registered = true;
                                        }
                                        played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                    }
                                } else if func.contains("this.check(") {
                                    let action_kind = command["params"]["arguments"][0]["value"]["action"].as_str();
                                    if matches!(path, RecheckPath::DragTarget) && action_kind == Some("drag_source") {
                                        played.send(&[replay::answer(&command, json!({
                                            "result": {
                                                "type": "object",
                                                "value": {
                                                    "state": "armed",
                                                    "x": 10.0,
                                                    "y": 10.0,
                                                    "width": 300.0,
                                                    "height": 200.0,
                                                    "forced": false,
                                                    "dom_mutated": false,
                                                }
                                            }
                                        }))]).await;
                                        continue;
                                    }
                                    target_check_calls += 1;
                                    if target_check_calls == 1 {
                                        if matches!(failure, RecheckFailure::ZeroRemaining) {
                                            clock.sleep(timeout).await;
                                        }
                                        played.send(&[replay::answer(&command, json!({
                                            "result": {
                                                "type": "object",
                                                "value": {
                                                    "state": "armed",
                                                    "x": 40.0,
                                                    "y": 20.0,
                                                    "width": 300.0,
                                                    "height": 200.0,
                                                    "forced": false,
                                                    "dom_mutated": true,
                                                }
                                            }
                                        }))]).await;
                                    } else if target_check_calls == 2 && !is_sync_error {
                                        match failure {
                                            RecheckFailure::TimeoutOnRecheck => {
                                                clock.sleep(timeout + Duration::from_millis(50)).await;
                                            }
                                            RecheckFailure::WorldGone => {
                                                played.send(&[json!({
                                                    "id": command["id"],
                                                    "sessionId": replay::SESSION,
                                                    "error": { "code": -32000, "message": "Cannot find context with specified id" }
                                                })]).await;
                                            }
                                            RecheckFailure::NoValue => {
                                                played.send(&[replay::answer(&command, json!({
                                                    "result": { "type": "undefined" }
                                                }))]).await;
                                            }
                                            RecheckFailure::ScriptFailed => {
                                                played.send(&[replay::answer(&command, json!({
                                                    "result": { "type": "object", "subtype": "error" },
                                                    "exceptionDetails": {
                                                        "exceptionId": 1,
                                                        "text": "Uncaught Error: recheck boom",
                                                        "lineNumber": 0,
                                                        "columnNumber": 0,
                                                    }
                                                }))]).await;
                                            }
                                            RecheckFailure::TimeoutOnSync
                                            | RecheckFailure::ZeroRemaining
                                            | RecheckFailure::GetDocumentError
                                            | RecheckFailure::ResolveNodeError
                                            | RecheckFailure::RegisterRootsError => {
                                                panic!("unexpected 2nd check call for {failure:?}");
                                            }
                                        }
                                    } else if is_sync_error && !root_200_registered {
                                        // Stale cache hit without registering root 200 -> returns Armed
                                        // with dom_mutated: false so any fail-open bug dispatches a click!
                                        played.send(&[replay::answer(&command, json!({
                                            "result": {
                                                "type": "object",
                                                "value": {
                                                    "state": "armed",
                                                    "x": 40.0,
                                                    "y": 20.0,
                                                    "width": 300.0,
                                                    "height": 200.0,
                                                    "forced": false,
                                                    "dom_mutated": false,
                                                }
                                            }
                                        }))]).await;
                                    } else {
                                        // Retry after WorldGone or re-registered root 200:
                                        // return Waiting(Unique) so the action fails with target_not_unique.
                                        clock.sleep(Duration::from_millis(200)).await;
                                        played.send(&[replay::answer(&command, json!({
                                            "result": {
                                                "type": "object",
                                                "value": {
                                                    "state": "waiting",
                                                    "step": "unique",
                                                    "observed": "2 elements match",
                                                    "matches": ["<button>A</button>", "<button>B</button>"],
                                                    "dom_mutated": false,
                                                }
                                            }
                                        }))]).await;
                                    }
                                } else {
                                    played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                }
                            }
                            "Input.dispatchMouseEvent" => {
                                mouse_events.push((
                                    command["params"]["type"].as_str().unwrap_or_default().to_owned(),
                                    command["params"]["x"].as_f64().unwrap_or(-1.0),
                                    command["params"]["y"].as_f64().unwrap_or(-1.0),
                                ));
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        let expected_bundle = if matches!(path, RecheckPath::ChildFrameClick) {
            "guard-frame-1"
        } else {
            "guard-1"
        };
        let expected_disarms = if matches!(path, RecheckPath::DragTarget) {
            2
        } else {
            1
        };
        drain_disarms(
            &mut played,
            &mut engine,
            &mut connection,
            &mut disarm_targets,
            expected_bundle,
            expected_disarms,
        )
        .await;

        let err = outcome.expect_err("mutated_recheck failure must never succeed with stale Armed");
        match failure {
            RecheckFailure::TimeoutOnSync
            | RecheckFailure::TimeoutOnRecheck
            | RecheckFailure::ZeroRemaining => {
                assert_eq!(err.code(), "deadline_exceeded", "{err:?}");
                if matches!(path, RecheckPath::DragTarget) {
                    assert!(!err.retryable(), "DragTarget deadline must be non-retryable: {err:?}");
                    assert!(
                        err.details().and_then(|d| d.get("observed")).is_some(),
                        "DragTarget deadline must report observed: {err:?}"
                    );
                }
            }
            RecheckFailure::WorldGone
            | RecheckFailure::GetDocumentError
            | RecheckFailure::ResolveNodeError
            | RecheckFailure::RegisterRootsError => {
                assert_eq!(err.code(), "target_not_unique", "{err:?}");
            }
            RecheckFailure::NoValue => {
                assert_eq!(err.code(), "internal_error", "{err:?}");
                assert!(err.message().contains("no value"), "{err:?}");
            }
            RecheckFailure::ScriptFailed => {
                assert_eq!(err.code(), "internal_error", "{err:?}");
                assert!(err.message().contains("recheck boom"), "{err:?}");
            }
        }
        assert!(
            target_check_calls >= 1,
            "initial Armed check must run before recheck failure (target_check_calls={target_check_calls})"
        );
        if matches!(failure, RecheckFailure::TimeoutOnSync) {
            assert!(
                recheck_doc_held,
                "TimeoutOnSync must hold the post-Armed recheck DOM.getDocument"
            );
        }
        if is_sync_error {
            assert!(
                sync_err_injected,
                "expected sync error {failure:?} to be injected during recheck"
            );
            assert!(
                root_200_registered,
                "retry after failed AfterMiss sync must re-run DOM.getDocument and register root 200 (get_doc_calls={get_doc_calls})"
            );
            assert!(
                get_doc_calls >= 2,
                "DOM.getDocument must re-run on retry after AfterMiss failure (get_doc_calls={get_doc_calls})"
            );
            assert!(
                clock.now().saturating_duration_since(start_time) >= super::RECHECK,
                "retry after sync failure must sleep at least RECHECK before retrying"
            );
        }
        if matches!(failure, RecheckFailure::ResolveNodeError) {
            assert!(
                !released_object_groups.is_empty(),
                "partial DOM.resolveNode error must release its objectGroup"
            );
        }
        if matches!(path, RecheckPath::DragTarget) {
            assert!(
                mouse_events
                    .iter()
                    .all(|(_, x, y)| (*x - 10.0).abs() < 1e-6 && (*y - 10.0).abs() < 1e-6),
                "DragTarget failure must never dispatch pointer events at stale (40, 20): {mouse_events:?}"
            );
            assert!(
                mouse_events.iter().any(|(ty, _, _)| ty == "mouseReleased"),
                "DragTarget failure must release the held pointer at source: {mouse_events:?}"
            );
        } else {
            assert!(
                mouse_events.is_empty(),
                "zero mouse input may dispatch on stale Armed: {mouse_events:?}"
            );
        }
        let actual_disarms = disarm_targets
            .iter()
            .filter(|obj| *obj == expected_bundle)
            .count();
        assert!(
            actual_disarms >= expected_disarms,
            "expected >= {expected_disarms} disarms on {expected_bundle}, got {disarm_targets:?}"
        );

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

#[derive(Clone, Copy, Debug)]
enum PreSyncFailure {
    GetDocument,
    ResolveNode,
    RegisterRoots,
}

/// R4 B1 regression: when `pre_sync` drains `this.clearMutated()` and then fails
/// on `DOM.getDocument`, partial `DOM.resolveNode`, or `REGISTER_CLOSED_ROOTS`,
/// it returns `probed: false, failed: true` and re-marks the session dirty so
/// `mutated_since_sync` still triggers `mutated_recheck` even though the
/// subsequent `CALL_CHECK` observes `dom_mutated: false`, discovering closed
/// root 200 and raising `target_not_unique` with zero clicks dispatched.
#[rstest::rstest]
#[case::get_document_error(PreSyncFailure::GetDocument)]
#[case::resolve_node_error(PreSyncFailure::ResolveNode)]
#[case::register_roots_error(PreSyncFailure::RegisterRoots)]
fn pre_sync_failed_after_clear_mutated_forces_recheck_and_discovers_closed_root(
    #[case] failure: PreSyncFailure,
) {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);

        warm_closed_roots_cache(
            &driver,
            &owner,
            &mut played,
            &mut engine,
            &mut connection,
            &[],
        )
        .await;
        // Simulate a main-world script dirtying the session so pre_sync runs Cached resync.
        driver.invalidate_closed_shadow(None);

        let timeout = Duration::from_millis(500);
        let request = click_request(timeout, &live, &owner, &page_id, &session_id);

        let mut saw_clear_mutated = false;
        let mut pre_sync_err_injected = false;
        let mut dirty_after_pre_sync_failure = false;
        let mut root_200_registered = false;
        let mut released_object_groups = 0usize;
        let mut check_calls = 0usize;
        let mut mouse_events = 0usize;

        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        match command["method"].as_str().unwrap_or_default() {
                            "DOM.getDocument" => {
                                if !pre_sync_err_injected
                                    && matches!(failure, PreSyncFailure::GetDocument)
                                {
                                    pre_sync_err_injected = true;
                                    played.send(&[json!({
                                        "id": command["id"],
                                        "sessionId": replay::SESSION,
                                        "error": { "code": -32000, "message": "pre_sync getDocument failed" }
                                    })]).await;
                                    continue;
                                }
                                let roots: &[i64] = if matches!(failure, PreSyncFailure::ResolveNode) {
                                    &[200, 201]
                                } else {
                                    &[200]
                                };
                                played.send(&[replay::answer(&command, closed_root_dom(roots))]).await;
                            }
                            "DOM.resolveNode" => {
                                let bid = command["params"]["backendNodeId"].as_i64().unwrap_or(0);
                                if !pre_sync_err_injected
                                    && matches!(failure, PreSyncFailure::ResolveNode)
                                    && bid == 201
                                {
                                    pre_sync_err_injected = true;
                                    played.send(&[json!({
                                        "id": command["id"],
                                        "sessionId": replay::SESSION,
                                        "error": { "code": -32000, "message": "pre_sync resolveNode failed" }
                                    })]).await;
                                    continue;
                                }
                                if pre_sync_err_injected && bid == 200 {
                                    root_200_registered = true;
                                }
                                played.send(&[replay::answer(
                                    &command,
                                    json!({ "object": { "type": "object", "objectId": format!("closed-{bid}") } }),
                                )]).await;
                            }
                            "Runtime.releaseObjectGroup" => {
                                released_object_groups += 1;
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.clearMutated()") {
                                    saw_clear_mutated = true;
                                    played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                } else if func.contains("goodfetch.guard.closedRoots") {
                                    if !pre_sync_err_injected
                                        && matches!(failure, PreSyncFailure::RegisterRoots)
                                    {
                                        pre_sync_err_injected = true;
                                        played.send(&[replay::answer(&command, json!({
                                            "result": { "type": "object", "subtype": "error" },
                                            "exceptionDetails": {
                                                "exceptionId": 1,
                                                "text": "Uncaught TypeError: pre_sync register failed",
                                                "lineNumber": 0,
                                                "columnNumber": 0,
                                            }
                                        }))]).await;
                                    } else {
                                        root_200_registered = true;
                                        played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                    }
                                } else if func.contains("this.check(") {
                                    check_calls += 1;
                                    if check_calls == 1 {
                                        dirty_after_pre_sync_failure =
                                            CdpPage::of(&driver).main_closed_roots_dirty();
                                        // clearMutated() already drained d, so check reports dom_mutated: false.
                                        played.send(&[replay::answer(&command, json!({
                                            "result": {
                                                "type": "object",
                                                "value": {
                                                    "state": "armed",
                                                    "x": 40.0,
                                                    "y": 20.0,
                                                    "width": 300.0,
                                                    "height": 200.0,
                                                    "forced": false,
                                                    "dom_mutated": false,
                                                }
                                            }
                                        }))]).await;
                                    } else {
                                        clock.sleep(Duration::from_millis(200)).await;
                                        played.send(&[replay::answer(&command, json!({
                                            "result": {
                                                "type": "object",
                                                "value": {
                                                    "state": "waiting",
                                                    "step": "unique",
                                                    "observed": "2 elements match",
                                                    "matches": ["<button>Light</button>", "<button>Closed</button>"],
                                                    "dom_mutated": false,
                                                }
                                            }
                                        }))]).await;
                                    }
                                } else {
                                    played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                }
                            }
                            "Input.dispatchMouseEvent" => {
                                mouse_events += 1;
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        let err = outcome.expect_err("failed pre_sync must force recheck and fail with target_not_unique");
        assert_eq!(err.code(), "target_not_unique", "{err:?}");
        assert!(saw_clear_mutated, "pre_sync must have cleared observer before failing");
        assert!(pre_sync_err_injected, "expected pre_sync failure {failure:?}");
        assert!(
            dirty_after_pre_sync_failure,
            "failed pre_sync after clearMutated must re-mark closed shadow cache dirty"
        );
        assert!(root_200_registered, "AfterMiss recheck must register closed root 200");
        assert_eq!(mouse_events, 0, "zero clicks may dispatch before failed pre_sync rechecks");
        if matches!(failure, PreSyncFailure::ResolveNode) {
            assert!(
                released_object_groups >= 1,
                "partial resolveNode failure must release objectGroup"
            );
        }

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

#[derive(Clone, Copy, Debug)]
enum WaitProbeStep {
    Visible,
    Hidden,
    Detached,
    CountMaxZero,
    CountMaxOne,
}

#[derive(Clone, Copy, Debug)]
enum WaitProbeFault {
    SyncFailed,
    WorldGone,
    BackToBackMutation,
    UniqueTimeout,
}

/// R4 B2 regression (`probe_isolated_wait`): on `Visible`, `Hidden`, `Detached`,
/// and `Count` (including `max = 0` with `WorldGone`), sync failure, vanished
/// execution context, or back-to-back DOM mutation during closed-root recheck
/// must fail closed (retry rather than returning false `Ok`), and a timeout
/// during `probe_isolated_wait` while `seen` is `Step::Unique` must report
/// `target_not_unique`.
#[rstest::rstest]
#[case::visible_sync_failed(WaitProbeStep::Visible, WaitProbeFault::SyncFailed)]
#[case::visible_world_gone(WaitProbeStep::Visible, WaitProbeFault::WorldGone)]
#[case::visible_back_to_back(WaitProbeStep::Visible, WaitProbeFault::BackToBackMutation)]
#[case::visible_unique_timeout(WaitProbeStep::Visible, WaitProbeFault::UniqueTimeout)]
#[case::hidden_sync_failed(WaitProbeStep::Hidden, WaitProbeFault::SyncFailed)]
#[case::hidden_world_gone(WaitProbeStep::Hidden, WaitProbeFault::WorldGone)]
#[case::hidden_back_to_back(WaitProbeStep::Hidden, WaitProbeFault::BackToBackMutation)]
#[case::detached_sync_failed(WaitProbeStep::Detached, WaitProbeFault::SyncFailed)]
#[case::detached_world_gone(WaitProbeStep::Detached, WaitProbeFault::WorldGone)]
#[case::detached_back_to_back(WaitProbeStep::Detached, WaitProbeFault::BackToBackMutation)]
#[case::count_max_zero_sync_failed(WaitProbeStep::CountMaxZero, WaitProbeFault::SyncFailed)]
#[case::count_max_zero_world_gone(WaitProbeStep::CountMaxZero, WaitProbeFault::WorldGone)]
#[case::count_max_one_back_to_back(WaitProbeStep::CountMaxOne, WaitProbeFault::BackToBackMutation)]
fn probe_isolated_wait_fails_closed_on_sync_failure_world_gone_and_back_to_back_mutation(
    #[case] step: WaitProbeStep,
    #[case] fault: WaitProbeFault,
) {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, _page_id, _session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);

        warm_closed_roots_cache(
            &driver,
            &owner,
            &mut played,
            &mut engine,
            &mut connection,
            &[100],
        )
        .await;

        let timeout = Duration::from_millis(500);
        let awaited = match step {
            WaitProbeStep::Visible => {
                super::Awaited::State(goodfetch_protocol::page::waits::ElementState::Visible)
            }
            WaitProbeStep::Hidden => {
                super::Awaited::State(goodfetch_protocol::page::waits::ElementState::Hidden)
            }
            WaitProbeStep::Detached => {
                super::Awaited::State(goodfetch_protocol::page::waits::ElementState::Detached)
            }
            WaitProbeStep::CountMaxZero => {
                super::Awaited::Count(goodfetch_protocol::page::waits::Count {
                    min: None,
                    max: Some(0),
                })
            }
            WaitProbeStep::CountMaxOne => {
                super::Awaited::Count(goodfetch_protocol::page::waits::Count {
                    min: Some(1),
                    max: Some(1),
                })
            }
        };
        let wait = super::Wait {
            operation: if matches!(step, WaitProbeStep::CountMaxZero | WaitProbeStep::CountMaxOne) {
                "locator.wait_for_count"
            } else {
                "locator.wait_for"
            },
            locator: crate::locator::LocatorRef::plain(".w-dup"),
            awaited,
            window: Some(Window {
                limit: SettingLimit {
                    key: "timeout.wait".to_owned(),
                    value: json!(500),
                    layer: SettingsLayer::Run,
                    origin: None,
                },
                duration: timeout,
                spent: Duration::ZERO,
                progress: Some(live.run.progress.clone()),
            }),
            form: Form::Catalog,
            owner: &owner,
            test_id_attribute: goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
        };

        let mut next_ctx = 2i64;
        let mut check_calls = 0usize;
        let mut fault_injected = false;

        let outcome = {
            let fut = super::wait(&driver, wait, &clock);
            tokio::pin!(fut);
            loop {
                tokio::select! {
                    biased;
                    res = &mut fut => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                let ctx = next_ctx;
                                next_ctx += 1;
                                played.send(&[replay::answer(&command, json!({ "executionContextId": ctx }))]).await;
                            }
                            "Runtime.evaluate" => {
                                let ctx = command["params"]["contextId"].as_i64().unwrap_or(1);
                                played.send(&[replay::answer(&command, json!({
                                    "result": { "type": "object", "objectId": format!("guard-{ctx}") }
                                }))]).await;
                            }
                            "DOM.getDocument" => {
                                if check_calls >= 1 && matches!(fault, WaitProbeFault::UniqueTimeout) {
                                    fault_injected = true;
                                    clock.sleep(timeout + Duration::from_millis(50)).await;
                                    continue;
                                }
                                if check_calls == 1
                                    && !fault_injected
                                    && matches!(fault, WaitProbeFault::SyncFailed)
                                {
                                    fault_injected = true;
                                    played.send(&[json!({
                                        "id": command["id"],
                                        "sessionId": replay::SESSION,
                                        "error": { "code": -32000, "message": "wait recheck getDocument failed" }
                                    })]).await;
                                    continue;
                                }
                                played.send(&[replay::answer(&command, closed_root_dom(&[100]))]).await;
                            }
                            "DOM.resolveNode" => {
                                let bid = command["params"]["backendNodeId"].as_i64().unwrap_or(0);
                                played.send(&[replay::answer(
                                    &command,
                                    json!({ "object": { "type": "object", "objectId": format!("closed-{bid}") } }),
                                )]).await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.check(") {
                                    check_calls += 1;
                                    if check_calls == 1 {
                                        let val = if matches!(fault, WaitProbeFault::UniqueTimeout) {
                                            json!({
                                                "state": "waiting",
                                                "step": "unique",
                                                "observed": "2 elements match",
                                                "matches": ["<button>A</button>", "<button>B</button>"],
                                                "dom_mutated": true,
                                            })
                                        } else {
                                            match step {
                                                WaitProbeStep::CountMaxZero => json!({
                                                    "state": "ready",
                                                    "count": 0,
                                                    "dom_mutated": true,
                                                }),
                                                WaitProbeStep::CountMaxOne => json!({
                                                    "state": "ready",
                                                    "count": 1,
                                                    "dom_mutated": true,
                                                }),
                                                _ => json!({
                                                    "state": "ready",
                                                    "dom_mutated": true,
                                                }),
                                            }
                                        };
                                        played.send(&[replay::answer(&command, json!({
                                            "result": { "type": "object", "value": val }
                                        }))]).await;
                                    } else if check_calls == 2
                                        && !fault_injected
                                        && matches!(fault, WaitProbeFault::WorldGone)
                                    {
                                        fault_injected = true;
                                        played.send(&[json!({
                                            "id": command["id"],
                                            "sessionId": replay::SESSION,
                                            "error": { "code": -32000, "message": "Cannot find context with specified id" }
                                        })]).await;
                                    } else if check_calls == 2
                                        && !fault_injected
                                        && matches!(fault, WaitProbeFault::BackToBackMutation)
                                    {
                                        fault_injected = true;
                                        let val = match step {
                                            WaitProbeStep::CountMaxOne => json!({
                                                "state": "ready",
                                                "count": 1,
                                                "dom_mutated": true,
                                            }),
                                            _ => json!({
                                                "state": "ready",
                                                "dom_mutated": true,
                                            }),
                                        };
                                        played.send(&[replay::answer(&command, json!({
                                            "result": { "type": "object", "value": val }
                                        }))]).await;
                                    } else {
                                        let arg = &command["params"]["arguments"][0]["value"];
                                        let slice = arg["slice"].as_u64().unwrap_or(0);
                                        clock
                                            .sleep(Duration::from_millis(slice.clamp(1, 200)))
                                            .await;
                                        let val = match step {
                                            WaitProbeStep::Visible => json!({
                                                "state": "waiting",
                                                "step": "unique",
                                                "observed": "2 elements match",
                                                "matches": ["<button>A</button>", "<button>B</button>"],
                                                "dom_mutated": false,
                                            }),
                                            WaitProbeStep::Hidden => json!({
                                                "state": "waiting",
                                                "step": "hidden",
                                                "observed": "closed element is still visible",
                                                "dom_mutated": false,
                                            }),
                                            WaitProbeStep::Detached => json!({
                                                "state": "waiting",
                                                "step": "detached",
                                                "observed": "closed element is still attached",
                                                "dom_mutated": false,
                                            }),
                                            WaitProbeStep::CountMaxZero => {
                                                if arg.get("max").is_none() {
                                                    json!({ "state": "ready", "count": 1, "dom_mutated": false })
                                                } else {
                                                    json!({
                                                        "state": "waiting",
                                                        "step": "count",
                                                        "observed": "1 elements match",
                                                        "dom_mutated": false,
                                                    })
                                                }
                                            }
                                            WaitProbeStep::CountMaxOne => {
                                                if arg.get("max").is_none() {
                                                    json!({ "state": "ready", "count": 2, "dom_mutated": false })
                                                } else {
                                                    json!({
                                                        "state": "waiting",
                                                        "step": "count",
                                                        "observed": "2 elements match",
                                                        "dom_mutated": false,
                                                    })
                                                }
                                            }
                                        };
                                        played.send(&[replay::answer(&command, json!({
                                            "result": { "type": "object", "value": val }
                                        }))]).await;
                                    }
                                } else {
                                    played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                }
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        let err = outcome.expect_err("probe_isolated_wait fault must fail closed and never return Ok");
        let expected_code = if matches!(step, WaitProbeStep::Visible) {
            "target_not_unique"
        } else {
            "deadline_exceeded"
        };
        assert_eq!(err.code(), expected_code, "step={step:?}, fault={fault:?}: {err:?}");
        assert!(fault_injected, "expected fault {fault:?} to run for {step:?}");

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

#[derive(Clone, Copy, Debug)]
enum CaptureFault {
    SyncFailed,
    BackToBackMutation,
    TimeoutOnCaptured,
    TimeoutOnUnique,
}

/// R4 B2 + N3 regression (`capture_for_evaluate`, main & frame): sync failure
/// and back-to-back DOM mutation must drop stale `evalTargets` handles and
/// retry instead of returning an unverified handle, and timeout during sync
/// must drop any captured handle and preserve `Step::Unique` via `timeout_seen`.
#[rstest::rstest]
#[case::main_sync_failed(false, CaptureFault::SyncFailed)]
#[case::main_back_to_back(false, CaptureFault::BackToBackMutation)]
#[case::main_timeout_captured(false, CaptureFault::TimeoutOnCaptured)]
#[case::main_timeout_unique(false, CaptureFault::TimeoutOnUnique)]
#[case::frame_sync_failed(true, CaptureFault::SyncFailed)]
#[case::frame_back_to_back(true, CaptureFault::BackToBackMutation)]
#[case::frame_timeout_captured(true, CaptureFault::TimeoutOnCaptured)]
#[case::frame_timeout_unique(true, CaptureFault::TimeoutOnUnique)]
fn capture_for_evaluate_fails_closed_drops_handles_and_preserves_unique_on_timeout(
    #[case] in_child_frame: bool,
    #[case] fault: CaptureFault,
) {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, _session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);

        if !in_child_frame {
            warm_closed_roots_cache(
                &driver,
                &owner,
                &mut played,
                &mut engine,
                &mut connection,
                &[100],
            )
            .await;
        }

        let timeout = Duration::from_millis(500);
        let frame_locator = FrameLocator::new(page_id, Some("#same")).locator(".dup-item");
        let locator = if in_child_frame {
            crate::locator::LocatorRef::of(&frame_locator)
        } else {
            crate::locator::LocatorRef::plain(".dup-item")
        };
        let request = super::CaptureRequest {
            operation: "locator.evaluate",
            locator,
            window: Window {
                limit: SettingLimit {
                    key: "timeout.action".to_owned(),
                    value: json!(500),
                    layer: SettingsLayer::Run,
                    origin: None,
                },
                duration: timeout,
                spent: Duration::ZERO,
                progress: Some(live.run.progress.clone()),
            },
            form: Form::Catalog,
            owner: &owner,
            test_id_attribute: goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
        };

        let mut check_calls = 0usize;
        let mut fault_injected = false;
        let mut dropped_handles: Vec<u64> = Vec::new();

        let outcome = {
            let fut = super::capture_for_evaluate(&driver, &request, &clock);
            tokio::pin!(fut);
            loop {
                tokio::select! {
                    biased;
                    res = &mut fut => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                let ctx = if command["params"]["frameId"].as_str() == Some("frame-1") {
                                    11
                                } else {
                                    1
                                };
                                played.send(&[replay::answer(&command, json!({ "executionContextId": ctx }))]).await;
                            }
                            "Runtime.evaluate" => {
                                let obj = if command["params"]["contextId"].as_i64() == Some(11) {
                                    "guard-frame-1"
                                } else {
                                    "guard-1"
                                };
                                played.send(&[replay::answer(&command, json!({
                                    "result": { "type": "object", "objectId": obj }
                                }))]).await;
                            }
                            "DOM.describeNode" => {
                                played.send(&[replay::answer(&command, frame_owner_node("frame-1"))]).await;
                            }
                            "DOM.getDocument" => {
                                if check_calls >= 1
                                    && matches!(
                                        fault,
                                        CaptureFault::TimeoutOnCaptured | CaptureFault::TimeoutOnUnique
                                    )
                                {
                                    fault_injected = true;
                                    clock.sleep(timeout + Duration::from_millis(50)).await;
                                    continue;
                                }
                                if check_calls == 1
                                    && !fault_injected
                                    && matches!(fault, CaptureFault::SyncFailed)
                                {
                                    fault_injected = true;
                                    played.send(&[json!({
                                        "id": command["id"],
                                        "sessionId": replay::SESSION,
                                        "error": { "code": -32000, "message": "capture sync failed" }
                                    })]).await;
                                    continue;
                                }
                                let payload = if in_child_frame {
                                    child_frame_closed_root_dom("frame-1", &[100])
                                } else {
                                    closed_root_dom(&[100])
                                };
                                played.send(&[replay::answer(&command, payload)]).await;
                            }
                            "DOM.resolveNode" => {
                                let bid = command["params"]["backendNodeId"].as_i64().unwrap_or(0);
                                played.send(&[replay::answer(
                                    &command,
                                    json!({ "object": { "type": "object", "objectId": format!("closed-{bid}") } }),
                                )]).await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.resolve(") {
                                    played.send(&[replay::answer(&command, json!({
                                        "result": { "type": "object", "subtype": "node", "objectId": "owner-frame-1" }
                                    }))]).await;
                                } else if func.contains("this.dropEvalTarget(") {
                                    if let Some(id) = command["params"]["arguments"][0]["value"].as_u64() {
                                        dropped_handles.push(id);
                                    }
                                    played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                } else if func.contains("this.check(") {
                                    check_calls += 1;
                                    let val = match (fault, check_calls) {
                                        (CaptureFault::TimeoutOnUnique, 1) => json!({
                                            "state": "waiting",
                                            "step": "unique",
                                            "observed": "2 elements match",
                                            "matches": ["<button>A</button>", "<button>B</button>"],
                                            "dom_mutated": true,
                                        }),
                                        (_, 1) => json!({
                                            "state": "captured",
                                            "eval_handle": 1,
                                            "dom_mutated": true,
                                        }),
                                        (CaptureFault::BackToBackMutation, 2) => {
                                            fault_injected = true;
                                            json!({
                                                "state": "captured",
                                                "eval_handle": 2,
                                                "dom_mutated": true,
                                            })
                                        }
                                        (CaptureFault::BackToBackMutation, _) => json!({
                                            "state": "captured",
                                            "eval_handle": 3,
                                            "dom_mutated": false,
                                        }),
                                        _ => {
                                            clock.sleep(Duration::from_millis(200)).await;
                                            json!({
                                                "state": "waiting",
                                                "step": "unique",
                                                "observed": "2 elements match",
                                                "matches": ["<button>A</button>", "<button>B</button>"],
                                                "dom_mutated": false,
                                            })
                                        }
                                    };
                                    played.send(&[replay::answer(&command, json!({
                                        "result": { "type": "object", "value": val }
                                    }))]).await;
                                } else {
                                    played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                }
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        assert!(fault_injected, "expected capture fault {fault:?} to run");
        match fault {
            CaptureFault::SyncFailed => {
                let err = outcome.err().expect("failed sync must retry into target_not_unique");
                assert_eq!(err.code(), "target_not_unique", "{err:?}");
                assert_eq!(dropped_handles, vec![1], "failed sync must drop captured handle 1");
            }
            CaptureFault::BackToBackMutation => {
                let captured = outcome.expect("clean 3rd capture after back-to-back retry must succeed");
                assert_eq!(captured.eval_handle, 3);
                assert_eq!(
                    dropped_handles,
                    vec![1, 2],
                    "back-to-back mutation must drop stale handles 1 and 2"
                );
            }
            CaptureFault::TimeoutOnCaptured => {
                let err = outcome.err().expect("timeout during sync must fail with deadline_exceeded");
                assert_eq!(err.code(), "deadline_exceeded", "{err:?}");
                assert_eq!(dropped_handles, vec![1], "timeout during sync must drop captured handle 1");
            }
            CaptureFault::TimeoutOnUnique => {
                let err = outcome.err().expect("timeout on Waiting(Unique) must preserve target_not_unique");
                assert_eq!(err.code(), "target_not_unique", "{err:?}");
                assert_eq!(dropped_handles, Vec::<u64>::new());
            }
        }

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// R4 B2 regression (`frames::wait` / `recheck_frame_wait_closed_roots`):
/// sync failure, `WorldGone` (`Ok(None)`), and back-to-back DOM mutation inside
/// a child frame must fail closed (retry instead of returning false `Ok`, even
/// for `Hidden`/`Detached`), and timeout during recheck on `Step::Unique` must
/// report `target_not_unique`.
#[rstest::rstest]
#[case::visible_sync_failed(WaitProbeStep::Visible, WaitProbeFault::SyncFailed)]
#[case::visible_world_gone(WaitProbeStep::Visible, WaitProbeFault::WorldGone)]
#[case::visible_back_to_back(WaitProbeStep::Visible, WaitProbeFault::BackToBackMutation)]
#[case::visible_unique_timeout(WaitProbeStep::Visible, WaitProbeFault::UniqueTimeout)]
#[case::hidden_sync_failed(WaitProbeStep::Hidden, WaitProbeFault::SyncFailed)]
#[case::hidden_world_gone(WaitProbeStep::Hidden, WaitProbeFault::WorldGone)]
#[case::hidden_back_to_back(WaitProbeStep::Hidden, WaitProbeFault::BackToBackMutation)]
#[case::detached_sync_failed(WaitProbeStep::Detached, WaitProbeFault::SyncFailed)]
#[case::detached_world_gone(WaitProbeStep::Detached, WaitProbeFault::WorldGone)]
#[case::detached_back_to_back(WaitProbeStep::Detached, WaitProbeFault::BackToBackMutation)]
fn frame_wait_recheck_fails_closed_on_sync_failure_world_gone_and_back_to_back_mutation(
    #[case] step: WaitProbeStep,
    #[case] fault: WaitProbeFault,
) {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, _session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);

        let timeout = Duration::from_millis(500);
        let frame_locator = FrameLocator::new(page_id, Some("#same")).locator(".dup-item");
        let awaited = match step {
            WaitProbeStep::Visible => {
                super::Awaited::State(goodfetch_protocol::page::waits::ElementState::Visible)
            }
            WaitProbeStep::Hidden => {
                super::Awaited::State(goodfetch_protocol::page::waits::ElementState::Hidden)
            }
            WaitProbeStep::Detached => {
                super::Awaited::State(goodfetch_protocol::page::waits::ElementState::Detached)
            }
            WaitProbeStep::CountMaxZero | WaitProbeStep::CountMaxOne => {
                unreachable!("frame_wait_recheck tests ElementState steps")
            }
        };
        let wait = super::Wait {
            operation: "locator.wait_for",
            locator: crate::locator::LocatorRef::of(&frame_locator),
            awaited,
            window: Some(Window {
                limit: SettingLimit {
                    key: "timeout.wait".to_owned(),
                    value: json!(500),
                    layer: SettingsLayer::Run,
                    origin: None,
                },
                duration: timeout,
                spent: Duration::ZERO,
                progress: Some(live.run.progress.clone()),
            }),
            form: Form::Catalog,
            owner: &owner,
            test_id_attribute: goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
        };

        let mut next_frame_ctx = 11i64;
        let mut check_calls = 0usize;
        let mut fault_injected = false;

        let outcome = {
            let fut = super::wait(&driver, wait, &clock);
            tokio::pin!(fut);
            loop {
                tokio::select! {
                    biased;
                    res = &mut fut => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                let ctx = if command["params"]["frameId"].as_str() == Some("frame-1") {
                                    let ctx = next_frame_ctx;
                                    next_frame_ctx += 1;
                                    ctx
                                } else {
                                    1
                                };
                                played.send(&[replay::answer(&command, json!({ "executionContextId": ctx }))]).await;
                            }
                            "Runtime.evaluate" => {
                                let ctx = command["params"]["contextId"].as_i64().unwrap_or(1);
                                let obj = if ctx >= 11 {
                                    format!("guard-frame-{ctx}")
                                } else {
                                    "guard-main".to_owned()
                                };
                                played.send(&[replay::answer(&command, json!({
                                    "result": { "type": "object", "objectId": obj }
                                }))]).await;
                            }
                            "DOM.describeNode" => {
                                played.send(&[replay::answer(&command, frame_owner_node("frame-1"))]).await;
                            }
                            "DOM.getDocument" => {
                                if check_calls >= 1 && matches!(fault, WaitProbeFault::UniqueTimeout) {
                                    fault_injected = true;
                                    clock.sleep(timeout + Duration::from_millis(50)).await;
                                    continue;
                                }
                                if check_calls == 1
                                    && !fault_injected
                                    && matches!(fault, WaitProbeFault::SyncFailed)
                                {
                                    fault_injected = true;
                                    played.send(&[json!({
                                        "id": command["id"],
                                        "sessionId": replay::SESSION,
                                        "error": { "code": -32000, "message": "frame wait getDocument failed" }
                                    })]).await;
                                    continue;
                                }
                                played.send(&[replay::answer(
                                    &command,
                                    child_frame_closed_root_dom("frame-1", &[100]),
                                )]).await;
                            }
                            "DOM.resolveNode" => {
                                let bid = command["params"]["backendNodeId"].as_i64().unwrap_or(0);
                                played.send(&[replay::answer(
                                    &command,
                                    json!({ "object": { "type": "object", "objectId": format!("closed-{bid}") } }),
                                )]).await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.resolve(") {
                                    played.send(&[replay::answer(&command, json!({
                                        "result": { "type": "object", "subtype": "node", "objectId": "owner-frame-1" }
                                    }))]).await;
                                } else if func.contains("this.check(") {
                                    check_calls += 1;
                                    if check_calls == 1 {
                                        let val = if matches!(fault, WaitProbeFault::UniqueTimeout) {
                                            json!({
                                                "state": "waiting",
                                                "step": "unique",
                                                "observed": "2 elements match",
                                                "matches": ["<button>A</button>", "<button>B</button>"],
                                                "dom_mutated": true,
                                            })
                                        } else {
                                            json!({ "state": "ready", "dom_mutated": true })
                                        };
                                        played.send(&[replay::answer(&command, json!({
                                            "result": { "type": "object", "value": val }
                                        }))]).await;
                                    } else if check_calls == 2
                                        && !fault_injected
                                        && matches!(fault, WaitProbeFault::WorldGone)
                                    {
                                        fault_injected = true;
                                        played.send(&[json!({
                                            "id": command["id"],
                                            "sessionId": replay::SESSION,
                                            "error": { "code": -32000, "message": "Cannot find context with specified id" }
                                        })]).await;
                                    } else if check_calls == 2
                                        && !fault_injected
                                        && matches!(fault, WaitProbeFault::BackToBackMutation)
                                    {
                                        fault_injected = true;
                                        played.send(&[replay::answer(&command, json!({
                                            "result": {
                                                "type": "object",
                                                "value": { "state": "ready", "dom_mutated": true }
                                            }
                                        }))]).await;
                                    } else {
                                        clock.sleep(Duration::from_millis(200)).await;
                                        let val = match step {
                                            WaitProbeStep::Visible => json!({
                                                "state": "waiting",
                                                "step": "unique",
                                                "observed": "2 elements match",
                                                "matches": ["<button>A</button>", "<button>B</button>"],
                                                "dom_mutated": false,
                                            }),
                                            WaitProbeStep::Hidden => json!({
                                                "state": "waiting",
                                                "step": "hidden",
                                                "observed": "closed element is still visible",
                                                "dom_mutated": false,
                                            }),
                                            WaitProbeStep::Detached => json!({
                                                "state": "waiting",
                                                "step": "detached",
                                                "observed": "closed element is still attached",
                                                "dom_mutated": false,
                                            }),
                                            WaitProbeStep::CountMaxZero | WaitProbeStep::CountMaxOne => {
                                                unreachable!()
                                            }
                                        };
                                        played.send(&[replay::answer(&command, json!({
                                            "result": { "type": "object", "value": val }
                                        }))]).await;
                                    }
                                } else {
                                    played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                }
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        let err = outcome.expect_err("frame wait recheck fault must fail closed and never return Ok");
        let expected_code = if matches!(step, WaitProbeStep::Visible) {
            "target_not_unique"
        } else {
            "deadline_exceeded"
        };
        assert_eq!(err.code(), expected_code, "step={step:?}, fault={fault:?}: {err:?}");
        assert!(fault_injected, "expected frame wait fault {fault:?} to run");

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// R4 N3 regression (`drag::run`): when `drag_source` arms (`Seen::Armed { forced: false }`)
/// and either `request.sent.mark` or `cdp.pointer_move_to` returns `Err`,
/// `PendingDisarm` must drop and send best-effort `this.disarm()` so capture
/// listeners never leak.
#[rstest::rstest]
#[case::sent_mark_error(true)]
#[case::pointer_move_error(false)]
fn drag_run_disarms_armed_source_on_sent_mark_or_pointer_move_error(#[case] fail_sent_mark: bool) {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);

        let timeout = Duration::from_millis(500);
        let mut request = click_request(timeout, &live, &owner, &page_id, &session_id);
        request.operation = "locator.drag_to";
        request.action = Action::DragTo(Locator {
            page_id: page_id.clone(),
            selector: "#drop".to_owned(),
            by: None,
            steps: Vec::new(),
            frames: Vec::new(),
        });
        if fail_sent_mark {
            // Open a real declared Effect body so `request.sent.mark` writes to
            // the Run's SQLite state, then close the RunState writer so the mark
            // fails with `run_state_unavailable` after `Seen::Armed`.
            live.replies
                .send(json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "effect.open",
                    "params": {
                        "run_id": live.run.identity.id(),
                        "key": "drag-sent-mark-failure",
                    }
                }))
                .expect("send effect.open");
            while !live.run.send_window.in_effect() {
                tokio::select! {
                    biased;
                    () = &mut engine => panic!("engine ended before effect.open completed"),
                    () = tokio::task::yield_now() => {}
                }
            }
            live.run
                .state
                .write_last(|_| Ok(()))
                .await
                .expect("close run state writer");
        }

        let mut disarm_targets: Vec<String> = Vec::new();
        let mut mouse_events: Vec<String> = Vec::new();

        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                played.send(&[replay::answer(&command, json!({ "executionContextId": 1 }))]).await;
                            }
                            "Runtime.evaluate" => {
                                played.send(&[replay::answer(&command, json!({
                                    "result": { "type": "object", "objectId": "guard-1" }
                                }))]).await;
                            }
                            "DOM.getDocument" => {
                                played.send(&[replay::answer(&command, closed_root_dom(&[]))]).await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.disarm()") {
                                    if let Some(obj) = command["params"]["objectId"].as_str() {
                                        disarm_targets.push(obj.to_owned());
                                    }
                                    played.send(&[replay::answer(&command, json!({
                                        "result": { "type": "object", "value": { "state": "landed" } }
                                    }))]).await;
                                } else if func.contains("this.check(") {
                                    played.send(&[replay::answer(&command, json!({
                                        "result": {
                                            "type": "object",
                                            "value": {
                                                "state": "armed",
                                                "x": 40.0,
                                                "y": 20.0,
                                                "width": 300.0,
                                                "height": 200.0,
                                                "forced": false,
                                                "dom_mutated": false,
                                            }
                                        }
                                    }))]).await;
                                } else {
                                    played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                }
                            }
                            "Input.dispatchMouseEvent" => {
                                let ty = command["params"]["type"].as_str().unwrap_or_default().to_owned();
                                mouse_events.push(ty.clone());
                                if !fail_sent_mark && ty == "mouseMoved" {
                                    played.send(&[json!({
                                        "id": command["id"],
                                        "sessionId": replay::SESSION,
                                        "error": { "code": -32000, "message": "pointer move failed" }
                                    })]).await;
                                } else {
                                    played.send(&[replay::answer(&command, json!({}))]).await;
                                }
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        drain_disarms(
            &mut played,
            &mut engine,
            &mut connection,
            &mut disarm_targets,
            "guard-1",
            1,
        )
        .await;

        let err = outcome.expect_err("drag::run must fail when sent.mark or pointer_move_to fails");
        if fail_sent_mark {
            assert_eq!(err.code(), "run_state_unavailable", "{err:?}");
            assert!(mouse_events.is_empty(), "sent.mark failure must send zero mouse events: {mouse_events:?}");
        } else {
            assert_eq!(err.code(), "internal_error", "{err:?}");
            assert!(!err.retryable(), "post-dispatch pointer_move_to failure must be non-retryable: {err:?}");
            assert_eq!(mouse_events, vec!["mouseMoved".to_owned()]);
        }
        assert!(
            disarm_targets.iter().any(|obj| obj == "guard-1"),
            "expected best-effort disarm on guard-1 after armed source failure, got {disarm_targets:?}"
        );

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// R5 B4 + S9 regression: when a `mutates_in_check` action (`SelectOption`)
/// fails `pre_sync` (on `DOM.getDocument`, `DOM.resolveNode`, or
/// `REGISTER_CLOSED_ROOTS` after `CALL_CLEAR_MUTATED`), neither `guard::attempt`
/// nor `frames::check_action` may invoke `CALL_CHECK` while `pre_sync.failed_sync()`.
/// Both must sleep `RECHECK`, re-sync and register root 200 on the next poll,
/// and then observe `Waiting(Unique)` -> `target_not_unique` with 0 mutations.
#[rstest::rstest]
#[case::main_get_document(true, PreSyncFailure::GetDocument)]
#[case::main_resolve_node(true, PreSyncFailure::ResolveNode)]
#[case::main_register_roots(true, PreSyncFailure::RegisterRoots)]
#[case::frame_get_document(false, PreSyncFailure::GetDocument)]
#[case::frame_resolve_node(false, PreSyncFailure::ResolveNode)]
#[case::frame_register_roots(false, PreSyncFailure::RegisterRoots)]
fn mutates_in_check_pre_sync_failed_skips_check_and_sleeps_before_retry(
    #[case] main_frame: bool,
    #[case] failure: PreSyncFailure,
) {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);

        if main_frame {
            warm_closed_roots_cache(
                &driver,
                &owner,
                &mut played,
                &mut engine,
                &mut connection,
                &[],
            )
            .await;
            driver.invalidate_closed_shadow(None);
        }

        let start = clock.now();
        let timeout = Duration::from_millis(500);
        let frame_locator = FrameLocator::new(page_id.clone(), Some("#same")).locator(".dup-sel");
        let mut request = click_request(timeout, &live, &owner, &page_id, &session_id);
        request.operation = "locator.select_option";
        request.action = Action::SelectOption(vec![SelectOption {
            value: Some("b".to_owned()),
            label: None,
            index: None,
        }]);
        if !main_frame {
            request.locator = crate::locator::LocatorRef::of(&frame_locator);
        }

        let mut pre_sync_err_injected = false;
        let mut root_200_resolved = false;
        let mut root_200_registered = false;
        let mut check_calls_before_register = 0usize;
        let mut check_calls = 0usize;
        let mut elapsed_at_second_sync = Duration::ZERO;
        let mut target_sync_attempts = 0usize;

        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                let ctx = if command["params"]["frameId"].as_str() == Some("frame-1") {
                                    11
                                } else {
                                    1
                                };
                                played.send(&[replay::answer(&command, json!({ "executionContextId": ctx }))]).await;
                            }
                            "Runtime.evaluate" => {
                                let obj = if command["params"]["contextId"].as_i64() == Some(11) {
                                    "guard-frame-1"
                                } else {
                                    "guard-1"
                                };
                                played.send(&[replay::answer(&command, json!({ "result": { "type": "object", "objectId": obj } }))]).await;
                            }
                            "DOM.describeNode" => {
                                played.send(&[replay::answer(&command, frame_owner_node("frame-1"))]).await;
                            }
                            "DOM.getDocument" => {
                                // For child-frame tests, first DOM.getDocument syncs parent main frame
                                // during frames::resolve (no closed roots), then target frame-1 syncs.
                                if !main_frame && target_sync_attempts == 0 {
                                    target_sync_attempts += 1;
                                    played.send(&[replay::answer(&command, child_frame_closed_root_dom("frame-1", &[]))]).await;
                                    continue;
                                }
                                target_sync_attempts += 1;
                                if pre_sync_err_injected && elapsed_at_second_sync.is_zero() {
                                    elapsed_at_second_sync = clock.now().saturating_duration_since(start);
                                }
                                if !pre_sync_err_injected && matches!(failure, PreSyncFailure::GetDocument) {
                                    pre_sync_err_injected = true;
                                    played.send(&[json!({
                                        "id": command["id"],
                                        "sessionId": replay::SESSION,
                                        "error": { "code": -32000, "message": "pre_sync getDocument failed" }
                                    })]).await;
                                    continue;
                                }
                                let roots: &[i64] = if matches!(failure, PreSyncFailure::ResolveNode) {
                                    &[200, 201]
                                } else {
                                    &[200]
                                };
                                let dom = if main_frame {
                                    closed_root_dom(roots)
                                } else {
                                    child_frame_closed_root_dom("frame-1", roots)
                                };
                                played.send(&[replay::answer(&command, dom)]).await;
                            }
                            "DOM.resolveNode" => {
                                let bid = command["params"]["backendNodeId"].as_i64().unwrap_or(0);
                                if !pre_sync_err_injected
                                    && matches!(failure, PreSyncFailure::ResolveNode)
                                    && bid == 201
                                {
                                    pre_sync_err_injected = true;
                                    played.send(&[json!({
                                        "id": command["id"],
                                        "sessionId": replay::SESSION,
                                        "error": { "code": -32000, "message": "pre_sync resolveNode failed" }
                                    })]).await;
                                    continue;
                                }
                                if bid == 200 {
                                    root_200_resolved = true;
                                }
                                played.send(&[replay::answer(
                                    &command,
                                    json!({ "object": { "type": "object", "objectId": format!("closed-{bid}") } }),
                                )]).await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.resolve(") {
                                    played.send(&[replay::answer(&command, json!({
                                        "result": { "type": "object", "subtype": "node", "objectId": "owner-frame-1" }
                                    }))]).await;
                                } else if func.contains("goodfetch.guard.closedRoots") {
                                    if !pre_sync_err_injected && matches!(failure, PreSyncFailure::RegisterRoots) {
                                        pre_sync_err_injected = true;
                                        root_200_resolved = false;
                                        played.send(&[replay::answer(&command, json!({
                                            "result": { "type": "object", "subtype": "error" },
                                            "exceptionDetails": {
                                                "exceptionId": 1,
                                                "text": "Uncaught TypeError: pre_sync register failed",
                                                "lineNumber": 0,
                                                "columnNumber": 0,
                                            }
                                        }))]).await;
                                    } else {
                                        if root_200_resolved {
                                            root_200_registered = true;
                                        }
                                        played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                    }
                                } else if func.contains("this.check(") {
                                    check_calls += 1;
                                    if !root_200_registered {
                                        check_calls_before_register += 1;
                                    }
                                    clock.sleep(Duration::from_millis(200)).await;
                                    let val = if root_200_registered {
                                        json!({
                                            "state": "waiting",
                                            "step": "unique",
                                            "observed": "2 elements match",
                                            "matches": ["<select>A</select>", "<select>B</select>"],
                                            "dom_mutated": false,
                                        })
                                    } else {
                                        json!({ "state": "selected", "values": ["b"], "dom_mutated": false })
                                    };
                                    played.send(&[replay::answer(&command, json!({
                                        "result": { "type": "object", "value": val }
                                    }))]).await;
                                } else {
                                    played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                }
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        let err = outcome.expect_err("mutates_in_check pre_sync failure must fail with target_not_unique");
        assert_eq!(err.code(), "target_not_unique", "{err:?}");
        assert_eq!(
            check_calls_before_register, 0,
            "CALL_CHECK must never run while pre_sync failed on a mutates_in_check action"
        );
        assert!(root_200_registered && check_calls >= 1);
        assert!(
            elapsed_at_second_sync >= super::RECHECK,
            "must sleep RECHECK before retrying failed pre_sync (elapsed={elapsed_at_second_sync:?})"
        );

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

#[derive(Clone, Copy, Debug)]
enum InvalidOrXpathCase {
    AttemptPureXpathMissing,
    AttemptInvalidClick,
    AttemptInvalidSelectOption,
    WaitInvalid,
    CaptureMainInvalid,
    CaptureFrameInvalid,
    CheckNowInvalid,
    DragInvalid,
}

/// R5 B5 + P4 regression: pure-XPath `missing` with `dom_mutated: true` AND
/// `Seen::Invalid` with `dom_mutated: true` across `guard::attempt`,
/// `guard::wait`, `capture_for_evaluate` (main & frame), `check_now`, and
/// `guard::drag` must invalidate `ClosedShadowCache` (dirtying the session)
/// and must never run wasted `DOM.getDocument` syncs on `Seen::Invalid`.
#[rstest::rstest]
#[case::attempt_pure_xpath_missing(InvalidOrXpathCase::AttemptPureXpathMissing)]
#[case::attempt_invalid_click(InvalidOrXpathCase::AttemptInvalidClick)]
#[case::attempt_invalid_select_option(InvalidOrXpathCase::AttemptInvalidSelectOption)]
#[case::wait_invalid(InvalidOrXpathCase::WaitInvalid)]
#[case::capture_main_invalid(InvalidOrXpathCase::CaptureMainInvalid)]
#[case::capture_frame_invalid(InvalidOrXpathCase::CaptureFrameInvalid)]
#[case::check_now_invalid(InvalidOrXpathCase::CheckNowInvalid)]
#[case::drag_invalid(InvalidOrXpathCase::DragInvalid)]
fn pure_xpath_missing_and_invalid_selector_dom_mutated_invalidate_closed_shadow_cache(
    #[case] case: InvalidOrXpathCase,
) {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);

        warm_closed_roots_cache(
            &driver,
            &owner,
            &mut played,
            &mut engine,
            &mut connection,
            &[],
        )
        .await;
        assert!(!CdpPage::of(&driver).main_closed_roots_dirty());
        assert_eq!(driver.session_closed_shadow_presence(None), Some(false));

        let timeout = Duration::from_millis(80);
        let mut get_doc_after_check = 0usize;
        let mut check_seen = false;

        let mut drive_call = async |fut: std::pin::Pin<&mut dyn std::future::Future<Output = Result<(), CallError>>>| {
            let mut fut = fut;
            loop {
                tokio::select! {
                    biased;
                    res = &mut fut => return res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                let ctx = if command["params"]["frameId"].as_str() == Some("frame-1") { 11 } else { 1 };
                                played.send(&[replay::answer(&command, json!({ "executionContextId": ctx }))]).await;
                            }
                            "Runtime.evaluate" => {
                                let obj = if command["params"]["contextId"].as_i64() == Some(11) { "guard-frame-1" } else { "guard-1" };
                                played.send(&[replay::answer(&command, json!({ "result": { "type": "object", "objectId": obj } }))]).await;
                            }
                            "DOM.describeNode" => {
                                played.send(&[replay::answer(&command, frame_owner_node("frame-1"))]).await;
                            }
                            "DOM.getDocument" => {
                                if check_seen {
                                    get_doc_after_check += 1;
                                }
                                played.send(&[replay::answer(&command, child_frame_closed_root_dom("frame-1", &[]))]).await;
                            }
                            "Page.getFrameTree" => {
                                played.send(&[replay::answer(&command, json!({
                                    "frameTree": {
                                        "frame": { "id": replay::FRAME, "loaderId": "l1", "url": "https://example.test/", "domainAndRegistry": "example.test", "securityOrigin": "https://example.test", "mimeType": "text/html" },
                                        "childFrames": []
                                    }
                                }))]).await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.resolve(") {
                                    played.send(&[replay::answer(&command, json!({
                                        "result": { "type": "object", "subtype": "node", "objectId": "owner-frame-1" }
                                    }))]).await;
                                } else if func.contains("this.check(") {
                                    check_seen = true;
                                    let val = if matches!(case, InvalidOrXpathCase::AttemptPureXpathMissing) {
                                        clock.sleep(timeout).await;
                                        json!({
                                            "state": "waiting",
                                            "step": "attached",
                                            "observed": "no element matches",
                                            "dom_mutated": true,
                                        })
                                    } else {
                                        json!({
                                            "state": "invalid",
                                            "selector": ":not(",
                                            "message": "SyntaxError",
                                            "dom_mutated": true,
                                        })
                                    };
                                    played.send(&[replay::answer(&command, json!({
                                        "result": { "type": "object", "value": val }
                                    }))]).await;
                                } else {
                                    played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                }
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        let make_window = || Window {
            limit: SettingLimit {
                key: "timeout.action".to_owned(),
                value: json!(80),
                layer: SettingsLayer::Run,
                origin: None,
            },
            duration: timeout,
            spent: Duration::ZERO,
            progress: Some(live.run.progress.clone()),
        };

        let err = match case {
            InvalidOrXpathCase::AttemptPureXpathMissing => {
                let mut req = click_request(timeout, &live, &owner, &page_id, &session_id);
                req.locator = crate::locator::LocatorRef::plain("xpath=//missing");
                let fut = async { act(&driver, req, &clock).await.map(|_| ()) };
                tokio::pin!(fut);
                drive_call(fut).await.expect_err("expected deadline_exceeded")
            }
            InvalidOrXpathCase::AttemptInvalidClick => {
                let req = click_request(timeout, &live, &owner, &page_id, &session_id);
                let fut = async { act(&driver, req, &clock).await.map(|_| ()) };
                tokio::pin!(fut);
                drive_call(fut).await.expect_err("expected selector_invalid")
            }
            InvalidOrXpathCase::AttemptInvalidSelectOption => {
                let mut req = click_request(timeout, &live, &owner, &page_id, &session_id);
                req.operation = "locator.select_option";
                req.action = Action::SelectOption(vec![SelectOption {
                    value: Some("b".to_owned()),
                    label: None,
                    index: None,
                }]);
                let fut = async { act(&driver, req, &clock).await.map(|_| ()) };
                tokio::pin!(fut);
                drive_call(fut).await.expect_err("expected selector_invalid")
            }
            InvalidOrXpathCase::WaitInvalid => {
                let wait = super::Wait {
                    operation: "locator.wait_for",
                    locator: crate::locator::LocatorRef::plain("#target"),
                    awaited: super::Awaited::State(goodfetch_protocol::page::waits::ElementState::Visible),
                    window: Some(make_window()),
                    form: Form::Catalog,
                    owner: &owner,
                    test_id_attribute: goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
                };
                let fut = async { super::wait(&driver, wait, &clock).await.map(|_| ()) };
                tokio::pin!(fut);
                drive_call(fut).await.expect_err("expected selector_invalid")
            }
            InvalidOrXpathCase::CaptureMainInvalid => {
                let req = super::CaptureRequest {
                    operation: "locator.evaluate",
                    locator: crate::locator::LocatorRef::plain("#target"),
                    window: make_window(),
                    form: Form::Catalog,
                    owner: &owner,
                    test_id_attribute: goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
                };
                let fut = async { super::capture_for_evaluate(&driver, &req, &clock).await.map(|_| ()) };
                tokio::pin!(fut);
                drive_call(fut).await.expect_err("expected selector_invalid")
            }
            InvalidOrXpathCase::CaptureFrameInvalid => {
                let frame_loc = FrameLocator::new(page_id.clone(), Some("#same")).locator("#target");
                let req = super::CaptureRequest {
                    operation: "locator.evaluate",
                    locator: crate::locator::LocatorRef::of(&frame_loc),
                    window: make_window(),
                    form: Form::Catalog,
                    owner: &owner,
                    test_id_attribute: goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
                };
                let fut = async { super::capture_for_evaluate(&driver, &req, &clock).await.map(|_| ()) };
                tokio::pin!(fut);
                drive_call(fut).await.expect_err("expected selector_invalid")
            }
            InvalidOrXpathCase::CheckNowInvalid => {
                let fut = async {
                    super::count(
                        &owner,
                        "locator.count",
                        crate::locator::LocatorRef::plain("#target"),
                        goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
                    )
                    .await
                    .map(|_| ())
                };
                tokio::pin!(fut);
                drive_call(fut).await.expect_err("expected selector_invalid")
            }
            InvalidOrXpathCase::DragInvalid => {
                let mut req = click_request(timeout, &live, &owner, &page_id, &session_id);
                req.operation = "locator.drag_to";
                req.action = Action::DragTo(Locator {
                    page_id: page_id.clone(),
                    selector: "#drop".to_owned(),
                    by: None,
                    steps: Vec::new(),
                    frames: Vec::new(),
                });
                let fut = async { act(&driver, req, &clock).await.map(|_| ()) };
                tokio::pin!(fut);
                drive_call(fut).await.expect_err("expected selector_invalid")
            }
        };

        let expected_code = if matches!(case, InvalidOrXpathCase::AttemptPureXpathMissing) {
            "deadline_exceeded"
        } else {
            "invalid_params"
        };
        assert_eq!(err.code(), expected_code, "case={case:?}: {err:?}");
        assert!(
            CdpPage::of(&driver).main_closed_roots_dirty(),
            "case={case:?} must dirty ClosedShadowCache when dom_mutated is true"
        );
        assert_eq!(
            driver.session_closed_shadow_presence(None),
            None,
            "case={case:?} must evict cached closed-shadow presence"
        );
        assert_eq!(
            get_doc_after_check, 0,
            "case={case:?} must not run wasted DOM.getDocument after check"
        );

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

#[derive(Clone, Copy, Debug)]
enum RecheckFailClosedCase {
    CheckNowCountSyncErr,
    CheckNowIsVisibleSyncErr,
    CheckNowCountWorldGone,
    CollectEvalAllSyncErr,
    CollectEvalAllWorldGone,
    CollectEvalAllFrameInitialSyncErr,
    CollectEvalAllFrameRecheckSyncErr,
    CollectEvalAllFrameWorldGone,
    MatchingFramesSyncErr,
    MatchingFramesWorldGone,
}

/// R5 S1, S2, S4 regression: `check_now`, `collect_for_evaluate_all`,
/// `collect_for_evaluate_all_in_frame`, and `frames::matching_frames` must fail
/// closed (`internal_error`) on closed-shadow sync failure, drop stale
/// `eval_handle`s on error, and never return stale observations or dropped
/// handles when recheck hits `WorldGone`.
#[rstest::rstest]
#[case::check_now_count_sync_err(RecheckFailClosedCase::CheckNowCountSyncErr)]
#[case::check_now_is_visible_sync_err(RecheckFailClosedCase::CheckNowIsVisibleSyncErr)]
#[case::check_now_count_world_gone(RecheckFailClosedCase::CheckNowCountWorldGone)]
#[case::collect_eval_all_sync_err(RecheckFailClosedCase::CollectEvalAllSyncErr)]
#[case::collect_eval_all_world_gone(RecheckFailClosedCase::CollectEvalAllWorldGone)]
#[case::collect_eval_all_frame_initial_sync_err(
    RecheckFailClosedCase::CollectEvalAllFrameInitialSyncErr
)]
#[case::collect_eval_all_frame_recheck_sync_err(
    RecheckFailClosedCase::CollectEvalAllFrameRecheckSyncErr
)]
#[case::collect_eval_all_frame_world_gone(RecheckFailClosedCase::CollectEvalAllFrameWorldGone)]
#[case::matching_frames_sync_err(RecheckFailClosedCase::MatchingFramesSyncErr)]
#[case::matching_frames_world_gone(RecheckFailClosedCase::MatchingFramesWorldGone)]
fn check_now_and_collect_eval_fail_closed_on_recheck_sync_failure_and_world_gone(
    #[case] case: RecheckFailClosedCase,
) {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, _page_id, _session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);

        if matches!(
            case,
            RecheckFailClosedCase::CheckNowCountSyncErr
                | RecheckFailClosedCase::CheckNowIsVisibleSyncErr
                | RecheckFailClosedCase::CheckNowCountWorldGone
                | RecheckFailClosedCase::CollectEvalAllSyncErr
                | RecheckFailClosedCase::CollectEvalAllWorldGone
        ) {
            warm_closed_roots_cache(
                &driver,
                &owner,
                &mut played,
                &mut engine,
                &mut connection,
                &[100],
            )
            .await;
        }

        let mut get_doc_calls = 0usize;
        let mut check_calls = 0usize;
        let mut dropped_handles: Vec<u64> = Vec::new();
        let cdp = CdpPage::of(&driver);
        let main_session = crate::cdp::TargetSession(replay::SESSION.to_owned());

        let is_sync_err = matches!(
            case,
            RecheckFailClosedCase::CheckNowCountSyncErr
                | RecheckFailClosedCase::CheckNowIsVisibleSyncErr
                | RecheckFailClosedCase::CollectEvalAllSyncErr
                | RecheckFailClosedCase::CollectEvalAllFrameInitialSyncErr
                | RecheckFailClosedCase::CollectEvalAllFrameRecheckSyncErr
                | RecheckFailClosedCase::MatchingFramesSyncErr
        );
        let is_frame_case = matches!(
            case,
            RecheckFailClosedCase::CollectEvalAllFrameInitialSyncErr
                | RecheckFailClosedCase::CollectEvalAllFrameRecheckSyncErr
                | RecheckFailClosedCase::CollectEvalAllFrameWorldGone
                | RecheckFailClosedCase::MatchingFramesSyncErr
                | RecheckFailClosedCase::MatchingFramesWorldGone
        );

        let mut run_script = async |fut: std::pin::Pin<&mut dyn std::future::Future<Output = Result<String, CallError>>>| {
            let mut fut = fut;
            loop {
                tokio::select! {
                    biased;
                    res = &mut fut => return res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                let ctx = if command["params"]["frameId"].as_str() == Some("frame-1") { 11 } else { 1 };
                                played.send(&[replay::answer(&command, json!({ "executionContextId": ctx }))]).await;
                            }
                            "Runtime.evaluate" => {
                                let obj = if command["params"]["contextId"].as_i64() == Some(11) { "guard-frame-1" } else { "guard-1" };
                                played.send(&[replay::answer(&command, json!({ "result": { "type": "object", "objectId": obj } }))]).await;
                            }
                            "DOM.getDocument" => {
                                get_doc_calls += 1;
                                let should_fail = match case {
                                    RecheckFailClosedCase::CollectEvalAllFrameInitialSyncErr => get_doc_calls == 1,
                                    _ if is_sync_err && is_frame_case => get_doc_calls == 2,
                                    _ if is_sync_err => get_doc_calls == 1,
                                    _ => false,
                                };
                                if should_fail {
                                    played.send(&[json!({
                                        "id": command["id"],
                                        "sessionId": replay::SESSION,
                                        "error": { "code": -32000, "message": "getDocument failed" }
                                    })]).await;
                                    continue;
                                }
                                let dom = if is_frame_case {
                                    child_frame_closed_root_dom("frame-1", &[100])
                                } else {
                                    closed_root_dom(&[100])
                                };
                                played.send(&[replay::answer(&command, dom)]).await;
                            }
                            "DOM.resolveNode" => {
                                let bid = command["params"]["backendNodeId"].as_i64().unwrap_or(0);
                                played.send(&[replay::answer(
                                    &command,
                                    json!({ "object": { "type": "object", "objectId": format!("closed-{bid}") } }),
                                )]).await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("dropEvalTarget") {
                                    if let Some(h) = command["params"]["arguments"][0]["value"].as_u64() {
                                        dropped_handles.push(h);
                                    }
                                    played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                } else if func.contains("this.check(") {
                                    check_calls += 1;
                                    if check_calls >= 2 && !is_sync_err {
                                        played.send(&[json!({
                                            "id": command["id"],
                                            "sessionId": replay::SESSION,
                                            "error": { "code": -32000, "message": "Cannot find context with specified id" }
                                        })]).await;
                                        continue;
                                    }
                                    let val = match case {
                                        RecheckFailClosedCase::CheckNowCountSyncErr
                                        | RecheckFailClosedCase::CheckNowCountWorldGone
                                        | RecheckFailClosedCase::MatchingFramesSyncErr
                                        | RecheckFailClosedCase::MatchingFramesWorldGone => {
                                            json!({ "state": "count", "count": 1, "dom_mutated": true })
                                        }
                                        RecheckFailClosedCase::CheckNowIsVisibleSyncErr => {
                                            json!({ "state": "answer", "value": true, "dom_mutated": true })
                                        }
                                        RecheckFailClosedCase::CollectEvalAllSyncErr
                                        | RecheckFailClosedCase::CollectEvalAllWorldGone
                                        | RecheckFailClosedCase::CollectEvalAllFrameInitialSyncErr
                                        | RecheckFailClosedCase::CollectEvalAllFrameRecheckSyncErr
                                        | RecheckFailClosedCase::CollectEvalAllFrameWorldGone => {
                                            json!({ "state": "captured_all", "eval_handle": 77, "count": 1, "dom_mutated": true })
                                        }
                                    };
                                    played.send(&[replay::answer(&command, json!({
                                        "result": { "type": "object", "value": val }
                                    }))]).await;
                                } else {
                                    played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                }
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        let result = match case {
            RecheckFailClosedCase::CheckNowCountSyncErr
            | RecheckFailClosedCase::CheckNowCountWorldGone => {
                let fut = async {
                    super::count(
                        &owner,
                        "locator.count",
                        crate::locator::LocatorRef::plain("#target"),
                        goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
                    )
                    .await
                    .map(|n| format!("count:{n}"))
                };
                tokio::pin!(fut);
                run_script(fut).await
            }
            RecheckFailClosedCase::CheckNowIsVisibleSyncErr => {
                let fut = async {
                    super::ask(
                        &owner,
                        "locator.is_visible",
                        crate::locator::LocatorRef::plain("#target"),
                        goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
                        Form::Catalog,
                        super::Question::IsVisible,
                    )
                    .await
                    .map(|b| format!("visible:{b}"))
                };
                tokio::pin!(fut);
                run_script(fut).await
            }
            RecheckFailClosedCase::CollectEvalAllSyncErr
            | RecheckFailClosedCase::CollectEvalAllWorldGone => {
                let fut = async {
                    let reads = owner.reads().await?;
                    super::collect_for_evaluate_all(
                        &driver,
                        &reads,
                        "locator.evaluate_all",
                        crate::locator::LocatorRef::plain("#target"),
                        goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
                    )
                    .await
                    .map(|opt| if opt.is_some() { "some".to_owned() } else { "none".to_owned() })
                };
                tokio::pin!(fut);
                run_script(fut).await
            }
            RecheckFailClosedCase::CollectEvalAllFrameInitialSyncErr
            | RecheckFailClosedCase::CollectEvalAllFrameRecheckSyncErr
            | RecheckFailClosedCase::CollectEvalAllFrameWorldGone => {
                let fut = async {
                    let reads = owner.reads().await?;
                    super::frames::collect_for_evaluate_all_in_frame(
                        &driver,
                        &reads,
                        super::frames::FrameEvalAllRequest {
                            session: &main_session,
                            frame_id: "frame-1",
                            operation: "locator.evaluate_all",
                            locator: crate::locator::LocatorRef::plain("#target"),
                            test_id_attribute: goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
                            sync_mode: crate::cdp::SyncMode::Cached,
                        },
                    )
                    .await
                    .map(|cap| match cap {
                        super::frames::FrameEvalAllCapture::Captured(_) => "captured".to_owned(),
                        super::frames::FrameEvalAllCapture::NoClosedRoots => "no_closed".to_owned(),
                        super::frames::FrameEvalAllCapture::FrameGone => "frame_gone".to_owned(),
                    })
                };
                tokio::pin!(fut);
                run_script(fut).await
            }
            RecheckFailClosedCase::MatchingFramesSyncErr
            | RecheckFailClosedCase::MatchingFramesWorldGone => {
                let fut = async {
                    let reads = owner.reads().await?;
                    let target = crate::cdp::ChildFrameTarget {
                        session: main_session.clone(),
                        frame_id: "frame-1".to_owned(),
                        owner_chain: Vec::new(),
                    };
                    super::frames::matching_frames(
                        &cdp,
                        &reads,
                        &[target],
                        crate::locator::LocatorRef::plain("#target"),
                        goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
                        "locator.count",
                        crate::cdp::SyncMode::Cached,
                    )
                    .await
                    .map(|v| format!("matched:{}", v.len()))
                };
                tokio::pin!(fut);
                run_script(fut).await
            }
        };

        if is_sync_err {
            let err = result.expect_err("sync failure must fail closed with internal_error");
            assert_eq!(err.code(), "internal_error", "case={case:?}: {err:?}");
            if matches!(
                case,
                RecheckFailClosedCase::CollectEvalAllSyncErr
                    | RecheckFailClosedCase::CollectEvalAllFrameRecheckSyncErr
            ) {
                assert_eq!(
                    dropped_handles,
                    vec![77],
                    "stale eval_handle must be dropped on recheck sync failure"
                );
            }
        } else {
            let val = result.expect("WorldGone on recheck must degrade cleanly, not return dropped handle");
            match case {
                RecheckFailClosedCase::CheckNowCountWorldGone => assert_eq!(val, "count:0"),
                RecheckFailClosedCase::CollectEvalAllWorldGone => {
                    assert_eq!(val, "none", "must not return already-dropped eval_handle");
                    assert_eq!(dropped_handles, vec![77]);
                }
                RecheckFailClosedCase::CollectEvalAllFrameWorldGone => {
                    assert_eq!(val, "frame_gone", "must not return already-dropped eval_handle");
                    assert_eq!(dropped_handles, vec![77]);
                }
                RecheckFailClosedCase::MatchingFramesWorldGone => {
                    assert_eq!(val, "matched:0", "gone frame must not emit stale count");
                }
                _ => unreachable!(),
            }
        }

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

#[derive(Clone, Copy, Debug)]
enum RetrySleepPath {
    MainAttempt,
    DragSource,
    MainCapture,
    FrameCapture,
}

/// R5 Note S2 regression: under sustained `DOM.getDocument` failure and
/// `Clock::paused` with `timeout = 100 ms`, every retry loop (`guard::attempt`,
/// `drag::run`, and main/frame `capture_for_evaluate`) must sleep `RECHECK`
/// (`20 ms`) instead of spinning at 0 ms, bounding total `DOM.getDocument`
/// commands to `<= 10`.
#[rstest::rstest]
#[case::main_attempt(RetrySleepPath::MainAttempt)]
#[case::drag_source(RetrySleepPath::DragSource)]
#[case::main_capture(RetrySleepPath::MainCapture)]
#[case::frame_capture(RetrySleepPath::FrameCapture)]
fn retry_sleep_bounds_cdp_commands_under_sustained_sync_failure(#[case] path: RetrySleepPath) {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);

        if !matches!(path, RetrySleepPath::FrameCapture) {
            warm_closed_roots_cache(
                &driver,
                &owner,
                &mut played,
                &mut engine,
                &mut connection,
                &[100],
            )
            .await;
        }

        let timeout = Duration::from_millis(100);
        let mut get_doc_calls = 0usize;
        let mut parent_resolved = false;

        let mut drive_loop = async |fut: std::pin::Pin<&mut dyn std::future::Future<Output = Result<(), CallError>>>| {
            let mut fut = fut;
            loop {
                tokio::select! {
                    biased;
                    res = &mut fut => return res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                let ctx = if command["params"]["frameId"].as_str() == Some("frame-1") { 11 } else { 1 };
                                played.send(&[replay::answer(&command, json!({ "executionContextId": ctx }))]).await;
                            }
                            "Runtime.evaluate" => {
                                let obj = if command["params"]["contextId"].as_i64() == Some(11) { "guard-frame-1" } else { "guard-1" };
                                played.send(&[replay::answer(&command, json!({ "result": { "type": "object", "objectId": obj } }))]).await;
                            }
                            "DOM.describeNode" => {
                                played.send(&[replay::answer(&command, frame_owner_node("frame-1"))]).await;
                            }
                            "DOM.getDocument" => {
                                if matches!(path, RetrySleepPath::FrameCapture) && !parent_resolved {
                                    // Let parent frame owner resolution succeed once so child-frame
                                    // capture retries execute under sustained child DOM.getDocument failure.
                                    parent_resolved = true;
                                    played.send(&[replay::answer(&command, child_frame_closed_root_dom("frame-1", &[]))]).await;
                                    continue;
                                }
                                get_doc_calls += 1;
                                played.send(&[json!({
                                    "id": command["id"],
                                    "sessionId": replay::SESSION,
                                    "error": { "code": -32000, "message": "sustained getDocument error" }
                                })]).await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.resolve(") {
                                    played.send(&[replay::answer(&command, json!({
                                        "result": { "type": "object", "subtype": "node", "objectId": "owner-frame-1" }
                                    }))]).await;
                                } else if func.contains("this.disarm()") {
                                    played.send(&[replay::answer(&command, json!({
                                        "result": { "type": "object", "value": { "state": "landed" } }
                                    }))]).await;
                                } else if func.contains("this.check(") {
                                    let val = match path {
                                        RetrySleepPath::MainAttempt | RetrySleepPath::DragSource => json!({
                                            "state": "armed",
                                            "x": 40.0,
                                            "y": 20.0,
                                            "width": 300.0,
                                            "height": 200.0,
                                            "forced": false,
                                            "dom_mutated": true,
                                        }),
                                        RetrySleepPath::MainCapture | RetrySleepPath::FrameCapture => json!({
                                            "state": "captured",
                                            "eval_handle": 1,
                                            "dom_mutated": true,
                                        }),
                                    };
                                    played.send(&[replay::answer(&command, json!({
                                        "result": { "type": "object", "value": val }
                                    }))]).await;
                                } else {
                                    played.send(&[replay::answer(&command, json!({ "result": { "type": "undefined" } }))]).await;
                                }
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        let make_window = || Window {
            limit: SettingLimit {
                key: "timeout.action".to_owned(),
                value: json!(100),
                layer: SettingsLayer::Run,
                origin: None,
            },
            duration: timeout,
            spent: Duration::ZERO,
            progress: Some(live.run.progress.clone()),
        };

        let err = match path {
            RetrySleepPath::MainAttempt => {
                let req = click_request(timeout, &live, &owner, &page_id, &session_id);
                let fut = async { act(&driver, req, &clock).await.map(|_| ()) };
                tokio::pin!(fut);
                drive_loop(fut).await.expect_err("expected deadline_exceeded")
            }
            RetrySleepPath::DragSource => {
                let mut req = click_request(timeout, &live, &owner, &page_id, &session_id);
                req.operation = "locator.drag_to";
                req.action = Action::DragTo(Locator {
                    page_id: page_id.clone(),
                    selector: "#drop".to_owned(),
                    by: None,
                    steps: Vec::new(),
                    frames: Vec::new(),
                });
                let fut = async { act(&driver, req, &clock).await.map(|_| ()) };
                tokio::pin!(fut);
                drive_loop(fut).await.expect_err("expected deadline_exceeded")
            }
            RetrySleepPath::MainCapture => {
                let req = super::CaptureRequest {
                    operation: "locator.evaluate",
                    locator: crate::locator::LocatorRef::plain("#target"),
                    window: make_window(),
                    form: Form::Catalog,
                    owner: &owner,
                    test_id_attribute: goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
                };
                let fut = async { super::capture_for_evaluate(&driver, &req, &clock).await.map(|_| ()) };
                tokio::pin!(fut);
                drive_loop(fut).await.expect_err("expected deadline_exceeded")
            }
            RetrySleepPath::FrameCapture => {
                let frame_loc = FrameLocator::new(page_id.clone(), Some("#same")).locator("#target");
                let req = super::CaptureRequest {
                    operation: "locator.evaluate",
                    locator: crate::locator::LocatorRef::of(&frame_loc),
                    window: make_window(),
                    form: Form::Catalog,
                    owner: &owner,
                    test_id_attribute: goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
                };
                let fut = async { super::capture_for_evaluate(&driver, &req, &clock).await.map(|_| ()) };
                tokio::pin!(fut);
                drive_loop(fut).await.expect_err("expected deadline_exceeded")
            }
        };

        assert_eq!(err.code(), "deadline_exceeded", "path={path:?}: {err:?}");
        assert!(
            get_doc_calls <= 10,
            "path={path:?} must bound DOM.getDocument calls via RECHECK sleep, got {get_doc_calls}"
        );

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// Runs a secret `FillSecret` or `PressSequentiallySecret` guard action with
/// `human_input` enabled against a scripted page, returning dispatched
/// `Input.insertText` payloads, `Input.dispatchKeyEvent` `(type, key)` pairs,
/// whether any `Runtime.callFunctionOn` carried `secret_value`, elapsed paused
/// time, and the next click offsets drawn from the `PageHumanInput` RNG.
async fn run_secret_typing_under_human_input(
    secret_value: &str,
    press_sequentially: bool,
    seed: u64,
    timeout: Duration,
) -> (
    Vec<String>,
    Vec<(String, String)>,
    bool,
    Duration,
    [[f64; 2]; 5],
) {
    let clock = Clock::paused(SystemTime::UNIX_EPOCH);
    let env = TestEnv::new();
    let mut settings = serde_json::Map::new();
    settings.insert(
        "secrets".to_owned(),
        json!({
            "placeholders": {
                "site_pw": {
                    "reference": "env:TEST_SECRET_PW",
                    "domains": ["example.test"]
                }
            }
        }),
    );
    let environment = std::collections::BTreeMap::from([(
        std::ffi::OsString::from("TEST_SECRET_PW"),
        std::ffi::OsString::from(secret_value),
    )]);
    let (live, mut engine): (LiveRun, Served) =
        LiveRun::start_with_settings_and_env(&env, settings, environment).await;
    let (driver, mut played, mut connection) = played_page();
    let metrics = Metrics::default();
    let (session_tasks, owner, _state, page_id, session_id) =
        start_guard_owner_with_state(&driver, &live, &metrics);
    let resolved_settings = live.run.identity.settings().map(|s| s.resolved().clone());
    let bound = crate::placeholders::BoundSecret::bind(
        crate::placeholders::BindRun {
            run: &live.run.identity,
            engine: &live.run.engine,
            keys: &live.run.keys,
        },
        resolved_settings.as_ref(),
        "site_pw",
        &crate::code_sources::CodeSources::default(),
    )
    .expect("bind site_pw placeholder");

    let input = test_human_input(seed);
    let (operation, action) = if press_sequentially {
        (
            "locator.press_sequentially",
            Action::PressSequentiallySecret {
                bound: Box::new(bound),
                delay: Duration::ZERO,
            },
        )
    } else {
        ("locator.fill", Action::FillSecret(Box::new(bound)))
    };
    assert_eq!(action.commands(true), Row::ActionHumanTypingCommands);
    assert_eq!(
        action.commands(false),
        if press_sequentially {
            Row::ActionPressCommands
        } else {
            Row::ActionFillCommands
        }
    );
    let mut request = click_request(timeout, &live, &owner, &page_id, &session_id);
    request.operation = operation;
    request.locator = crate::locator::LocatorRef::plain("#password");
    request.action = action;
    request.human_input = Some(input.clone());

    let started = clock.now();
    let mut inserted_texts: Vec<String> = Vec::new();
    let mut key_events: Vec<(String, String)> = Vec::new();
    let mut leaked_in_call_fn = false;

    let outcome = {
        let fut = act(&driver, request, &clock);
        tokio::pin!(fut);
        loop {
            tokio::select! {
                biased;
                res = &mut fut => break res,
                () = &mut engine => panic!("engine ended early"),
                () = &mut connection => panic!("connection ended early"),
                command = played.command() => {
                    let reply = match command["method"].as_str().unwrap_or_default() {
                        "Page.createIsolatedWorld" => {
                            replay::answer(&command, json!({ "executionContextId": 1 }))
                        }
                        "Runtime.evaluate" => {
                            replay::answer(&command, json!({ "result": { "type": "object", "objectId": "guard-1" } }))
                        }
                        "Runtime.callFunctionOn" => {
                            let serialized = command.to_string();
                            if serialized.contains(secret_value) {
                                leaked_in_call_fn = true;
                            }
                            let func = command["params"]["functionDeclaration"].as_str().unwrap_or_default();
                            if func.contains("this.check(") {
                                replay::answer(&command, json!({
                                    "result": {
                                        "type": "object",
                                        "value": {
                                            "state": "focused",
                                            "set_value": false,
                                            "password": true,
                                            "frame_url": "https://example.test/login"
                                        }
                                    }
                                }))
                            } else {
                                replay::answer(&command, json!({ "result": { "type": "boolean", "value": true } }))
                            }
                        }
                        "Input.insertText" => {
                            inserted_texts.push(
                                command["params"]["text"].as_str().unwrap_or_default().to_owned(),
                            );
                            replay::answer(&command, json!({}))
                        }
                        "Input.dispatchKeyEvent" => {
                            let kind = command["params"]["type"].as_str().unwrap_or_default().to_owned();
                            let key = command["params"]["key"].as_str().unwrap_or_default().to_owned();
                            key_events.push((kind, key));
                            replay::answer(&command, json!({}))
                        }
                        _ => replay::answer(&command, json!({})),
                    };
                    played.send(&[reply]).await;
                }
            }
        }
    };
    let elapsed = clock.now().saturating_duration_since(started);
    assert!(outcome.is_ok(), "{outcome:?}");
    let next_offsets = input.click_offsets().await;

    let work = driver.work().clone();
    session_tasks.cancel();
    session_tasks.stop().await;
    drop((owner, live, driver, played));
    tokio::join!(engine, connection);
    assert_eq!(work.read(Row::CdpPendingOrphans), 0);

    (
        inserted_texts,
        key_events,
        leaked_in_call_fn,
        elapsed,
        next_offsets,
    )
}

/// Drives `human::fill` over a scripted CDP connection using a paused clock,
/// returning dispatched `Input.dispatchKeyEvent` `(type, key)` pairs, the
/// `verifyFill` argument values sent via `Runtime.callFunctionOn`, and any
/// `Input.insertText` fallback payloads.
async fn run_human_fill_scripted(
    seed: u64,
    value: &str,
    verify_returns: bool,
    budget: Duration,
) -> (Vec<(String, String)>, Vec<serde_json::Value>, Vec<String>) {
    let (driver, mut played, mut connection, mut turn, _order) =
        scripted_turn("locator.fill").await;
    let input = test_human_input(seed);
    let clock = Clock::paused(SystemTime::UNIX_EPOCH);
    let end = clock.now() + budget;

    let mut key_events: Vec<(String, String)> = Vec::new();
    let mut verify_args: Vec<serde_json::Value> = Vec::new();
    let mut inserted_texts: Vec<String> = Vec::new();

    let outcome = {
        let action = human::fill(&mut turn, &input, value, (&clock, end));
        tokio::pin!(action);
        loop {
            tokio::select! {
                biased;
                res = &mut action => break res,
                () = &mut connection => panic!("scripted page connection ended early"),
                command = played.command() => {
                    let reply = match command["method"].as_str().unwrap_or_default() {
                        "Input.dispatchKeyEvent" => {
                            let kind = command["params"]["type"].as_str().unwrap().to_owned();
                            let key = command["params"]["key"].as_str().unwrap().to_owned();
                            key_events.push((kind, key));
                            json!({})
                        }
                        "Input.insertText" => {
                            inserted_texts.push(
                                command["params"]["text"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .to_owned(),
                            );
                            json!({})
                        }
                        "Page.createIsolatedWorld" => json!({ "executionContextId": 1 }),
                        "Runtime.callFunctionOn" => {
                            let func = command["params"]["functionDeclaration"]
                                .as_str()
                                .unwrap_or_default();
                            if func.contains("verifyFill") {
                                verify_args.push(command["params"]["arguments"][0]["value"].clone());
                            }
                            json!({ "result": { "type": "boolean", "value": verify_returns } })
                        }
                        _ => json!({}),
                    };
                    played.send(&[replay::answer(&command, reply)]).await;
                }
            }
        }
    };
    assert!(outcome.is_ok(), "{outcome:?}");

    let work = driver.work().clone();
    drop((turn, driver, played));
    connection.await;
    assert_eq!(work.read(Row::CdpPendingOrphans), 0);

    (key_events, verify_args, inserted_texts)
}

/// With a deterministic slip seed, `human::fill` emits neighbouring-key slips
/// corrected by `Backspace` and then calls `verifyFill`: when `verifyFill`
/// returns `true`, no `Input.insertText` fallback is sent; when `verifyFill`
/// returns `false`, the guard restores the exact requested text via one
/// `Input.insertText` (#1022).
///
/// Covers: `story:8-44`, `setting:stealth.human_input`
#[test]
fn human_fill_corrects_slips_and_restores_via_insert_text_only_when_verify_fill_fails() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let value = "the quick brown fox jumps over the lazy dog 42";
        let budget = Duration::from_millis(500);

        let (keys_ok, verify_ok, inserted_ok) =
            run_human_fill_scripted(7, value, true, budget).await;
        let backspace_downs = keys_ok
            .iter()
            .filter(|(kind, key)| (kind == "keyDown" || kind == "rawKeyDown") && key == "Backspace")
            .count();
        let backspace_ups = keys_ok
            .iter()
            .filter(|(kind, key)| kind == "keyUp" && key == "Backspace")
            .count();
        assert!(
            backspace_downs >= 1 && backspace_downs == backspace_ups,
            "expected paired Backspace slip corrections, got {keys_ok:?}"
        );
        let mut replayed = String::new();
        for (kind, key) in &keys_ok {
            if kind == "keyDown" || kind == "rawKeyDown" {
                if key == "Backspace" {
                    replayed.pop();
                } else {
                    replayed.push_str(key);
                }
            }
        }
        assert_eq!(replayed, value);
        assert_eq!(verify_ok, vec![json!(value)]);
        assert!(
            inserted_ok.is_empty(),
            "verifyFill -> true must send no Input.insertText: {inserted_ok:?}"
        );

        let (keys_restore, verify_restore, inserted_restore) =
            run_human_fill_scripted(7, value, false, budget).await;
        assert!(
            keys_restore.iter().any(
                |(kind, key)| (kind == "keyDown" || kind == "rawKeyDown") && key == "Backspace"
            ),
            "expected Backspace slip correction before verifyFill restore: {keys_restore:?}"
        );
        assert_eq!(verify_restore, vec![json!(value)]);
        assert_eq!(inserted_restore, vec![value.to_owned()]);
    });
}

/// A Secret placeholder typed through `fill` under `stealth.human_input`
/// resolves at interception, reaches the field exactly once, never sends the
/// secret value to `verifyFill`, and feeds only the placeholder (`%site_pw%`)
/// to the typing model so the model's RNG state and pacing are completely
/// independent of the secret's characters or length (ADR 0092, #1022).
///
/// Covers: `story:8-44`, `setting:stealth.human_input`
#[test]
fn human_fill_secret_feeds_only_placeholder_to_typing_model_and_inserts_once() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let timeout = Duration::from_secs(10);
        let short_secret = "alpha-11";
        let long_secret = "alpha-alpha-alpha-alpha-alpha-9999";

        let (short_ins, short_keys, short_leaked, short_elapsed, short_offsets) =
            run_secret_typing_under_human_input(short_secret, false, 7, timeout).await;
        let (long_ins, long_keys, long_leaked, long_elapsed, long_offsets) =
            run_secret_typing_under_human_input(long_secret, false, 7, timeout).await;

        // Secret reaches the field exactly once via `Input.insertText`, with zero
        // secret keystrokes or `Runtime.callFunctionOn` secret verification calls.
        assert_eq!(short_ins, vec![short_secret.to_owned()]);
        assert_eq!(long_ins, vec![long_secret.to_owned()]);
        assert!(
            short_keys.is_empty(),
            "secret fill must not type secret chars via key events: {short_keys:?}"
        );
        assert!(
            long_keys.is_empty(),
            "secret fill must not type secret chars via key events: {long_keys:?}"
        );
        assert!(
            !short_leaked,
            "secret must never be passed to Runtime.callFunctionOn"
        );
        assert!(
            !long_leaked,
            "secret must never be passed to Runtime.callFunctionOn"
        );

        // Typing model's RNG state and pacing depend ONLY on `%site_pw%`, never
        // on the secret value or its length.
        let reference = test_human_input(7);
        let _ = reference.typing("%site_pw%", timeout).await;
        let expected_offsets = reference.click_offsets().await;
        assert_eq!(short_offsets, expected_offsets);
        assert_eq!(long_offsets, expected_offsets);
        assert_eq!(short_elapsed, long_elapsed);
        assert!(short_elapsed <= timeout);
    });
}

/// A Secret placeholder typed through `press_sequentially` under
/// `stealth.human_input` feeds only the placeholder (`%site_pw%`) to the typing
/// model and dispatches the resolved secret cleanly without neighbouring-key
/// slips on the secret value (ADR 0092, #1022).
///
/// Covers: `story:8-44`, `setting:stealth.human_input`
#[test]
fn human_press_sequentially_secret_feeds_only_placeholder_to_typing_model() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let timeout = Duration::from_secs(10);
        let secret = "alpha12312alpha12312alpha12312alpha1";

        let (inserted, keys, leaked, elapsed, offsets) =
            run_secret_typing_under_human_input(secret, true, 7, timeout).await;

        assert!(
            !leaked,
            "secret must never be passed to Runtime.callFunctionOn"
        );
        assert!(
            inserted.is_empty(),
            "ASCII secret press_sequentially uses key events: {inserted:?}"
        );
        assert!(
            !keys.iter().any(|(_, k)| k == "Backspace"),
            "secret press_sequentially must never slip on secret characters: {keys:?}"
        );
        let typed_downs: String = keys
            .iter()
            .filter(|(kind, _)| kind == "keyDown" || kind == "rawKeyDown")
            .map(|(_, k)| k.as_str())
            .collect();
        assert_eq!(typed_downs, secret);

        // Typing model saw ONLY `%site_pw%`.
        let reference = test_human_input(7);
        let _ = reference.typing("%site_pw%", timeout).await;
        let expected_offsets = reference.click_offsets().await;
        assert_eq!(offsets, expected_offsets);
        assert!(elapsed <= timeout);
    });
}

/// Rejecting a Secret placeholder on a picked input (`<input type="date">`,
/// etc.) must redact the secret as `%{placeholder}%` in the `InvalidParams`
/// error rather than embedding the resolved value verbatim (which bypasses
/// `Scope::Returned` masking for `< 8`-char / `OneTimeCode` secrets; ADR 0092,
/// #1022).
///
/// Covers: `story:8-44`
#[test]
fn fill_secret_picked_input_rejection_redacts_short_secret_as_placeholder() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let short_otp = "948271";
        let mut settings = serde_json::Map::new();
        settings.insert(
            "secrets".to_owned(),
            json!({
                "placeholders": {
                    "otp_code": {
                        "reference": "env:TEST_OTP_CODE",
                        "domains": ["example.test"]
                    }
                }
            }),
        );
        let environment = std::collections::BTreeMap::from([(
            std::ffi::OsString::from("TEST_OTP_CODE"),
            std::ffi::OsString::from(short_otp),
        )]);
        let (live, mut engine): (LiveRun, Served) =
            LiveRun::start_with_settings_and_env(&env, settings, environment).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);
        let resolved_settings = live.run.identity.settings().map(|s| s.resolved().clone());
        let bound = crate::placeholders::BoundSecret::bind(
            crate::placeholders::BindRun {
                run: &live.run.identity,
                engine: &live.run.engine,
                keys: &live.run.keys,
            },
            resolved_settings.as_ref(),
            "otp_code",
            &crate::code_sources::CodeSources::default(),
        )
        .expect("bind otp_code placeholder");

        let mut request = click_request(
            Duration::from_secs(5),
            &live,
            &owner,
            &page_id,
            &session_id,
        );
        request.operation = "locator.fill";
        request.locator = crate::locator::LocatorRef::plain("#date");
        request.action = Action::FillSecret(Box::new(bound));

        let outcome = {
            let fut = act(&driver, request, &clock);
            tokio::pin!(fut);
            loop {
                tokio::select! {
                    biased;
                    res = &mut fut => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let reply = match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                replay::answer(&command, json!({ "executionContextId": 1 }))
                            }
                            "Runtime.evaluate" => {
                                replay::answer(&command, json!({ "result": { "type": "object", "objectId": "guard-1" } }))
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"]
                                    .as_str()
                                    .unwrap_or_default();
                                if func.contains("this.check(") {
                                    replay::answer(&command, json!({
                                        "result": {
                                            "type": "object",
                                            "value": {
                                                "state": "focused",
                                                "set_value": true,
                                                "password": false,
                                                "frame_url": "https://example.test/login"
                                            }
                                        }
                                    }))
                                } else if func.contains("this.setValue(") {
                                    replay::answer(&command, json!({
                                        "result": {
                                            "type": "object",
                                            "value": { "set": false, "gone": false }
                                        }
                                    }))
                                } else {
                                    replay::answer(&command, json!({ "result": { "type": "undefined" } }))
                                }
                            }
                            _ => replay::answer(&command, json!({})),
                        };
                        played.send(&[reply]).await;
                    }
                }
            }
        };

        let err = outcome.expect_err("picked input must reject 6-digit OTP");
        let rendered = format!("{err:?}");
        assert!(
            !rendered.contains(short_otp),
            "picked input error leaked raw 6-digit secret: {rendered}"
        );
        assert!(
            rendered.contains("%otp_code%"),
            "picked input error must show %otp_code%: {rendered}"
        );

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// `human::slip_keydown_indices` counts only strokes dispatched as physical
/// `keydown` events in `press_sequentially` (skipping non-ASCII `insert_text`
/// characters), and `guard::act` arms `check.js` with those exact 0-based
/// `slip_indices` inside the single `this.check(...)` call (zero extra CDP
/// commands; ADR 0035, #1022).
///
/// Covers: `story:8-44`, `setting:stealth.human_input`
#[test]
fn human_press_sequentially_arms_check_with_exact_slip_keydown_indices() {
    use crate::human_input::{KeyKind, Keystroke};

    let step = |kind| Keystroke {
        kind,
        after: Duration::ZERO,
        dwell: Duration::from_millis(60),
        overlap: Duration::ZERO,
    };
    let synthetic = vec![
        step(KeyKind::Character('é')),  // insert_text (no keydown)
        step(KeyKind::Character('8')),  // keydown 0
        step(KeyKind::Character('w')),  // keydown 1 (slip)
        step(KeyKind::Backspace),       // keydown 2
        step(KeyKind::Character('e')),  // keydown 3
        step(KeyKind::Character('\n')), // keydown 4 (Enter)
        step(KeyKind::Character('x')),  // keydown 5 (slip)
        step(KeyKind::Backspace),       // keydown 6
        step(KeyKind::Character('1')),  // keydown 7
    ];
    assert_eq!(human::slip_keydown_indices(&synthetic), vec![1, 5]);
    assert_eq!(
        human::slip_keydown_indices(&[step(KeyKind::Character('a'))]),
        Vec::<usize>::new()
    );

    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let metrics = Metrics::default();
        let (session_tasks, owner, _state, page_id, session_id) =
            start_guard_owner_with_state(&driver, &live, &metrics);

        let text = "the quick brown fox jumps over the lazy dog 42";
        let mut request = click_request(
            Duration::from_millis(500),
            &live,
            &owner,
            &page_id,
            &session_id,
        );
        request.operation = "locator.press_sequentially";
        request.locator = crate::locator::LocatorRef::plain("#field");
        request.action = Action::PressSequentially {
            text: text.to_owned(),
            delay: Duration::ZERO,
        };
        request.human_input = Some(test_human_input(7));

        let mut check_slip_indices: Option<Vec<usize>> = None;
        let mut check_calls = 0usize;
        let mut key_downs: Vec<String> = Vec::new();

        let outcome = {
            let fut = act(&driver, request, &clock);
            tokio::pin!(fut);
            loop {
                tokio::select! {
                    biased;
                    res = &mut fut => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let reply = match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                replay::answer(&command, json!({ "executionContextId": 1 }))
                            }
                            "Runtime.evaluate" => {
                                replay::answer(&command, json!({ "result": { "type": "object", "objectId": "guard-1" } }))
                            }
                            "Runtime.callFunctionOn" => {
                                check_calls += 1;
                                let arg = &command["params"]["arguments"][0]["value"];
                                if let Some(arr) = arg["slip_indices"].as_array() {
                                    check_slip_indices = Some(
                                        arr.iter()
                                            .map(|v| usize::try_from(v.as_u64().unwrap()).unwrap())
                                            .collect(),
                                    );
                                }
                                replay::answer(&command, json!({
                                    "result": {
                                        "type": "object",
                                        "value": {
                                            "state": "focused",
                                            "set_value": false,
                                            "password": false,
                                            "frame_url": "https://example.test/"
                                        }
                                    }
                                }))
                            }
                            "Input.dispatchKeyEvent" => {
                                let kind = command["params"]["type"].as_str().unwrap();
                                if kind == "keyDown" || kind == "rawKeyDown" {
                                    key_downs.push(
                                        command["params"]["key"].as_str().unwrap().to_owned(),
                                    );
                                }
                                replay::answer(&command, json!({}))
                            }
                            _ => replay::answer(&command, json!({})),
                        };
                        played.send(&[reply]).await;
                    }
                }
            }
        };
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(
            check_calls, 1,
            "slip guard must add zero extra Runtime.callFunctionOn commands"
        );
        let armed = check_slip_indices.expect("slip_indices passed inside check.js argument");
        assert!(!armed.is_empty(), "expected at least one slip under seed 7");
        let observed_slips: Vec<usize> = key_downs
            .windows(2)
            .enumerate()
            .filter_map(|(i, pair)| (pair[1] == "Backspace").then_some(i))
            .collect();
        assert_eq!(
            armed, observed_slips,
            "check.js slip_indices must match the exact 0-based keyDown positions before each Backspace"
        );

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// `human::pace_placeholder` caps its pacing budget to leave headroom for the
/// follow-up `insert_text` / `press_each` dispatch instead of consuming 100%
/// of the remaining action deadline (#1022).
#[test]
fn pace_placeholder_leaves_dispatch_headroom_under_tight_deadline() {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let input = test_human_input(7);

        let start_500 = clock.now();
        let end_500 = start_500 + Duration::from_millis(500);
        human::pace_placeholder(&input, "site_pw", (&clock, end_500)).await;
        let elapsed_500 = clock.now().saturating_duration_since(start_500);
        assert!(
            elapsed_500 <= Duration::from_millis(250),
            "pace_placeholder consumed too much of 500ms budget: {elapsed_500:?}"
        );

        let start_80 = clock.now();
        let end_80 = start_80 + Duration::from_millis(80);
        human::pace_placeholder(&input, "site_pw", (&clock, end_80)).await;
        let elapsed_80 = clock.now().saturating_duration_since(start_80);
        assert_eq!(
            elapsed_80,
            Duration::ZERO,
            "pace_placeholder must leave full headroom when remaining <= 100ms"
        );
    });
}

/// `human::is_physical_key` matches `human::resolve_key` exhaustively for
/// every ASCII byte, representative non-ASCII characters, and `Backspace` in
/// both `fill` (`enter_as_key = false`) and `press_sequentially`
/// (`enter_as_key = true`) modes so `slip_keydown_indices` and `resolve_key`
/// cannot drift (#1022).
#[test]
fn physical_key_predicate_matches_resolve_key_exhaustively() {
    use crate::human_input::{KeyKind, Keystroke};

    let assert_mode = |enter_as_key: bool| {
        assert!(human::is_physical_key(KeyKind::Backspace, enter_as_key));
        assert!(
            human::resolve_key(KeyKind::Backspace, enter_as_key)
                .expect("Backspace resolves")
                .is_some()
        );
        for byte in 0u8..=127u8 {
            let ch = char::from(byte);
            let kind = KeyKind::Character(ch);
            let expected = human::is_physical_key(kind, enter_as_key);
            let resolved = human::resolve_key(kind, enter_as_key)
                .unwrap_or_else(|err| panic!("resolve_key failed for {ch:?}: {err:?}"));
            assert_eq!(
                resolved.is_some(),
                expected,
                "drift between is_physical_key and resolve_key for {ch:?} (enter_as_key={enter_as_key})"
            );
        }
        for ch in "é€日🦀".chars() {
            let kind = KeyKind::Character(ch);
            assert!(!human::is_physical_key(kind, enter_as_key));
            assert!(
                human::resolve_key(kind, enter_as_key)
                    .expect("non-ASCII returns Ok(None)")
                    .is_none()
            );
        }
    };
    assert_mode(false);
    assert_mode(true);

    let step = |kind| Keystroke {
        kind,
        after: Duration::ZERO,
        dwell: Duration::from_millis(50),
        overlap: Duration::ZERO,
    };
    let strokes = vec![
        step(KeyKind::Character('\t')),   // control -> insert_text
        step(KeyKind::Character('\x7f')), // DEL -> insert_text
        step(KeyKind::Character('\r')),   // keydown 0 (Enter)
        step(KeyKind::Character('w')),    // keydown 1 (slip)
        step(KeyKind::Backspace),         // keydown 2
        step(KeyKind::Character('q')),    // keydown 3
    ];
    assert_eq!(human::slip_keydown_indices(&strokes), vec![1]);
}

/// `CALL_CHECK_SLIP_GUARD` compiles cleanly via `compact.rs` (preserving its
/// regex literal and switch cases) without growing `GUARD_BUNDLE`, and
/// `GUARD_MARKER` registers every event type `slip_guard.js` relies on in early
/// `window` capture order (#1022).
#[test]
fn slip_guard_compacts_cleanly_and_matches_guard_marker_event_types() {
    use super::check::CALL_CHECK_SLIP_GUARD;
    use crate::cdp::driver::GUARD_MARKER;

    let stub: &str = &CALL_CHECK_SLIP_GUARD;
    assert!(stub.contains("function armSlipGuard("));
    assert!(
        stub.contains("/[^0-9A-Za-z]/g"),
        "compactor must preserve overwrite-mask separator regex verbatim"
    );
    assert!(stub.contains("case\"beforeinput\":"));
    assert!(stub.contains("case\"compositionend\":"));
    assert!(
        !GUARD_BUNDLE.contains("armSlipGuard"),
        "SLIP_GUARD must remain outside GUARD_BUNDLE"
    );
    let required_event_types = [
        "keydown",
        "keyup",
        "beforeinput",
        "input",
        "compositionstart",
        "compositionupdate",
        "compositionend",
        "blur",
    ];
    for event_type in required_event_types {
        let quoted = format!("\"{event_type}\"");
        assert!(
            GUARD_MARKER.contains(&quoted),
            "GUARD_MARKER missing early capture event type {quoted}"
        );
    }
}

/// `ElementState::Enabled` maps onto `Step::Enabled` (`"enabled"`) and
/// `WaitedFor::TARGET_ENABLED`.
#[test]
fn step_waiting_for_enabled_maps_to_target_enabled() {
    use goodfetch_protocol::connection::WaitedFor;
    use goodfetch_protocol::page::waits::ElementState;

    let step = super::check::Step::waiting_for(ElementState::Enabled);

    assert_eq!(
        (step, step.as_str(), step.waited_for()),
        (
            super::check::Step::Enabled,
            "enabled",
            WaitedFor::TARGET_ENABLED
        )
    );
}

/// `guard::wait` with `ElementState::Enabled` sends `action: "enabled"` to
/// `check.js`, keeps polling while `step: "enabled"` is returned, and resolves
/// once `state: "ready"` arrives.
#[test]
fn wait_for_enabled_sends_enabled_action_and_resolves_once_ready() {
    use goodfetch_protocol::page::waits::{ElementState, LOCATOR_WAIT_FOR};

    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let (session_tasks, owner, page_id, _session_id) = start_guard_owner(&driver, &live);
        let locator = Locator::new(page_id, "#save");
        let wait = super::Wait {
            operation: LOCATOR_WAIT_FOR.name,
            locator: crate::locator::LocatorRef::of(&locator),
            awaited: super::Awaited::State(ElementState::Enabled),
            window: Some(Window {
                limit: SettingLimit {
                    key: "timeout.wait".to_owned(),
                    value: json!(1_000),
                    layer: SettingsLayer::Run,
                    origin: None,
                },
                duration: Duration::from_millis(1_000),
                spent: Duration::ZERO,
                progress: None,
            }),
            form: Form::Rust,
            owner: &owner,
            test_id_attribute: goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
        };

        let mut seen_actions: Vec<String> = Vec::new();
        let outcome = {
            let waiting = super::wait(&driver, wait, &clock);
            tokio::pin!(waiting);
            loop {
                tokio::select! {
                    biased;
                    res = &mut waiting => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let reply = match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                replay::answer(&command, json!({ "executionContextId": 1 }))
                            }
                            "Runtime.evaluate" => replay::answer(
                                &command,
                                json!({ "result": { "type": "object", "objectId": "guard-1" } }),
                            ),
                            "DOM.getDocument" => replay::answer(&command, empty_dom_root()),
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"]
                                    .as_str()
                                    .unwrap_or_default();
                                if func.contains("this.check(") {
                                    let action = command["params"]["arguments"][0]["value"]
                                        ["action"]
                                        .as_str()
                                        .unwrap_or_default()
                                        .to_owned();
                                    seen_actions.push(action);
                                    let value = if seen_actions.len() == 1 {
                                        json!({
                                            "state": "waiting",
                                            "step": "enabled",
                                            "observed": "<button id=\"save\" disabled>Save</button> is disabled",
                                        })
                                    } else {
                                        json!({ "state": "ready" })
                                    };
                                    replay::answer(
                                        &command,
                                        json!({ "result": { "type": "object", "value": value } }),
                                    )
                                } else {
                                    replay::answer(
                                        &command,
                                        json!({ "result": { "type": "undefined" } }),
                                    )
                                }
                            }
                            _ => replay::answer(&command, json!({})),
                        };
                        played.send(&[reply]).await;
                    }
                }
            }
        };

        assert_eq!(outcome.unwrap(), super::Waited::State);
        assert_eq!(seen_actions, vec!["enabled", "enabled"]);
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
    });
}

/// When `guard::wait` for `ElementState::Enabled` hits its deadline, it
/// reports `deadline_exceeded` carrying `waited_for: "target_enabled"` if the
/// target stayed disabled, `"target_attached"` if nothing matched, or
/// `target_not_unique` if several elements matched.
#[rstest::rstest]
#[case::still_disabled(
    json!({
        "state": "waiting",
        "step": "enabled",
        "observed": "<button id=\"save\" disabled>Save</button> is disabled",
    }),
    "deadline_exceeded",
    Some("target_enabled"),
)]
#[case::missing_target(
    json!({
        "state": "waiting",
        "step": "attached",
        "observed": "no element matches",
    }),
    "deadline_exceeded",
    Some("target_attached"),
)]
#[case::multiple_matches(
    json!({
        "state": "waiting",
        "step": "unique",
        "observed": "2 elements match",
        "matches": ["<button>A</button>", "<button>B</button>"],
    }),
    "target_not_unique",
    None,
)]
fn wait_for_enabled_reports_typed_deadline_errors(
    #[case] check_value: Value,
    #[case] expected_code: &str,
    #[case] expected_waited_for: Option<&str>,
) {
    use goodfetch_protocol::page::waits::{ElementState, LOCATOR_WAIT_FOR};

    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let (session_tasks, owner, page_id, _session_id) = start_guard_owner(&driver, &live);
        let locator = Locator::new(page_id, "#save");
        let wait = super::Wait {
            operation: LOCATOR_WAIT_FOR.name,
            locator: crate::locator::LocatorRef::of(&locator),
            awaited: super::Awaited::State(ElementState::Enabled),
            window: Some(Window {
                limit: SettingLimit {
                    key: "timeout.wait".to_owned(),
                    value: json!(200),
                    layer: SettingsLayer::Run,
                    origin: None,
                },
                duration: Duration::from_millis(200),
                spent: Duration::ZERO,
                progress: None,
            }),
            form: Form::Rust,
            owner: &owner,
            test_id_attribute: goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
        };

        let mut check_calls = 0usize;
        let outcome = {
            let waiting = super::wait(&driver, wait, &clock);
            tokio::pin!(waiting);
            loop {
                tokio::select! {
                    biased;
                    res = &mut waiting => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    command = played.command() => {
                        let reply = match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                replay::answer(&command, json!({ "executionContextId": 1 }))
                            }
                            "Runtime.evaluate" => replay::answer(
                                &command,
                                json!({ "result": { "type": "object", "objectId": "guard-1" } }),
                            ),
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"]
                                    .as_str()
                                    .unwrap_or_default();
                                if func.contains("this.check(") {
                                    check_calls += 1;
                                    clock.sleep(Duration::from_millis(190)).await;
                                    replay::answer(
                                        &command,
                                        json!({ "result": { "type": "object", "value": check_value } }),
                                    )
                                } else {
                                    replay::answer(
                                        &command,
                                        json!({ "result": { "type": "undefined" } }),
                                    )
                                }
                            }
                            "DOM.getDocument" => replay::answer(&command, empty_dom_root()),
                            _ => replay::answer(&command, json!({})),
                        };
                        played.send(&[reply]).await;
                    }
                }
            }
        };

        let error = outcome.expect_err("expected wait to fail at deadline");
        assert!(check_calls >= 1, "expected at least one check call");
        assert_eq!(error.code(), expected_code, "{error:?}");
        let details = error.details().expect("error details");
        assert_eq!(details["limit"]["key"], json!("timeout.wait"));
        if let Some(waited_for) = expected_waited_for {
            assert_eq!(details["waited_for"], json!(waited_for));
        }
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
    });
}

/// Frame-scoped `guard::wait` recomputes the child-frame check `slice` from
/// `ActionBudget::remaining` after `frames::resolve` completes, so a slow
/// `resolve` never hands `check.js` a stale full slice that lets the grace
/// timer expire with the wrong `waited_for`; and if `resolve` itself exhausts
/// the budget, no child check is started past deadline.
#[test]
fn frames_wait_recomputes_slice_after_slow_resolve() {
    use goodfetch_protocol::page::waits::{ElementState, LOCATOR_WAIT_FOR};

    let runtime = goodfetch_test_support::runtime();

    let run_case = |resolve_delay: Duration| {
        runtime.block_on(async move {
            let clock = Clock::paused(SystemTime::UNIX_EPOCH);
            let env = TestEnv::new();
            let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
            let (driver, mut played, mut connection) = played_page();
            let (session_tasks, owner, page_id, _session_id) = start_guard_owner(&driver, &live);
            let locator = FrameLocator::new(page_id, Some("#slot")).locator("#save");
            let wait = super::Wait {
                operation: LOCATOR_WAIT_FOR.name,
                locator: crate::locator::LocatorRef::of(&locator),
                awaited: super::Awaited::State(ElementState::Enabled),
                window: Some(Window {
                    limit: SettingLimit {
                        key: "timeout.wait".to_owned(),
                        value: json!(1_000),
                        layer: SettingsLayer::Run,
                        origin: None,
                    },
                    duration: Duration::from_millis(1_000),
                    spent: Duration::ZERO,
                    progress: Some(live.run.progress.clone()),
                }),
                form: Form::Rust,
                owner: &owner,
                test_id_attribute: goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
            };

            let mut recorded_slices: Vec<u64> = Vec::new();
            let mut pending_reply: Option<(tokio::time::Instant, Value)> = None;

            let outcome = {
                let waiting = super::wait(&driver, wait, &clock);
                tokio::pin!(waiting);
                loop {
                    let reply_due = async {
                        match &pending_reply {
                            Some((at, _)) => clock.sleep_until(*at).await,
                            None => std::future::pending::<()>().await,
                        }
                    };
                    tokio::select! {
                        biased;
                        res = &mut waiting => break res,
                        () = &mut engine => panic!("engine ended early"),
                        () = &mut connection => panic!("connection ended early"),
                        () = reply_due => {
                            let (_, reply) = pending_reply.take().expect("pending reply");
                            played.send(&[reply]).await;
                        }
                        command = played.command() => {
                            match command["method"].as_str().unwrap_or_default() {
                                "Page.createIsolatedWorld" => {
                                    let ctx = match command["params"]["frameId"].as_str().unwrap_or_default() {
                                        "frame-1" => 11,
                                        _ => 1,
                                    };
                                    played
                                        .send(&[replay::answer(&command, json!({ "executionContextId": ctx }))])
                                        .await;
                                }
                                "Runtime.evaluate" => {
                                    let obj = match command["params"]["contextId"].as_i64().unwrap_or(1) {
                                        11 => "guard-frame-1",
                                        _ => "guard-main",
                                    };
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "object", "objectId": obj } }),
                                        )])
                                        .await;
                                }
                                "DOM.describeNode" => {
                                    played
                                        .send(&[replay::answer(&command, frame_owner_node("frame-1"))])
                                        .await;
                                }
                                "DOM.getDocument" => {
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            child_frame_closed_root_dom("frame-1", &[]),
                                        )])
                                        .await;
                                }
                                "Runtime.callFunctionOn" => {
                                    let func = command["params"]["functionDeclaration"]
                                        .as_str()
                                        .unwrap_or_default();
                                    if func.contains("this.resolve(") {
                                        let reply = replay::answer(
                                            &command,
                                            json!({
                                                "result": {
                                                    "type": "object",
                                                    "subtype": "node",
                                                    "objectId": "owner-frame-1",
                                                }
                                            }),
                                        );
                                        pending_reply = Some((clock.now() + resolve_delay, reply));
                                    } else if func.contains("this.check(") {
                                        let slice = command["params"]["arguments"][0]["value"]["slice"]
                                            .as_u64()
                                            .expect("check argument carries slice");
                                        recorded_slices.push(slice);
                                        let reply = replay::answer(
                                            &command,
                                            json!({
                                                "result": {
                                                    "type": "object",
                                                    "value": {
                                                        "state": "waiting",
                                                        "step": "attached",
                                                        "observed": "no element matches",
                                                    }
                                                }
                                            }),
                                        );
                                        pending_reply = Some((
                                            clock.now() + Duration::from_millis(slice),
                                            reply,
                                        ));
                                    } else {
                                        played
                                            .send(&[replay::answer(
                                                &command,
                                                json!({ "result": { "type": "undefined" } }),
                                            )])
                                            .await;
                                    }
                                }
                                _ => {
                                    played.send(&[replay::answer(&command, json!({}))]).await;
                                }
                            }
                        }
                    }
                }
            };

            session_tasks.cancel();
            session_tasks.stop().await;
            drop((owner, live, driver, played));
            tokio::join!(engine, connection);
            (outcome, recorded_slices)
        })
    };

    // 1. Slow `resolve` (800 ms of 1000 ms): first child check reserves
    //    closed-shadow probe headroom (100 ms of 200 ms remaining); the second
    //    `resolve` then exhausts the remaining 80 ms after `RECHECK` (20 ms)
    //    and reports the observed `target_attached`.
    let (outcome, slices) = run_case(Duration::from_millis(800));
    assert_eq!(slices, vec![100]);
    let error = outcome.expect_err("expected deadline_exceeded");
    assert_eq!(error.code(), "deadline_exceeded", "{error:?}");
    let details = error.details().expect("deadline details");
    assert_eq!(details["waited_for"], json!("target_attached"));
    assert!(
        error.message().contains("no element matches"),
        "expected observed message preserved: {}",
        error.message()
    );

    // 2. `resolve` exhausts the full 1000 ms budget: no post-deadline child check runs.
    let (exhausted, exhausted_slices) = run_case(Duration::from_millis(1_050));
    assert!(
        exhausted_slices.is_empty(),
        "must not start a child check after resolve exhausted budget: {exhausted_slices:?}"
    );
    let exhausted_err = exhausted.expect_err("expected deadline_exceeded");
    assert_eq!(
        exhausted_err.code(),
        "deadline_exceeded",
        "{exhausted_err:?}"
    );
}

/// A Human pause active during `sync_closed_shadow_roots` inside
/// `frames::wait` must not be deducted from `ActionBudget` (ADR 0092).
#[test]
fn frames_wait_suspends_budget_during_human_pause_in_closed_shadow_sync() {
    use goodfetch_protocol::page::waits::{ElementState, LOCATOR_WAIT_FOR};
    use goodfetch_protocol::run::{HumanPause, PauseOrigin};

    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let (session_tasks, owner, page_id, _session_id) = start_guard_owner(&driver, &live);
        let locator = FrameLocator::new(page_id.clone(), Some("#slot")).locator("#save");
        let wait = super::Wait {
            operation: LOCATOR_WAIT_FOR.name,
            locator: crate::locator::LocatorRef::of(&locator),
            awaited: super::Awaited::State(ElementState::Enabled),
            window: Some(Window {
                limit: SettingLimit {
                    key: "timeout.wait".to_owned(),
                    value: json!(200),
                    layer: SettingsLayer::Run,
                    origin: None,
                },
                duration: Duration::from_millis(200),
                spent: Duration::ZERO,
                progress: Some(live.run.progress.clone()),
            }),
            form: Form::Rust,
            owner: &owner,
            test_id_attribute: goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
        };

        let mut check_calls = 0usize;
        let mut check_slices: Vec<u64> = Vec::new();
        let mut held_pause = None;
        let mut pending_reply: Option<(tokio::time::Instant, Value, bool)> = None;

        let outcome = {
            let waiting = super::wait(&driver, wait, &clock);
            tokio::pin!(waiting);
            loop {
                let reply_due = async {
                    match &pending_reply {
                        Some((at, _, _)) => clock.sleep_until(*at).await,
                        None => std::future::pending::<()>().await,
                    }
                };
                tokio::select! {
                    biased;
                    res = &mut waiting => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("connection ended early"),
                    () = reply_due => {
                        let (_, reply, end_pause) = pending_reply.take().expect("pending reply");
                        if end_pause {
                            held_pause = None;
                        }
                        played.send(&[reply]).await;
                    }
                    command = played.command() => {
                        match command["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                let ctx = match command["params"]["frameId"].as_str().unwrap_or_default() {
                                    "frame-1" => 11,
                                    _ => 1,
                                };
                                played
                                    .send(&[replay::answer(&command, json!({ "executionContextId": ctx }))])
                                    .await;
                            }
                            "Runtime.evaluate" => {
                                let obj = match command["params"]["contextId"].as_i64().unwrap_or(1) {
                                    11 => "guard-frame-1",
                                    _ => "guard-main",
                                };
                                played
                                    .send(&[replay::answer(
                                        &command,
                                        json!({ "result": { "type": "object", "objectId": obj } }),
                                    )])
                                    .await;
                            }
                            "DOM.describeNode" => {
                                played
                                    .send(&[replay::answer(&command, frame_owner_node("frame-1"))])
                                    .await;
                            }
                            "DOM.getDocument" => {
                                // Start a 500 ms Human pause (> 200 ms timeout) while
                                // `sync_closed_shadow_roots` awaits `DOM.getDocument`.
                                held_pause = Some(live.run.progress.pause(HumanPause {
                                    session: "s-1".to_owned(),
                                    page: page_id.0.clone(),
                                    reason: Some("human verification".to_owned()),
                                    until: None,
                                    raised_by: PauseOrigin::Program,
                                    since: SystemTime::UNIX_EPOCH,
                                    deadline: None,
                                }));
                                pending_reply = Some((
                                    clock.now() + Duration::from_millis(500),
                                    replay::answer(
                                        &command,
                                        child_frame_closed_root_dom("frame-1", &[]),
                                    ),
                                    true,
                                ));
                            }
                            "Runtime.callFunctionOn" => {
                                let func = command["params"]["functionDeclaration"]
                                    .as_str()
                                    .unwrap_or_default();
                                if func.contains("this.resolve(") {
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({
                                                "result": {
                                                    "type": "object",
                                                    "subtype": "node",
                                                    "objectId": "owner-frame-1",
                                                }
                                            }),
                                        )])
                                        .await;
                                } else if func.contains("this.check(") {
                                    check_calls += 1;
                                    let slice = command["params"]["arguments"][0]["value"]["slice"]
                                        .as_u64()
                                        .expect("check argument carries slice");
                                    check_slices.push(slice);
                                    if check_calls == 1 {
                                        pending_reply = Some((
                                            clock.now() + Duration::from_millis(50),
                                            replay::answer(
                                                &command,
                                                json!({
                                                    "result": {
                                                        "type": "object",
                                                        "value": {
                                                            "state": "waiting",
                                                            "step": "attached",
                                                            "observed": "not yet",
                                                        }
                                                    }
                                                }),
                                            ),
                                            false,
                                        ));
                                    } else {
                                        played
                                            .send(&[replay::answer(
                                                &command,
                                                json!({
                                                    "result": {
                                                        "type": "object",
                                                        "value": { "state": "ready" }
                                                    }
                                                }),
                                            )])
                                            .await;
                                    }
                                } else {
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({ "result": { "type": "undefined" } }),
                                        )])
                                        .await;
                                }
                            }
                            _ => {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        drop(held_pause);
        assert_eq!(outcome.unwrap(), super::Waited::State);
        assert_eq!(check_slices, vec![100, 65]);
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
    });
}
