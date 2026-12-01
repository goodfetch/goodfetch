//! Input with no target (ADR 0085): `page.keyboard`, `page.mouse` and
//! `page.touchscreen` against pinned real Chrome for Testing on the local
//! Proving ground. Verifies held modifier and button state across calls,
//! stepped moves, delayed presses and clicks, typed ASCII + non-ASCII
//! text, invalid parameter refusals before the browser, and Provenance's
//! `unguarded_input` entries for every operation.
//!
//! Covers: command:page.keyboard.down, command:page.keyboard.insert-text, command:page.keyboard.press, command:page.keyboard.type, command:page.keyboard.up, command:page.mouse.click, command:page.mouse.dblclick, command:page.mouse.down, command:page.mouse.move, command:page.mouse.up, command:page.mouse.wheel, command:page.touchscreen.tap
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::too_many_lines,
    reason = "each integration test drives one multi-step input sequence on real Chrome"
)]

use std::path::Path;

use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_client::HomeLayout;
use rstest::rstest;
use serde_json::{Map, Value, json};

use crate::handler_page::{RUN, with_handler_page};

const HISTORY: &str = "2.navigation.test";

/// Parses every JSONL entry of `RUN`'s Provenance log under `home`.
#[expect(
    clippy::disallowed_methods,
    reason = "reads a small Run trace file written by the engine during the test"
)]
fn provenance_lines(home: &Path) -> Vec<Value> {
    let path = HomeLayout::of(home).run_trace(RUN, RUN_TRACE_PROVENANCE);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("each provenance line is JSON"))
        .collect()
}

/// The `operation` names of Provenance entries that marked an unguarded
/// input on `(session_id, page_id)`.
fn unguarded_operations(provenance: &[Value], session_id: &str, page_id: &str) -> Vec<String> {
    provenance
        .iter()
        .filter(|entry| {
            entry["action"] == "unguarded_input"
                && entry["session_id"] == json!(session_id)
                && entry["page_id"] == json!(page_id)
        })
        .map(|entry| {
            entry["operation"]
                .as_str()
                .expect("unguarded_input names its operation")
                .to_owned()
        })
        .collect()
}

fn cdp_log_settings() -> Map<String, Value> {
    Map::from_iter([("browser".to_owned(), json!({ "cdp_command_log": true }))])
}

/// Keyboard calls carry held modifiers across calls, split ASCII keys and
/// non-ASCII inserts when typing, honour delays, and mark each call
/// unguarded in Provenance on real Chrome for Testing.
/// Covers: story:5-9, operation:page.keyboard.down, operation:page.keyboard.up, operation:page.keyboard.press, operation:page.keyboard.type, operation:page.keyboard.insert_text
#[test]
fn keyboard_carries_held_modifiers_types_mixed_text_and_marks_provenance() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, cdp_log_settings(), async |program| {
        program.goto(HISTORY, "/").await;
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<input id=\"field\" type=\"text\">';
                        const field = document.getElementById('field');
                        globalThis.keys = [];
                        field.addEventListener('keydown', (e) => {
                            globalThis.keys.push([e.key, e.shiftKey, e.ctrlKey]);
                        });
                        field.focus();
                    }"
                }),
            )
            .await;

        let page = program.page.clone();
        let session = program.session.clone();
        for (method, params) in [
            (
                "page.keyboard.down",
                json!({ "page_id": page, "key": "Shift" }),
            ),
            (
                "page.keyboard.press",
                json!({ "page_id": page, "key": "a" }),
            ),
            (
                "page.keyboard.up",
                json!({ "page_id": page, "key": "Shift" }),
            ),
            (
                "page.keyboard.type",
                json!({ "page_id": page, "text": "aé", "delay": 10 }),
            ),
            (
                "page.keyboard.insert_text",
                json!({ "page_id": page, "text": "hi" }),
            ),
            (
                "page.keyboard.press",
                json!({ "page_id": page, "key": "Control+c", "delay": 5 }),
            ),
        ] {
            let answer = program.call(method, &params).await;
            assert_eq!(answer.get("result"), Some(&json!({})), "{method}: {answer}");
        }

        let observed = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({
                        value: document.getElementById('field').value,
                        keys: globalThis.keys
                    })"
                }),
            )
            .await;
        assert_eq!(
            observed["result"]["value"]["value"],
            json!("Aaéhi"),
            "unexpected input value in Chromium: {observed}"
        );
        let keys = observed["result"]["value"]["keys"]
            .as_array()
            .expect("keys array");
        assert!(
            keys.iter().any(|entry| entry[0] == json!("A")
                || (entry[0] == json!("a") && entry[1] == json!(true))),
            "expected Shift-modified 'a' keydown in Chromium: {keys:?}"
        );
        assert!(
            keys.iter()
                .any(|entry| entry[0] == json!("c") && entry[2] == json!(true)),
            "expected Control-modified 'c' keydown in Chromium: {keys:?}"
        );

        let methods = program.cdp_commands();
        assert!(
            methods.iter().any(|m| m == "Input.dispatchKeyEvent"),
            "expected Input.dispatchKeyEvent in CDP log: {methods:?}"
        );
        assert!(
            methods.iter().any(|m| m == "Input.insertText"),
            "expected Input.insertText in CDP log: {methods:?}"
        );

        let provenance = provenance_lines(&program.home);
        assert_eq!(
            unguarded_operations(&provenance, &session, &page),
            vec![
                "page.keyboard.down",
                "page.keyboard.press",
                "page.keyboard.up",
                "page.keyboard.type",
                "page.keyboard.insert_text",
                "page.keyboard.press",
            ]
        );
    });
}

