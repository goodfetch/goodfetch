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
use crate::gesture_order::{GestureOrder, GestureStop};

static NO_STOP: GestureStop = GestureStop::none();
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
    order.ask(tx);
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
            &NO_STOP,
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
        order.ask(tx);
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
                &NO_STOP,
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
        sent: SentMark {
            window: &live.run.send_window,
            lease: None,
        },
        human_input: None,
        test_id_attribute: goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
        trace: None,
        stop: crate::gesture_order::GestureStop::none(),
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
    assert!(
        bundle.len() < 41_000,
        "expected compacted GUARD_BUNDLE < 41_000 bytes, got {} bytes",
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

/// `PressSequentially` routes its command counts to `C3.commands.human_input`
/// when human-like input is active and keeps `C3.commands.press` when off.
#[test]
fn press_sequentially_routes_human_input_counts() {
    let seq = Action::PressSequentially {
        text: "abc".to_owned(),
        delay: Duration::ZERO,
    };
    assert_eq!(seq.commands(false), Row::ActionPressCommands);
    assert_eq!(seq.commands(true), Row::ActionHumanInputCommands);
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
    order.ask(tx);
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
            let action = human::click(
                &mut turn,
                &input,
                (target, viewport),
                (&clock, end),
                &NO_STOP,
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
                &NO_STOP,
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
            let action = human::fill(
                &mut turn,
                &input,
                "ab",
                (&clock, end),
                &NO_STOP,
            );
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
                &NO_STOP,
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
                &NO_STOP,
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
                &NO_STOP,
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
                &NO_STOP,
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
                &NO_STOP,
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
                                        json!({
                                            "root": {
                                                "nodeId": 1,
                                                "backendNodeId": 1,
                                                "nodeType": 9,
                                                "nodeName": "#document",
                                                "localName": "",
                                                "nodeValue": "",
                                                "children": []
                                            }
                                        }),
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
                                    let slice = command["params"]["arguments"][0]["value"]["slice"]
                                        .as_u64()
                                        .expect("check carries slice");
                                    clock.sleep(Duration::from_millis(slice)).await;
                                    played
                                        .send(&[replay::answer(
                                            &command,
                                            json!({
                                                "result": {
                                                    "type": "object",
                                                    "value": {
                                                        "state": "waiting",
                                                        "step": "attached",
                                                        "observed": "no element matches #target",
                                                    },
                                                }
                                            }),
                                        )])
                                        .await;
                                } else if func.contains("return await check(arg, resolveLocator)") {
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
                            "DOM.getDocument" => replay::answer(&command, empty_dom_root()),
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
                            "DOM.getDocument" => replay::answer(&command, empty_dom_root()),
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
                            "DOM.getDocument" => replay::answer(&command, json!({
                                "root": {
                                    "nodeId": 1, "backendNodeId": 1, "nodeType": 9,
                                    "nodeName": "#document", "localName": "", "nodeValue": "",
                                    "children": [{
                                        "nodeId": 2, "backendNodeId": 10, "nodeType": 1,
                                        "nodeName": "DIV", "localName": "div", "nodeValue": "",
                                        "shadowRoots": [{
                                            "nodeId": 3, "backendNodeId": 11, "nodeType": 11,
                                            "nodeName": "#document-fragment", "localName": "", "nodeValue": "",
                                            "shadowRootType": "closed", "children": [],
                                        }],
                                    }],
                                }
                            })),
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
                            "DOM.getDocument" => replay::answer(&command, empty_dom_root()),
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

fn assert_stopped_by_person(error: &CallError, expected_person: &str) {
    assert_eq!(error.code(), "call_cancelled", "unexpected error: {error}");
    let details = error.details().expect("call_cancelled must carry details");
    assert_eq!(details.get("by"), Some(&json!("person")), "{details:?}");
    assert_eq!(
        details.get("person"),
        Some(&json!(expected_person)),
        "{details:?}"
    );
    assert!(
        details.get("closed").is_none(),
        "person stop must not set `closed`: {details:?}"
    );
}

/// Criterion 1 (first test): a scripted browser holds a running Gesture
/// (`pressSequentially`, zero delay) between two of its commands, a person
/// take arrives while held, and zero further input commands are sent; every
/// key pressed down has a matching release, and the call raises
/// `call_cancelled` with `by: person`, the person, and no `closed`.
///
/// Covers: `error:call_cancelled`
#[test]
fn attended_take_between_two_commands_sends_no_further_input() {
    goodfetch_test_support::runtime().block_on(async {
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
            CallError::new(&CLOSED, "closed", &json!({ "page_id": page_id })),
            &Metrics::default(),
        );
        let (stop_tx, stop_rx) = watch::channel(crate::gesture_order::StopEpoch::default());
        let stop = crate::gesture_order::GestureStop::watch(stop_rx, 0, false);

        let mut request = click_request(
            Duration::from_secs(5),
            &live,
            &owner,
            &page_id,
            &session_id,
        );
        request.operation = "locator.press_sequentially";
        request.action = Action::PressSequentially {
            text: "abcde".to_owned(),
            delay: Duration::ZERO,
        };
        request.stop = stop;

        let mut key_events: Vec<(String, String)> = Vec::new();
        let mut took = false;

        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("cdp connection ended early"),
                    cmd = played.command() => {
                        match cmd["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                played.send(&[replay::answer(&cmd, json!({ "executionContextId": 1 }))]).await;
                            }
                            "Runtime.evaluate" => {
                                played.send(&[replay::answer(&cmd, json!({ "result": { "type": "object", "objectId": "guard-1" } }))]).await;
                            }
                            "Runtime.callFunctionOn" => {
                                played.send(&[replay::answer(&cmd, json!({
                                    "result": {
                                        "type": "object",
                                        "value": { "state": "focused", "set_value": false, "password": false, "frame_url": "https://site.test/" }
                                    }
                                }))]).await;
                            }
                            "Input.dispatchKeyEvent" => {
                                let kind = cmd["params"]["type"].as_str().unwrap_or_default().to_owned();
                                let key = cmd["params"]["key"].as_str().unwrap_or_default().to_owned();
                                key_events.push((kind.clone(), key.clone()));
                                // Hold right after 'b' down/up (between 'b' and 'c') and deliver take!
                                if key == "b" && kind == "keyUp" && !took {
                                    took = true;
                                    stop_tx.send_modify(|s| {
                                        s.epoch += 1;
                                        s.person = Some("alice".to_owned());
                                    });
                                }
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                            }
                            _ => {
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        let err = outcome.expect_err("expected person stop");
        assert_stopped_by_person(&err, "alice");
        assert_eq!(
            key_events,
            vec![
                ("keyDown".to_owned(), "a".to_owned()),
                ("keyUp".to_owned(), "a".to_owned()),
                ("keyDown".to_owned(), "b".to_owned()),
                ("keyUp".to_owned(), "b".to_owned()),
            ],
            "no key after 'b' may be sent once take arrived, and no key may remain down"
        );
        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// Criteria 2 & 8: a Gesture retrying on a target that is not ready stops
/// before its next attempt and counts zero extra `C3.check_commands` or
/// `C3.commands`.
///
/// Covers: `error:call_cancelled`
#[test]
fn attended_retrying_gesture_on_unready_target_stops_before_next_attempt_with_zero_extra_commands()
{
    goodfetch_test_support::runtime().block_on(async {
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
            CallError::new(&CLOSED, "closed", &json!({ "page_id": page_id })),
            &Metrics::default(),
        );
        let (stop_tx, stop_rx) = watch::channel(crate::gesture_order::StopEpoch::default());
        let mut request = click_request(
            Duration::from_secs(5),
            &live,
            &owner,
            &page_id,
            &session_id,
        );
        request.stop = crate::gesture_order::GestureStop::watch(stop_rx, 0, false);

        let mut check_calls = 0usize;
        let mut input_calls = 0usize;

        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("cdp connection ended early"),
                    cmd = played.command() => {
                        match cmd["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                played.send(&[replay::answer(&cmd, json!({ "executionContextId": 1 }))]).await;
                            }
                            "Runtime.evaluate" => {
                                played.send(&[replay::answer(&cmd, json!({ "result": { "type": "object", "objectId": "guard-1" } }))]).await;
                            }
                            "Runtime.callFunctionOn" => {
                                check_calls += 1;
                                // Take arrives while attempt 1 is in flight on an unready target.
                                stop_tx.send_modify(|s| {
                                    s.epoch += 1;
                                    s.person = Some("alice".to_owned());
                                });
                                played.send(&[replay::answer(&cmd, json!({
                                    "result": {
                                        "type": "object",
                                        "value": { "state": "waiting", "step": "receives_events", "observed": "covered" }
                                    }
                                }))]).await;
                            }
                            method if method.starts_with("Input.") => {
                                input_calls += 1;
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                            }
                            _ => {
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        let err = outcome.expect_err("expected person stop before attempt 2");
        assert_stopped_by_person(&err, "alice");
        assert_eq!(check_calls, 1, "must stop before attempt 2");
        assert_eq!(input_calls, 0, "must send zero input commands");
        let work = driver.work().clone();
        assert_eq!(work.read(Row::ActionCheckCommands), 1);
        // Only the 3 setup+check commands of attempt 1 (createIsolatedWorld,
        // bundle install, check) ran; stopping adds 0 extra C3.commands.
        assert_eq!(work.read(Row::ActionClickCommands), 3);
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// Criterion 3 & 8:
/// - Delayed `pressSequentially` stopped mid-dwell finishes its in-flight key
///   release, releases any pre-held modifier key in `Devices`, and sends no
///   later keys.
/// - Delayed `locator.click` stopped mid-dwell finishes `mousePressed` and
///   `mouseReleased` as a matched pair and disarms `hook.active` without
///   counting any extra `C3.commands`.
/// - `locator.click` stopped right after `Seen::Armed { forced: false }` sends
///   zero `Input.*` commands and disarms `hook.active` with zero extra
///   `C3.commands`.
///
/// Covers: `error:call_cancelled`
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies paired key release + held-modifier cleanup, delayed-click press/release pairing, and armed-then-stopped disarm with zero extra C3 commands"
)]
fn attended_delayed_click_and_press_sequentially_finish_pairs_and_release_held_keys() {
    goodfetch_test_support::runtime().block_on(async {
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
            CallError::new(&CLOSED, "closed", &json!({ "page_id": page_id })),
            &Metrics::default(),
        );

        // Pre-hold Shift in page Devices (simulating an earlier `page.keyboard.down("Shift")`).
        {
            let mut turn = owner.turn().await.expect("seed turn");
            turn.devices().keys.push("Shift".to_owned());
        }

        // Case A: delayed `pressSequentially("abcd", delay: 50ms)` stopped mid-dwell on 'a'.
        {
            let (stop_tx, stop_rx) = watch::channel(crate::gesture_order::StopEpoch::default());
            let mut request = click_request(
                Duration::from_secs(5),
                &live,
                &owner,
                &page_id,
                &session_id,
            );
            request.operation = "locator.press_sequentially";
            request.action = Action::PressSequentially {
                text: "abcd".to_owned(),
                delay: Duration::from_millis(50),
            };
            request.stop = crate::gesture_order::GestureStop::watch(stop_rx, 0, false);

            let mut key_events: Vec<(String, String)> = Vec::new();
            let mut take_at: Option<tokio::time::Instant> = None;

            let outcome = {
                let action = act(&driver, request, &clock);
                tokio::pin!(action);
                loop {
                    let trigger = async {
                        match take_at {
                            Some(at) => clock.sleep_until(at).await,
                            None => std::future::pending::<()>().await,
                        }
                    };
                    tokio::select! {
                        biased;
                        res = &mut action => break res,
                        () = &mut engine => panic!("engine ended early"),
                        () = &mut connection => panic!("cdp connection ended early"),
                        () = trigger => {
                            take_at = None;
                            stop_tx.send_modify(|s| {
                                s.epoch += 1;
                                s.person = Some("alice".to_owned());
                            });
                        }
                        cmd = played.command() => {
                            match cmd["method"].as_str().unwrap_or_default() {
                                "Page.createIsolatedWorld" => {
                                    played.send(&[replay::answer(&cmd, json!({ "executionContextId": 1 }))]).await;
                                }
                                "Runtime.evaluate" => {
                                    played.send(&[replay::answer(&cmd, json!({ "result": { "type": "object", "objectId": "guard-1" } }))]).await;
                                }
                                "Runtime.callFunctionOn" => {
                                    played.send(&[replay::answer(&cmd, json!({
                                        "result": {
                                            "type": "object",
                                            "value": { "state": "focused", "set_value": false, "password": false, "frame_url": "https://site.test/" }
                                        }
                                    }))]).await;
                                }
                                "Input.dispatchKeyEvent" => {
                                    let kind = cmd["params"]["type"].as_str().unwrap_or_default().to_owned();
                                    let key = cmd["params"]["key"].as_str().unwrap_or_default().to_owned();
                                    if kind == "keyDown" && key == "a" {
                                        take_at = Some(clock.now() + Duration::from_millis(10));
                                    }
                                    key_events.push((kind, key));
                                    played.send(&[replay::answer(&cmd, json!({}))]).await;
                                }
                                _ => {
                                    played.send(&[replay::answer(&cmd, json!({}))]).await;
                                }
                            }
                        }
                    }
                }
            };

            let err = outcome.expect_err("expected person stop");
            assert_stopped_by_person(&err, "alice");
            assert_eq!(
                key_events,
                vec![
                    ("keyDown".to_owned(), "a".to_owned()),
                    ("keyUp".to_owned(), "a".to_owned()),
                    ("keyUp".to_owned(), "Shift".to_owned()),
                ],
                "delayed pressSequentially must finish 'a' up, release held Shift, and send no 'b'/'c'/'d'"
            );
            let mut turn = owner.turn().await.expect("check devices after stop");
            assert!(
                turn.devices().keys.is_empty(),
                "held keys must be cleared after stop"
            );
        }

        // Case B: delayed `locator.click` stopped mid-dwell finishes mousePressed + mouseReleased as a pair
        // and disarms `hook.active` without adding extra C3.commands.
        {
            let before_pointer_cmds = driver.work().read(Row::ActionClickCommands);
            let (stop_tx, stop_rx) = watch::channel(crate::gesture_order::StopEpoch::default());
            let mut request = click_request(
                Duration::from_secs(5),
                &live,
                &owner,
                &page_id,
                &session_id,
            );
            request.action = Action::Click(super::ClickOptions {
                button: super::MouseButton::Left,
                click_count: 1,
                delay: Duration::from_millis(80),
            });
            request.stop = crate::gesture_order::GestureStop::watch(stop_rx, 0, false);

            let mut mouse_events: Vec<String> = Vec::new();
            let mut disarm_calls = 0usize;
            let mut take_at: Option<tokio::time::Instant> = None;

            let outcome = {
                let action = act(&driver, request, &clock);
                tokio::pin!(action);
                loop {
                    let trigger = async {
                        match take_at {
                            Some(at) => clock.sleep_until(at).await,
                            None => std::future::pending::<()>().await,
                        }
                    };
                    tokio::select! {
                        biased;
                        res = &mut action => break res,
                        () = &mut engine => panic!("engine ended early"),
                        () = &mut connection => panic!("cdp connection ended early"),
                        () = trigger => {
                            take_at = None;
                            stop_tx.send_modify(|s| {
                                s.epoch += 1;
                                s.person = Some("bob".to_owned());
                            });
                        }
                        cmd = played.command() => {
                            match cmd["method"].as_str().unwrap_or_default() {
                                "Runtime.callFunctionOn" => {
                                    let func = cmd["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                    if func.contains("this.disarm()") {
                                        disarm_calls += 1;
                                        played.send(&[replay::answer(&cmd, json!({ "result": { "type": "object", "value": { "state": "landed" } } }))]).await;
                                    } else {
                                        played.send(&[replay::answer(&cmd, json!({
                                            "result": {
                                                "type": "object",
                                                "value": { "state": "armed", "x": 40.0, "y": 50.0, "width": 800.0, "height": 600.0, "forced": false }
                                            }
                                        }))]).await;
                                    }
                                }
                                "Input.dispatchMouseEvent" => {
                                    let kind = cmd["params"]["type"].as_str().unwrap_or_default().to_owned();
                                    if kind == "mousePressed" {
                                        take_at = Some(clock.now() + Duration::from_millis(10));
                                    }
                                    mouse_events.push(kind);
                                    played.send(&[replay::answer(&cmd, json!({}))]).await;
                                }
                                _ => {
                                    played.send(&[replay::answer(&cmd, json!({}))]).await;
                                }
                            }
                        }
                    }
                }
            };

            let err = outcome.expect_err("expected person stop on delayed click");
            assert_stopped_by_person(&err, "bob");
            assert_eq!(
                mouse_events,
                vec![
                    "mouseMoved".to_owned(),
                    "mousePressed".to_owned(),
                    "mouseReleased".to_owned(),
                ],
                "click press and release must finish as a matched pair"
            );
            assert_eq!(
                disarm_calls, 1,
                "armed guard listener must be disarmed before returning control to holder"
            );
            let delta_cmds = driver.work().read(Row::ActionClickCommands) - before_pointer_cmds;
            assert_eq!(
                delta_cmds, 4,
                "only 1 check + 3 move/down/up counted; uncounted disarm must add 0 extra C3.commands"
            );
        }

        // Case C: `locator.click` stopped right after `Seen::Armed { forced: false }`
        // sends 0 input events, disarms `hook.active`, and counts 0 C3.commands.
        {
            let before_pointer_cmds = driver.work().read(Row::ActionClickCommands);
            let (stop_tx, stop_rx) = watch::channel(crate::gesture_order::StopEpoch::default());
            let mut request = click_request(
                Duration::from_secs(5),
                &live,
                &owner,
                &page_id,
                &session_id,
            );
            request.stop = crate::gesture_order::GestureStop::watch(stop_rx, 0, false);

            let mut input_events = 0usize;
            let mut disarm_calls = 0usize;

            let outcome = {
                let action = act(&driver, request, &clock);
                tokio::pin!(action);
                loop {
                    tokio::select! {
                        biased;
                        res = &mut action => break res,
                        () = &mut engine => panic!("engine ended early"),
                        () = &mut connection => panic!("cdp connection ended early"),
                        cmd = played.command() => {
                            match cmd["method"].as_str().unwrap_or_default() {
                                "Runtime.callFunctionOn" => {
                                    let func = cmd["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                    if func.contains("this.disarm()") {
                                        disarm_calls += 1;
                                        played.send(&[replay::answer(&cmd, json!({ "result": { "type": "object", "value": { "state": "landed" } } }))]).await;
                                    } else {
                                        stop_tx.send_modify(|s| {
                                            s.epoch += 1;
                                            s.person = Some("carol".to_owned());
                                        });
                                        played.send(&[replay::answer(&cmd, json!({
                                            "result": {
                                                "type": "object",
                                                "value": { "state": "armed", "x": 40.0, "y": 50.0, "width": 800.0, "height": 600.0, "forced": false }
                                            }
                                        }))]).await;
                                    }
                                }
                                method if method.starts_with("Input.") => {
                                    input_events += 1;
                                    played.send(&[replay::answer(&cmd, json!({}))]).await;
                                }
                                _ => {
                                    played.send(&[replay::answer(&cmd, json!({}))]).await;
                                }
                            }
                        }
                    }
                }
            };

            let err = outcome.expect_err("expected person stop after Armed");
            assert_stopped_by_person(&err, "carol");
            assert_eq!(input_events, 0, "must send zero input commands after take");
            assert_eq!(disarm_calls, 1, "must disarm armed hook.active");
            assert_eq!(
                driver.work().read(Row::ActionClickCommands) - before_pointer_cmds,
                1,
                "stopped attempt after Armed counts only its 1 check command (0 input + 0 uncounted disarm)"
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

/// B2: Taking control while `locator.drag_to` is awaiting `pointer_move_to`
/// (`mouseMoved`) must stop before `pointer_down`, send zero `mousePressed` or
/// `mouseReleased` events, and disarm `hook.active` with zero extra `C3.commands`.
///
/// Covers: `error:call_cancelled`
#[test]
fn attended_drag_to_stopped_during_pointer_move_sends_no_down_or_up_and_disarms() {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let (session_tasks, owner, page_id, session_id) = start_guard_owner(&driver, &live);

        let (stop_tx, stop_rx) = watch::channel(crate::gesture_order::StopEpoch::default());
        let mut request = click_request(
            Duration::from_secs(5),
            &live,
            &owner,
            &page_id,
            &session_id,
        );
        request.operation = "locator.drag_to";
        request.action = Action::DragTo(Locator {
            page_id: page_id.clone(),
            selector: "#drop-zone".to_owned(),
            by: None,
            steps: Vec::new(),
            frames: Vec::new(),
        });
        request.stop = GestureStop::watch(stop_rx, 0, false);

        let mut mouse_events: Vec<String> = Vec::new();
        let mut disarm_calls = 0usize;
        let mut cmds_at_take: Option<u64> = None;

        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("cdp connection ended early"),
                    cmd = played.command() => {
                        match cmd["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                played.send(&[replay::answer(&cmd, json!({ "executionContextId": 1 }))]).await;
                            }
                            "Runtime.evaluate" => {
                                played.send(&[replay::answer(&cmd, json!({ "result": { "type": "object", "objectId": "guard-1" } }))]).await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = cmd["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.disarm()") {
                                    disarm_calls += 1;
                                    played.send(&[replay::answer(&cmd, json!({ "result": { "type": "object", "value": { "state": "landed" } } }))]).await;
                                } else {
                                    played.send(&[replay::answer(&cmd, json!({
                                        "result": {
                                            "type": "object",
                                            "value": { "state": "armed", "x": 40.0, "y": 50.0, "width": 800.0, "height": 600.0, "forced": false }
                                        }
                                    }))]).await;
                                }
                            }
                            "Input.dispatchMouseEvent" => {
                                let kind = cmd["params"]["type"].as_str().unwrap_or_default().to_owned();
                                if kind == "mouseMoved" && cmds_at_take.is_none() {
                                    cmds_at_take = Some(driver.work().read(Row::ActionClickCommands));
                                    stop_tx.send_modify(|s| {
                                        s.epoch += 1;
                                        s.person = Some("alice".to_owned());
                                    });
                                }
                                mouse_events.push(kind);
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                            }
                            _ => {
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        let err = outcome.expect_err("drag_to must stop after mouseMoved on take");
        assert_stopped_by_person(&err, "alice");
        assert_eq!(
            mouse_events,
            vec!["mouseMoved".to_owned()],
            "must send zero mousePressed/mouseReleased after take during mouseMoved"
        );
        assert_eq!(disarm_calls, 1, "must disarm armed hook.active");
        assert_eq!(
            driver.work().read(Row::ActionClickCommands),
            cmds_at_take.expect("mouseMoved ran"),
            "uncounted disarm after drag mouseMoved stop must charge 0 extra C3.commands"
        );

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// B3: Taking control during `human::fill`'s `VERIFY_FILL` read must stop
/// before the fallback `turn.insert_text(value)` and send zero `Input.insertText`.
///
/// Covers: `error:call_cancelled`
#[test]
fn attended_human_fill_stopped_during_verify_fill_sends_no_insert_text() {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let (session_tasks, owner, page_id, session_id) = start_guard_owner(&driver, &live);

        let (stop_tx, stop_rx) = watch::channel(crate::gesture_order::StopEpoch::default());
        let mut request = click_request(
            Duration::from_secs(5),
            &live,
            &owner,
            &page_id,
            &session_id,
        );
        request.operation = "locator.fill";
        request.action = Action::Fill("a".to_owned());
        request.human_input = Some(test_human_input(1));
        request.stop = GestureStop::watch(stop_rx, 0, false);

        let mut saw_verify = false;
        let mut insert_text_calls = 0usize;

        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("cdp connection ended early"),
                    cmd = played.command() => {
                        match cmd["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                played.send(&[replay::answer(&cmd, json!({ "executionContextId": 1 }))]).await;
                            }
                            "Runtime.evaluate" => {
                                played.send(&[replay::answer(&cmd, json!({ "result": { "type": "object", "objectId": "guard-1" } }))]).await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = cmd["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.check(") {
                                    played.send(&[replay::answer(&cmd, json!({
                                        "result": {
                                            "type": "object",
                                            "value": { "state": "focused", "set_value": false, "password": false, "frame_url": "https://site.test/" }
                                        }
                                    }))]).await;
                                } else {
                                    // VERIFY_FILL: deliver take while in flight and report mismatch (false).
                                    saw_verify = true;
                                    stop_tx.send_modify(|s| {
                                        s.epoch += 1;
                                        s.person = Some("alice".to_owned());
                                    });
                                    played.send(&[replay::answer(&cmd, json!({
                                        "result": { "type": "boolean", "value": false }
                                    }))]).await;
                                }
                            }
                            "Input.insertText" => {
                                insert_text_calls += 1;
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                            }
                            _ => {
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        assert!(saw_verify, "expected VERIFY_FILL call after human typing");
        let err = outcome.expect_err("human::fill must stop before insert_text on take");
        assert_stopped_by_person(&err, "alice");
        assert_eq!(
            insert_text_calls, 0,
            "must send zero Input.insertText once take arrived during VERIFY_FILL"
        );

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// B4(a): `FillSecret` and `PressSequentiallySecret` abort immediately when a
/// person takes control while `bound.resolve(frame_url)` is waiting on a
/// `code_source` (instead of waiting out the window or returning
/// `NeedsHumanPause`), sending zero input commands.
///
/// Covers: `error:call_cancelled`
#[rstest::rstest]
#[case::fill_secret(false)]
#[case::press_sequentially_secret(true)]
fn attended_secret_actions_abort_while_resolving_without_input_or_pause(#[case] sequential: bool) {
    use goodfetch_engine::settings::RunSettings;

    use crate::code_sources::CodeSources;
    use crate::placeholders::{BindRun, BoundSecret};

    goodfetch_test_support::runtime().block_on(async {
        let env = TestEnv::new();
        let mut settings = serde_json::Map::new();
        settings.insert(
            "code_sources".to_owned(),
            json!({
                "otp_hook": {
                    "kind": { "type": "webhook", "path": "/otp", "listen": "127.0.0.1:0" },
                    "window": 5000
                }
            }),
        );
        settings.insert(
            "secrets".to_owned(),
            json!({
                "placeholders": {
                    "otp": { "code_source": "otp_hook", "domains": ["site.test"] }
                }
            }),
        );
        settings.insert(
            "session".to_owned(),
            json!({ "recovery": { "human_pause": true } }),
        );
        let (live, mut engine): (LiveRun, Served) =
            LiveRun::start_with_settings(&env, settings).await;
        let clock = live.run.identity.clock();
        let (driver, mut played, mut connection) = played_page();
        let (session_tasks, owner, page_id, session_id) = start_guard_owner(&driver, &live);

        let sources = CodeSources::default();
        let bound = BoundSecret::bind(
            BindRun {
                run: &live.run.identity,
                engine: &live.run.engine,
                keys: &live.run.keys,
            },
            live.run.identity.settings().map(RunSettings::resolved),
            "otp",
            &sources,
        )
        .expect("bind webhook code_source secret");

        let (stop_tx, stop_rx) = watch::channel(crate::gesture_order::StopEpoch::default());
        let mut request = click_request(
            Duration::from_secs(10),
            &live,
            &owner,
            &page_id,
            &session_id,
        );
        if sequential {
            request.operation = "locator.press_sequentially";
            request.action = Action::PressSequentiallySecret {
                bound: Box::new(bound),
                delay: Duration::ZERO,
            };
        } else {
            request.operation = "locator.fill";
            request.action = Action::FillSecret(Box::new(bound));
        }
        request.stop = GestureStop::watch(stop_rx, 0, false);

        let started = clock.now();
        let mut take_at: Option<tokio::time::Instant> = None;
        let mut input_events = 0usize;

        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                let trigger = async {
                    match take_at {
                        Some(at) => clock.sleep_until(at).await,
                        None => std::future::pending::<()>().await,
                    }
                };
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("cdp connection ended early"),
                    () = trigger => {
                        take_at = None;
                        stop_tx.send_modify(|s| {
                            s.epoch += 1;
                            s.person = Some("alice".to_owned());
                        });
                    }
                    cmd = played.command() => {
                        match cmd["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                played.send(&[replay::answer(&cmd, json!({ "executionContextId": 1 }))]).await;
                            }
                            "Runtime.evaluate" => {
                                played.send(&[replay::answer(&cmd, json!({ "result": { "type": "object", "objectId": "guard-1" } }))]).await;
                            }
                            "Runtime.callFunctionOn" => {
                                // Schedule person take shortly after `bound.resolve` starts waiting on the 5s window.
                                take_at = Some(clock.now() + Duration::from_millis(50));
                                played.send(&[replay::answer(&cmd, json!({
                                    "result": {
                                        "type": "object",
                                        "value": { "state": "focused", "set_value": false, "password": true, "frame_url": "https://site.test/login" }
                                    }
                                }))]).await;
                            }
                            method if method.starts_with("Input.") => {
                                input_events += 1;
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                            }
                            _ => {
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        let elapsed = clock.now().saturating_duration_since(started);
        let err = outcome.expect_err("secret action must abort on take during bound.resolve");
        assert_stopped_by_person(&err, "alice");
        assert!(
            elapsed < Duration::from_secs(1),
            "must abort promptly on take instead of waiting out 5s code_source window: {elapsed:?}"
        );
        assert_eq!(input_events, 0, "must send zero input events");

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}

/// B4(b): When a person takes control while `settle_gesture` is waiting on a
/// cross-document navigation with `PendingDisarm` armed, dropping
/// `PendingDisarm` disarms `hook.active` best-effort via `PageDriver::uncounted()`
/// and charges zero extra `C3.commands` (AC 8).
///
/// Covers: `error:call_cancelled`
#[test]
fn attended_stopped_settle_pending_disarm_charges_zero_extra_c3_commands() {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let env = TestEnv::new();
        let (live, mut engine): (LiveRun, Served) = LiveRun::start(&env).await;
        let (driver, mut played, mut connection) = played_page();
        let (session_tasks, owner, page_id, session_id) = start_guard_owner(&driver, &live);

        let (stop_tx, stop_rx) = watch::channel(crate::gesture_order::StopEpoch::default());
        let mut request = click_request(
            Duration::from_secs(5),
            &live,
            &owner,
            &page_id,
            &session_id,
        );
        request.stop = GestureStop::watch(stop_rx, 0, false);

        let mut cmds_before_stop: Option<u64> = None;
        let mut disarm_count = 0usize;
        let mut take_at: Option<tokio::time::Instant> = None;
        let mut held_disarm: Option<Value> = None;

        let outcome = {
            let action = act(&driver, request, &clock);
            tokio::pin!(action);
            loop {
                let trigger = async {
                    match take_at {
                        Some(at) => clock.sleep_until(at).await,
                        None => std::future::pending::<()>().await,
                    }
                };
                tokio::select! {
                    biased;
                    res = &mut action => break res,
                    () = &mut engine => panic!("engine ended early"),
                    () = &mut connection => panic!("cdp connection ended early"),
                    () = trigger => {
                        take_at = None;
                        // Now inside `settle_gesture` with `PendingDisarm` armed: take control!
                        cmds_before_stop = Some(driver.work().read(Row::ActionClickCommands));
                        stop_tx.send_modify(|s| {
                            s.epoch += 1;
                            s.person = Some("alice".to_owned());
                        });
                    }
                    cmd = played.command() => {
                        match cmd["method"].as_str().unwrap_or_default() {
                            "Page.createIsolatedWorld" => {
                                played.send(&[replay::answer(&cmd, json!({ "executionContextId": 1 }))]).await;
                            }
                            "Runtime.evaluate" => {
                                played.send(&[replay::answer(&cmd, json!({ "result": { "type": "object", "objectId": "guard-1" } }))]).await;
                            }
                            "Runtime.callFunctionOn" => {
                                let func = cmd["params"]["functionDeclaration"].as_str().unwrap_or_default();
                                if func.contains("this.check(") {
                                    played.send(&[replay::answer(&cmd, json!({
                                        "result": {
                                            "type": "object",
                                            "value": { "state": "armed", "x": 50.0, "y": 50.0, "width": 1280.0, "height": 720.0, "forced": false }
                                        }
                                    }))]).await;
                                } else if func.contains("this.disarm()") {
                                    disarm_count += 1;
                                    if disarm_count == 1 {
                                        // Hold first disarm and start a cross-doc nav so `during_epilogue`
                                        // yields `None` with `PendingDisarm` armed and enters `settle_gesture`.
                                        held_disarm = Some(cmd);
                                        take_at = Some(clock.now() + Duration::from_millis(50));
                                        played.send(&[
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
                                        ]).await;
                                    } else {
                                        played.send(&[replay::answer(&cmd, json!({ "result": { "type": "object", "value": { "state": "landed" } } }))]).await;
                                    }
                                } else {
                                    played.send(&[replay::answer(&cmd, json!({}))]).await;
                                }
                            }
                            _ => {
                                played.send(&[replay::answer(&cmd, json!({}))]).await;
                            }
                        }
                    }
                }
            }
        };

        let err = outcome.expect_err("settle_gesture must stop on take");
        assert_stopped_by_person(&err, "alice");
        // Verify best-effort `this.disarm()` arrived on the connection when `PendingDisarm` dropped.
        let mut saw_best_effort_disarm = disarm_count >= 2;
        if !saw_best_effort_disarm {
            tokio::select! {
                biased;
                () = &mut connection => {}
                cmd = played.command() => {
                    if cmd["method"] == "Runtime.callFunctionOn"
                        && cmd["params"]["functionDeclaration"]
                            .as_str()
                            .unwrap_or_default()
                            .contains("this.disarm()")
                    {
                        saw_best_effort_disarm = true;
                    }
                }
            }
        }
        assert!(
            saw_best_effort_disarm,
            "dropping PendingDisarm on stopped settle must queue best-effort disarm()"
        );
        assert_eq!(
            driver.work().read(Row::ActionClickCommands),
            cmds_before_stop.expect("settle_gesture started"),
            "dropping PendingDisarm on stopped settle must charge 0 extra C3.commands (AC 8)"
        );
        if let Some(cmd) = held_disarm {
            played
                .send(&[replay::answer(
                    &cmd,
                    json!({ "result": { "type": "object", "value": { "state": "landed" } } }),
                )])
                .await;
        }

        let work = driver.work().clone();
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
        assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    });
}
