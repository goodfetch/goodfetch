//! The guard's check script and the guard name each step alike, and
//! press-and-hold dispatches its full CDP sequence and releases on error.
#![expect(
    clippy::disallowed_methods,
    reason = "unit tests seed Entropy directly (ADR 0059)"
)]

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::connection::{CLOSED, Form};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::settings::{SettingLimit, SettingsLayer};
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};

use super::check::{CHECK, Seen};
use super::{Acted, Action, Landed, Request, SLICE, SentMark, Window, act, human};
use crate::cdp::CdpPage;
use crate::cdp::driver::replay;
use crate::code_sources::CodeSources;
use crate::dialogs::Dialogs;
use crate::gesture_order::GestureOrder;
use crate::human_input::{PageHumanInput, Point, Shapes, Viewport};
use crate::interception::tests::{hold_serving, session_side};
use crate::live_run::{LiveRun, Served, played_page};
use crate::page_events::tests::started;
use crate::page_owner::{PageOwner, tests as page_owner_tests};
use crate::page_reads::Turn;
use crate::placeholders::BoundSecret;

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

/// Human-like `Fill` and `PressSequentially` route their commands to
/// `C3.commands.human_typing` when human-like input is on while keeping
/// plain `C3.commands.fill` when off (ADR 0140, #1022).
///
/// Covers: story:8-44
#[test]
fn fill_and_press_sequentially_route_to_human_typing_c3_row() {
    let fill = Action::Fill("hello".to_owned());
    let sequential = Action::PressSequentially("world".to_owned());

    assert_eq!(fill.kind(), "fill");
    assert_eq!(fill.commands(false), Row::ActionFillCommands);
    assert_eq!(fill.commands(true), Row::ActionHumanTypingCommands);

    assert_eq!(sequential.kind(), "press_sequentially");
    assert_eq!(sequential.commands(false), Row::ActionFillCommands);
    assert_eq!(sequential.commands(true), Row::ActionHumanTypingCommands);
}

/// Drives `human::press_and_hold` over a scripted CDP connection, returning
/// the sequence of `(event_type, buttons)` dispatched by `Input.dispatchMouseEvent`
/// and whether `press_and_hold` succeeded.
async fn run_press_and_hold(fail_drag: bool) -> (Result<Landed, String>, Vec<(String, i64)>) {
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
    let input = PageHumanInput::new(Entropy::seeded(42), Arc::new(Shapes::GhostCursor));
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
            (target, viewport, Duration::from_millis(350)),
            (&clock, end),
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
    assert!(matches!(ok, Ok(Landed::Landed)), "{ok:?}");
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
        action: Action::Click,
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
        hiding: owner
            .hiding()
            .hidden(&live.run.trace, (page_id, session_id)),
        owner,
        sent: SentMark {
            window: &live.run.send_window,
            lease: None,
        },
        human_input: None,
    }
}

/// Drives `guard::act` against a scripted CDP page on a paused clock so
/// deadline slicing, post-deadline refusal, and `last` preservation are
/// verified deterministically without real wall-clock waits.
#[expect(
    clippy::too_many_lines,
    reason = "single scripted CDP harness for guard check, disarm, and deadline-slicing tests"
)]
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

struct TypingActTrace {
    outcome: Result<Acted, CallError>,
    key_downs: Vec<String>,
    inserted_texts: Vec<String>,
    verify_expected: Vec<String>,
    verify_source_sends: usize,
    elapsed: Duration,
}