/// Mouse and touchscreen calls carry held buttons and keyboard modifiers
/// across calls, interpolate stepped moves, and mark every call unguarded
/// in Provenance on real Chrome for Testing.
/// Covers: story:5-9, operation:page.mouse.move, operation:page.mouse.down, operation:page.mouse.up, operation:page.mouse.click, operation:page.mouse.dblclick, operation:page.mouse.wheel, operation:page.touchscreen.tap
#[test]
fn mouse_and_touchscreen_carry_state_and_mark_provenance() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, cdp_log_settings(), async |program| {
        program.goto(HISTORY, "/").await;
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.documentElement.style.margin = '0';
                        document.body.style.margin = '0';
                        document.body.style.width = '400px';
                        document.body.style.height = '400px';
                        globalThis.moves = [];
                        globalThis.wheels = [];
                        globalThis.touches = [];
                        document.addEventListener('mousemove', (e) => {
                            if (e.buttons === 1) globalThis.moves.push([e.clientX, e.clientY, e.buttons]);
                        });
                        document.addEventListener('wheel', (e) => {
                            globalThis.wheels.push([e.clientX, e.clientY, e.deltaX, e.deltaY]);
                        });
                        document.addEventListener('touchstart', (e) => {
                            const t = e.touches[0];
                            globalThis.touches.push([t.clientX, t.clientY, e.shiftKey]);
                        });
                    }"
                }),
            )
            .await;

        let page = program.page.clone();
        let session = program.session.clone();
        for (method, params) in [
            (
                "page.mouse.move",
                json!({ "page_id": page, "x": 10.0, "y": 20.0 }),
            ),
            ("page.mouse.down", json!({ "page_id": page })),
            (
                "page.mouse.move",
                json!({ "page_id": page, "x": 30.0, "y": 40.0, "steps": 2 }),
            ),
            ("page.mouse.up", json!({ "page_id": page })),
            (
                "page.mouse.click",
                json!({ "page_id": page, "x": 5.0, "y": 6.0, "button": "right", "click_count": 2, "delay": 5 }),
            ),
            (
                "page.mouse.dblclick",
                json!({ "page_id": page, "x": 7.0, "y": 8.0 }),
            ),
            (
                "page.mouse.wheel",
                json!({ "page_id": page, "delta_x": 3.0, "delta_y": -12.0 }),
            ),
            (
                "page.keyboard.down",
                json!({ "page_id": page, "key": "Shift" }),
            ),
            (
                "page.touchscreen.tap",
                json!({ "page_id": page, "x": 15.0, "y": 25.0 }),
            ),
        ] {
            let answer = program.call(method, &params).await;
            assert_eq!(answer.get("result"), Some(&json!({})), "{method}: {answer}");
        }

        let observed = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({
                        moves: globalThis.moves,
                        wheels: globalThis.wheels,
                        touches: globalThis.touches
                    })"
                }),
            )
            .await;
        let value = &observed["result"]["value"];
        let moves = value["moves"].as_array().expect("moves array");
        assert!(
            moves.last() == Some(&json!([30, 40, 1])),
            "expected stepped drag to land at (30, 40) with left button held: {observed}"
        );
        assert_eq!(
            value["wheels"],
            json!([[7, 8, 3, -12]]),
            "expected wheel event at (7, 8): {observed}"
        );
        assert_eq!(
            value["touches"],
            json!([[15, 25, true]]),
            "expected Shift-modified touchstart at (15, 25): {observed}"
        );

        let methods = program.cdp_commands();
        let mouse_events = methods
            .iter()
            .filter(|m| m.as_str() == "Input.dispatchMouseEvent")
            .count();
        assert!(
            mouse_events >= 10,
            "expected stepped move + down/up/click/dblclick/wheel Input.dispatchMouseEvent calls, got {mouse_events}"
        );
        assert!(methods.iter().any(|m| m == "Input.dispatchTouchEvent"));

        let provenance = provenance_lines(&program.home);
        assert_eq!(
            unguarded_operations(&provenance, &session, &page),
            vec![
                "page.mouse.move",
                "page.mouse.down",
                "page.mouse.move",
                "page.mouse.up",
                "page.mouse.click",
                "page.mouse.dblclick",
                "page.mouse.wheel",
                "page.keyboard.down",
                "page.touchscreen.tap",
            ]
        );
    });
}

/// Out-of-range counts and unknown keys fail with `invalid_params` before
/// sending any input to the browser.
#[rstest]
#[case::unknown_key("page.keyboard.down", json!({ "key": "NotAKey" }))]
#[case::too_many_steps("page.mouse.move", json!({ "x": 1.0, "y": 2.0, "steps": 1001 }))]
#[case::zero_clicks_down("page.mouse.down", json!({ "click_count": 0 }))]
#[case::too_many_clicks("page.mouse.click", json!({ "x": 1.0, "y": 2.0, "click_count": 11 }))]
fn invalid_input_params_are_refused_before_the_browser(
    #[case] method: &str,
    #[case] mut params: Value,
) {
    let gate = RecordingGate::new();
    with_handler_page(&gate, cdp_log_settings(), async |program| {
        let page = program.page.clone();
        let session = program.session.clone();
        params["page_id"] = json!(page);

        let answer = program.call(method, &params).await;

        assert_eq!(
            answer["error"]["code"],
            json!(ProtocolFailure::InvalidParams.code()),
            "{answer}"
        );
        assert!(
            !program
                .cdp_commands()
                .iter()
                .any(|cmd| cmd.starts_with("Input.")),
            "refused call must not send Input.* commands"
        );
        let provenance = provenance_lines(&program.home);
        assert!(
            unguarded_operations(&provenance, &session, &page).is_empty(),
            "{provenance:?}"
        );
    });
}
