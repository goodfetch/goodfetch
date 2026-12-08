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
use goodfetch_protocol::page::actions::{InputFile, SelectOption};
use goodfetch_protocol::page::{LocatorBy, LocatorStep, PageId, SessionId};
use goodfetch_protocol::settings::{SettingLimit, SettingsLayer};
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};

use super::check::compact::compact_bundle_into;
use super::check::{
    CHECK, CheckExtras, GUARD_BUNDLE, HOVER_EVENTS, Seen, Target, argument, wait_argument,
};
use super::{Acted, Action, Landed, Request, SLICE, SentMark, Window, act, human};
use crate::cdp::CdpPage;
use crate::cdp::driver::replay;
use crate::dialogs::Dialogs;
use crate::gesture_order::GestureOrder;
use crate::human_input::{PageHumanInput, Point, Shapes, Viewport};
use crate::interception::tests::{hold_serving, session_side};
use crate::live_run::{LiveRun, Served, played_page};
use crate::page_events::tests::started;
use crate::page_owner::{PageOwner, tests as page_owner_tests};
use crate::page_reads::Turn;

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
        hiding: owner
            .hiding()
            .hidden(&live.run.trace, (page_id, session_id)),
        owner,
        sent: SentMark {
            window: &live.run.send_window,
            lease: None,
        },
        human_input: None,
        test_id_attribute: goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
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
    let files = [InputFile {
        name: "a.txt".to_owned(),
        mime_type: Some("text/plain".to_owned()),
        content_base64: "YQ==".to_owned(),
    }];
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
            files: Some(&files),
        },
    );
    assert_eq!(
        serde_json::to_value(&full).expect("full argument serializes"),
        json!({
            "action": "hover",
            "events": ["pointermove", "mousemove", "pointerenter", "mouseenter"],
            "slice": 250,
            "human_scroll": true,
            "force": true,
            "options": options,
            "files": files,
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
        (".row", None, &[]),
        "visible",
        (None, None),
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
        ("", Some(&by), &steps),
        "count",
        (Some(1), Some(5)),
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

/// Short timeouts (`<= SLICE`) reserve headroom on the first unprobed check so
/// fallback closed-root and child-frame probes can still run before deadline.
#[test]
fn check_slice_reserves_headroom_for_first_isolated_probe() {
    assert_eq!(
        super::check_slice(Duration::from_millis(750), true),
        Duration::from_millis(250)
    );
    assert_eq!(
        super::check_slice(Duration::from_millis(200), true),
        Duration::from_millis(100)
    );
    assert_eq!(
        super::check_slice(Duration::from_millis(750), false),
        Duration::from_millis(750)
    );
    assert_eq!(
        super::check_slice(Duration::from_secs(5), false),
        Duration::from_secs(1)
    );
}

/// Proves C2 command budgets through the real `guard::count` (0-match),
/// `guard::ask(IsHidden)`, and `guard::wait` (`hidden`, `detached`, `count`)
/// entry points:
/// - Normal document (`ClosedRootsStatus::None` cached, 0 iframes): **1 CDP
///   command** (`Runtime.callFunctionOn`), 0 `DOM.getDocument`, 0
///   `Page.getFrameTree`.
/// - Closed-root document (`ClosedRootsStatus::Present`, 0 iframes): **2 CDP
///   commands (`<= 3`)** (`DOM.getDocument` + `Runtime.callFunctionOn`), no
///   double-sync and no `Page.getFrameTree`.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies guard::count, guard::ask(IsHidden), and guard::wait command budgets on both normal and closed-root documents"
)]
fn guard_count_ask_and_wait_meet_c2_command_budgets_on_normal_and_closed_root_docs() {
    use goodfetch_protocol::page::waits::{Count, ElementState};

    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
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
        };
        let test_id = goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE;

        // Warm normal document (caches ClosedRootsStatus::None + ChildFramesStatus::None).
        let warmed = run_op!(
            super::count(&driver, &owner, "locator.count", missing, test_id),
            json!({ "state": "count", "count": 0 })
        )
        .expect("warmup count");
        assert_eq!(warmed, 0);

        // 1. Normal document steady-state reads must each be 1 CDP command.
        let before = commands.len();
        let n = run_op!(
            super::count(&driver, &owner, "locator.count", missing, test_id),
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
                &driver,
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

        for (op, awaited, reply) in [
            (
                "locator.wait_for",
                super::Awaited::State(ElementState::Hidden),
                json!({ "state": "ready" }),
            ),
            (
                "locator.wait_for",
                super::Awaited::State(ElementState::Detached),
                json!({ "state": "ready" }),
            ),
            (
                "locator.wait_for_count",
                super::Awaited::Count(Count {
                    min: Some(0),
                    max: Some(0),
                }),
                json!({ "state": "ready", "count": 0 }),
            ),
        ] {
            let before = commands.len();
            let _ = run_op!(
                super::wait(
                    &driver,
                    super::Wait {
                        operation: op,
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
            .expect("normal wait ready");
            assert_eq!(
                &commands[before..],
                ["Runtime.callFunctionOn"],
                "normal doc {op} when ready must send 1 CDP command"
            );
        }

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
            super::count(&driver, &owner, "locator.count", missing, test_id),
            json!({ "state": "count", "count": 0 })
        )
        .expect("closed-root warmup count");

        // Steady-state closed-root reads must send <= 3 commands (exactly 2).
        let before = commands.len();
        let n = run_op!(
            super::count(&driver, &owner, "locator.count", missing, test_id),
            json!({ "state": "count", "count": 0 })
        )
        .expect("closed-root 0-match count");
        assert_eq!(n, 0);
        assert_eq!(
            &commands[before..],
            ["DOM.getDocument", "Runtime.callFunctionOn"],
            "closed-root 0-match guard::count must not double-sync (<= 3 cmds)"
        );

        let before = commands.len();
        let hidden = run_op!(
            super::ask(
                &driver,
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
            ["DOM.getDocument", "Runtime.callFunctionOn"],
            "closed-root guard::ask(IsHidden) must not double-sync (<= 3 cmds)"
        );

        for (op, awaited, reply) in [
            (
                "locator.wait_for",
                super::Awaited::State(ElementState::Hidden),
                json!({ "state": "ready" }),
            ),
            (
                "locator.wait_for",
                super::Awaited::State(ElementState::Detached),
                json!({ "state": "ready" }),
            ),
            (
                "locator.wait_for_count",
                super::Awaited::Count(Count {
                    min: Some(0),
                    max: Some(0),
                }),
                json!({ "state": "ready", "count": 0 }),
            ),
        ] {
            let before = commands.len();
            let _ = run_op!(
                super::wait(
                    &driver,
                    super::Wait {
                        operation: op,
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
            .expect("closed-root wait ready");
            assert_eq!(
                &commands[before..],
                ["DOM.getDocument", "Runtime.callFunctionOn"],
                "closed-root {op} when ready must stay <= 3 CDP commands"
            );
        }

        drop(nav_sub);
        session_tasks.cancel();
        session_tasks.stop().await;
        drop((owner, live, driver, played));
        tokio::join!(engine, connection);
    });
}