#[expect(
    clippy::too_many_lines,
    reason = "scripted CDP harness for human-like fill, pressSequentially, and secret typing tests"
)]
async fn run_typing_act_scripted(
    action: Action,
    timeout: Duration,
    input: Option<PageHumanInput>,
    focused_reply: Value,
    verify_result: bool,
    live: &LiveRun,
) -> TypingActTrace {
    let clock = Clock::paused(SystemTime::UNIX_EPOCH);
    let (driver, mut played, mut connection) = played_page();
    let page_id = PageId("page-1".to_owned());
    let session_id = SessionId("s-1".to_owned());
    let cell = Arc::new(watch::Sender::new(page_id.clone()));
    let parts = page_owner_tests::parts(
        (&cell, &driver, live),
        &Dialogs::default(),
        (
            started(cell.subscribe(), &driver, live),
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
    let request = Request {
        operation: "locator.fill",
        locator: crate::locator::LocatorRef::plain("#field"),
        handle: None,
        action,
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
        hiding: owner
            .hiding()
            .hidden(&live.run.trace, (&page_id, &session_id)),
        owner: &owner,
        sent: SentMark {
            window: &live.run.send_window,
            lease: None,
        },
        human_input: input,
    };

    let start = clock.now();
    let mut key_downs = Vec::new();
    let mut inserted_texts = Vec::new();
    let mut verify_expected = Vec::new();
    let mut verify_source_sends = 0usize;

    let outcome = {
        let running = act(&driver, request, &clock);
        tokio::pin!(running);
        loop {
            tokio::select! {
                biased;
                res = &mut running => break res,
                () = &mut connection => panic!("scripted page connection ended early"),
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
                            let decl = command["params"]["functionDeclaration"]
                                .as_str()
                                .unwrap_or_default();
                            if decl.contains("function verifyFill(") {
                                verify_source_sends += 1;
                            }
                            if decl.contains("this.check(") {
                                played
                                    .send(&[replay::answer(
                                        &command,
                                        json!({ "result": { "type": "object", "value": focused_reply } }),
                                    )])
                                    .await;
                            } else if decl.contains("this.verifyFill(") {
                                assert_eq!(command["params"]["objectId"], json!("guard-1"));
                                if let Some(expected) = command["params"]["arguments"][0]["value"].as_str() {
                                    verify_expected.push(expected.to_owned());
                                }
                                played
                                    .send(&[replay::answer(
                                        &command,
                                        json!({ "result": { "type": "boolean", "value": verify_result } }),
                                    )])
                                    .await;
                            } else {
                                played.send(&[replay::answer(&command, json!({}))]).await;
                            }
                        }
                        "Input.dispatchKeyEvent" => {
                            if matches!(
                                command["params"]["type"].as_str(),
                                Some("keyDown" | "rawKeyDown")
                            ) && let Some(key) = command["params"]["key"].as_str()
                            {
                                key_downs.push(key.to_owned());
                            }
                            played.send(&[replay::answer(&command, json!({}))]).await;
                        }
                        "Input.insertText" => {
                            if let Some(text) = command["params"]["text"].as_str() {
                                inserted_texts.push(text.to_owned());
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
    let elapsed = clock.now().saturating_duration_since(start);
    session_tasks.cancel();
    session_tasks.stop().await;
    drop((owner, driver, played));
    connection.await;
    TypingActTrace {
        outcome,
        key_downs,
        inserted_texts,
        verify_expected,
        verify_source_sends,
        elapsed,
    }
}

/// Human-like `Fill` and `PressSequentially` type key by key with corrected
/// neighbouring-key slips, invoke `verifyFill` by kept guard bundle handle
/// (zero source resends), restore the exact requested value if `verifyFill`
/// reports a mismatch, and finish inside a short `timeout.action` deadline
/// (ADR 0035, ADR 0140, #1022).
///
/// Covers: story:8-44
#[test]
fn human_fill_and_press_sequentially_recheck_via_guard_bundle_within_short_deadline() {
    let runtime = goodfetch_test_support::runtime();
    let env = TestEnv::new();
    runtime.block_on(async {
        let (live, engine) = LiveRun::start(&env).await;
        let ((), ()) = tokio::join!(engine, async move {
            let text = "the quick brown fox jumps over the lazy dog 1234567890";
            let short_timeout = Duration::from_millis(250);
            let slipping_seed = (0..100_u64)
                .find(|&seed| {
                    crate::human_input::HumanInput::new(
                        Entropy::seeded(seed),
                        Arc::new(Shapes::GhostCursor),
                    )
                    .typing(text, short_timeout)
                    .iter()
                    .any(|step| matches!(step.kind, crate::human_input::KeyKind::Backspace))
                })
                .expect("a seed in 0..100 slips on text");

            // 1. Human-like `Fill`: slips corrected, verified by handle, inside short deadline.
            let fill_input = PageHumanInput::new(
                Entropy::seeded(slipping_seed),
                Arc::new(Shapes::GhostCursor),
            );
            let fill_trace = run_typing_act_scripted(
                Action::Fill(text.to_owned()),
                short_timeout,
                Some(fill_input),
                json!({ "state": "focused", "frame_url": "https://access.test/pointer" }),
                true,
                &live,
            )
            .await;
            assert!(fill_trace.outcome.is_ok(), "{:?}", fill_trace.outcome);
            assert!(
                fill_trace.key_downs.iter().any(|key| key == "Backspace"),
                "expected at least one corrected slip in keydowns: {:?}",
                fill_trace.key_downs
            );
            assert_eq!(fill_trace.verify_expected, vec![text.to_owned()]);
            assert_eq!(fill_trace.verify_source_sends, 0);
            assert_eq!(fill_trace.inserted_texts, Vec::<String>::new());
            assert!(
                fill_trace.elapsed <= short_timeout,
                "typing exceeded deadline: {:?} > {:?}",
                fill_trace.elapsed,
                short_timeout
            );

            // 2. Human-like `PressSequentially` appends to `before`, and if
            // `verifyFill` reports a mismatch, restores `before + text`.
            let seq_input = PageHumanInput::new(Entropy::seeded(3), Arc::new(Shapes::GhostCursor));
            let seq_trace = run_typing_act_scripted(
                Action::PressSequentially("world 42".to_owned()),
                short_timeout,
                Some(seq_input),
                json!({
                    "state": "focused",
                    "frame_url": "https://access.test/pointer",
                    "before": "hello ",
                }),
                false,
                &live,
            )
            .await;
            assert!(seq_trace.outcome.is_ok(), "{:?}", seq_trace.outcome);
            assert_eq!(seq_trace.verify_expected, vec!["hello world 42".to_owned()]);
            assert_eq!(seq_trace.verify_source_sends, 0);
            assert_eq!(seq_trace.inserted_texts, vec!["hello world 42".to_owned()]);
            assert!(seq_trace.elapsed <= short_timeout);

            drop(live);
        });
    });
}

/// A Secret placeholder typed through human-like `FillSecret` or
/// `PressSequentiallySecret` reaches the field via `Input.insertText` exactly
/// once, never passes the secret into `verifyFill`, and consumes identical
/// typing-model entropy regardless of the secret value — proving the typing
/// model sees only the placeholder (ADR 0092, #1022).
///
/// Covers: story:8-44
#[test]
fn human_fill_secret_reaches_field_once_and_typing_model_never_sees_secret_value() {
    let runtime = goodfetch_test_support::runtime();
    let secret_a = "short";
    let secret_b = "MuchLongerSecretValueWithDigits987654321!";

    let run_one = |secret_value: &'static str, sequential: bool| {
        let env = TestEnv::new();
        runtime.block_on(async move {
            let mut settings = serde_json::Map::new();
            settings.insert(
                "secrets".to_owned(),
                json!({
                    "placeholders": {
                        "site_pw": {
                            "reference": "env:TEST_PW",
                            "domains": ["access.test"]
                        }
                    }
                }),
            );
            let mut vars = BTreeMap::new();
            vars.insert(OsString::from("TEST_PW"), OsString::from(secret_value));
            let (live, engine) = LiveRun::start_with_settings_and_env(&env, settings, vars).await;
            let ((), result) = tokio::join!(engine, async move {
                let bound = BoundSecret::bind(
                    (&live.run.identity, &live.run.engine, &live.run.keys),
                    live.run
                        .identity
                        .settings()
                        .map(goodfetch_engine::settings::RunSettings::resolved),
                    "site_pw",
                    &CodeSources::default(),
                )
                .expect("site_pw binds");
                assert_eq!(bound.placeholder(), "site_pw");
                let action = if sequential {
                    Action::PressSequentiallySecret(Box::new(bound))
                } else {
                    Action::FillSecret(Box::new(bound))
                };
                let input = PageHumanInput::new(Entropy::seeded(77), Arc::new(Shapes::GhostCursor));
                let trace = run_typing_act_scripted(
                    action,
                    Duration::from_millis(500),
                    Some(input.clone()),
                    json!({
                        "state": "focused",
                        "password": true,
                        "frame_url": "https://access.test/pointer",
                    }),
                    true,
                    &live,
                )
                .await;
                let probe = input.typing("after", Duration::from_secs(1)).await;
                drop(live);
                (trace, probe)
            });
            result
        })
    };

    for sequential in [false, true] {
        let (trace_a, probe_a) = run_one(secret_a, sequential);
        let (trace_b, probe_b) = run_one(secret_b, sequential);

        assert!(trace_a.outcome.is_ok(), "{:?}", trace_a.outcome);
        assert!(trace_b.outcome.is_ok(), "{:?}", trace_b.outcome);
        assert_eq!(trace_a.inserted_texts, vec![secret_a.to_owned()]);
        assert_eq!(trace_b.inserted_texts, vec![secret_b.to_owned()]);
        assert_eq!(trace_a.key_downs, Vec::<String>::new());
        assert_eq!(trace_b.key_downs, Vec::<String>::new());
        assert_eq!(trace_a.verify_expected, Vec::<String>::new());
        assert_eq!(trace_b.verify_expected, Vec::<String>::new());
        assert_eq!(
            probe_a, probe_b,
            "typing model entropy must depend solely on the placeholder, never the Secret value"
        );
    }
}
