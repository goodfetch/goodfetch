//! Real-Chromium integration tests for Playwright's one-round-trip locator
//! getters, state questions, and non-waiting `all*` reads (ADRs 0085, 0121,
//! and 0140; spec #576, ticket #3281).
//!
//! Covers: story:5-32, story:5-33

use std::path::Path;
use std::time::{Duration, Instant};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::transport::{self, Network};
use goodfetch_protocol::home::RUN_TRACE_CDP_COMMANDS;
use goodfetch_protocol::page::{FrameLocator, Locator, PageId};
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{Canaries, Output, ProvingGround, SecretKind, TestEnv, browser_cache};
use serde_json::{Map, Value, json};

use crate::handler_page::{
    Program, RUN, RealRpcClient, dependencies, proving_ground_settings, real_collie_engine,
    with_handler_page,
};

const READS_HOST: &str = "36.actionability.test";
const CLEAN_UP_HOST: &str = "clean-up.test";

/// Reads all CDP command log entries written so far for [`RUN`].
#[expect(
    clippy::disallowed_methods,
    reason = "reads the Run trace CDP command log file produced by browser.cdp_command_log in tests"
)]
fn cdp_log_methods(home: &Path) -> Vec<String> {
    let path = HomeLayout::of(home).run_trace(RUN, RUN_TRACE_CDP_COMMANDS);
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|entry| entry["method"].as_str().map(str::to_owned))
        .collect()
}

/// Waits until the asynchronous CDP command log writer has stopped appending
/// post-navigation background commands (at least 150 ms of quiet), returning
/// the settled command count.
#[expect(
    clippy::disallowed_methods,
    reason = "waits for background post-navigation CDP log flushes to settle before snapshotting a single read's commands"
)]
async fn wait_cdp_log_quiet(home: &Path) -> usize {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_len = cdp_log_methods(home).len();
    let mut quiet_since = Instant::now();
    loop {
        tokio::task::yield_now().await;
        let len = cdp_log_methods(home).len();
        if len != last_len {
            last_len = len;
            quiet_since = Instant::now();
        } else if quiet_since.elapsed() >= Duration::from_millis(150) || Instant::now() >= deadline
        {
            return len;
        }
    }
}

/// Waits until the asynchronous CDP command log writer has flushed the
/// command(s) of a call and settled, returning the methods written after
/// `before`.
#[expect(
    clippy::disallowed_methods,
    reason = "polls a real browser Run trace file flushed asynchronously by the trace writer"
)]
async fn new_cdp_methods_since(home: &Path, before: usize) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let all = cdp_log_methods(home);
        if all.len() > before || Instant::now() >= deadline {
            let _ = wait_cdp_log_quiet(home).await;
            return cdp_log_methods(home).into_iter().skip(before).collect();
        }
        tokio::task::yield_now().await;
    }
}

/// Calls `method` on `selector` on `page` and asserts `result.value == want`.
async fn assert_locator_value(
    program: &mut Program,
    page: &str,
    method: &str,
    selector: &str,
    want: Value,
) {
    let reply = program
        .call(
            method,
            &json!({ "locator": { "page_id": page, "selector": selector } }),
        )
        .await;
    assert_eq!(
        reply["result"]["value"], want,
        "{method}({selector}): {reply}"
    );
}

/// Exercises every locator getter, state question, `all*` read, and
/// main-viewport-translated `bounding_box` inside one child frame.
async fn assert_frame_getters(
    program: &mut Program,
    page_id: &PageId,
    owner_sel: &str,
    frame: &FrameLocator,
    input_sel: &str,
    val: &str,
) {
    let filled = program
        .call(
            "locator.fill",
            &json!({ "locator": frame.locator(input_sel), "value": val }),
        )
        .await;
    assert!(filled.get("result").is_some(), "{filled}");

    let read_val = program
        .call(
            "locator.input_value",
            &json!({ "locator": frame.locator(input_sel) }),
        )
        .await;
    assert_eq!(read_val["result"]["value"], json!(val), "{read_val}");

    let editable = program
        .call(
            "locator.is_editable",
            &json!({ "locator": frame.locator(input_sel) }),
        )
        .await;
    assert_eq!(editable["result"]["value"], json!(true), "{editable}");

    let btn = frame.locator("#shared-btn");
    let tc = program
        .call("locator.text_content", &json!({ "locator": btn }))
        .await;
    assert!(
        tc["result"]["value"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "{tc}"
    );

    let it = program
        .call("locator.inner_text", &json!({ "locator": btn }))
        .await;
    assert!(
        it["result"]["value"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "{it}"
    );

    let ih = program
        .call("locator.inner_html", &json!({ "locator": btn }))
        .await;
    assert!(
        ih["result"]["value"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "{ih}"
    );

    let attr_id = program
        .call(
            "locator.get_attribute",
            &json!({ "locator": btn, "name": "id" }),
        )
        .await;
    assert_eq!(attr_id["result"]["value"], json!("shared-btn"), "{attr_id}");

    let attr_none = program
        .call(
            "locator.get_attribute",
            &json!({ "locator": btn, "name": "data-absent" }),
        )
        .await;
    assert_eq!(attr_none["result"], json!({ "value": null }), "{attr_none}");

    let enabled = program
        .call("locator.is_enabled", &json!({ "locator": btn }))
        .await;
    assert_eq!(enabled["result"]["value"], json!(true), "{enabled}");

    let all_tc = program
        .call("locator.all_text_contents", &json!({ "locator": btn }))
        .await;
    assert_eq!(
        all_tc["result"]["values"].as_array().map(Vec::len),
        Some(1),
        "{all_tc}"
    );

    let all_it = program
        .call("locator.all_inner_texts", &json!({ "locator": btn }))
        .await;
    assert_eq!(
        all_it["result"]["values"].as_array().map(Vec::len),
        Some(1),
        "{all_it}"
    );

    let owner_box = program
        .call(
            "locator.bounding_box",
            &json!({ "locator": Locator::new(page_id.clone(), owner_sel) }),
        )
        .await;
    let btn_box = program
        .call("locator.bounding_box", &json!({ "locator": btn }))
        .await;
    let owner_y = owner_box["result"]["value"]["y"]
        .as_f64()
        .expect("iframe y");
    let btn_y = btn_box["result"]["value"]["y"]
        .as_f64()
        .expect("child button y");
    assert!(
        btn_y >= owner_y - 1.0,
        "child frame bounding_box y ({btn_y}) should be translated to main viewport (>= iframe y {owner_y}): owner={owner_box}, btn={btn_box}"
    );
}

/// AC1: Non-waiting reads on an absent element return their specified result
/// immediately even during a continuous `requestAnimationFrame` redraw, and
/// cancelling a waiting read leaves no residual waiter.
///
/// Covers: `story:5-32`, `story:5-33`, `operation:locator.is_visible`,
/// `operation:locator.is_hidden`, `operation:locator.count`,
/// `operation:locator.all_text_contents`, `operation:locator.all_inner_texts`,
/// `operation:locator.text_content`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "measures real wall-clock latency to verify absent reads return immediately instead of waiting out a 10s action timeout"
)]
fn absent_reads_answer_immediately_during_redraw_and_cancel_leaves_no_waiter() {
    let gate = RecordingGate::new();
    let settings = Map::from_iter([("timeout".to_owned(), json!({ "action": 10_000 }))]);
    with_handler_page(&gate, settings, async |program| {
        program.goto(READS_HOST, "/table").await;
        program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__startRedraw()" }),
            )
            .await;

        let page = program.page.clone();
        let absent = json!({ "page_id": page, "selector": "#never-appears" });

        let started = Instant::now();
        let vis = program
            .call("locator.is_visible", &json!({ "locator": absent }))
            .await;
        let hid = program
            .call("locator.is_hidden", &json!({ "locator": absent }))
            .await;
        let cnt = program
            .call("locator.count", &json!({ "locator": absent }))
            .await;
        let all_tc = program
            .call("locator.all_text_contents", &json!({ "locator": absent }))
            .await;
        let all_it = program
            .call("locator.all_inner_texts", &json!({ "locator": absent }))
            .await;
        let elapsed = started.elapsed();

        assert_eq!(vis["result"]["value"], json!(false), "{vis}");
        assert_eq!(hid["result"]["value"], json!(true), "{hid}");
        assert_eq!(cnt["result"]["count"], json!(0), "{cnt}");
        assert_eq!(all_tc["result"]["values"], json!([]), "{all_tc}");
        assert_eq!(all_it["result"]["values"], json!([]), "{all_it}");
        assert!(
            elapsed < Duration::from_secs(3),
            "five absent non-waiting reads must not wait for 10s timeout.action (took {elapsed:?})"
        );

        // Confirm the redraw loop is actually running during the reads.
        let ticks = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__redrawTicks" }),
            )
            .await;
        assert!(
            ticks["result"]["value"].as_u64().unwrap_or(0) > 0,
            "expected active redraw ticks: {ticks}"
        );

        // Explicit cancellation of a waiting read must cancel promptly and leave
        // no residual waiter blocking subsequent reads.
        let cancel_started = Instant::now();
        let pending_id = program
            .request("locator.text_content", &json!({ "locator": absent }))
            .await;
        // Synchronize via a concurrent immediate read so `pending_id` is in flight
        // before cancelling, without relying on a sleep.
        let sync_count = program
            .call(
                "locator.count",
                &json!({ "locator": { "page_id": page, "selector": "#redraw-stage" } }),
            )
            .await;
        assert_eq!(sync_count["result"]["count"], json!(1), "{sync_count}");
        program
            .notify("$/cancel", &json!({ "id": pending_id }))
            .await;
        let cancelled = program.answer(pending_id).await;
        let cancel_elapsed = cancel_started.elapsed();

        assert_eq!(
            cancelled["error"]["data"]["code"],
            json!("call_cancelled"),
            "cancelled read should return call_cancelled: {cancelled}"
        );
        assert!(
            cancel_elapsed < Duration::from_secs(3),
            "cancelled read should settle promptly (took {cancel_elapsed:?})"
        );

        // Subsequent immediate read succeeds cleanly right after cancellation.
        let after = program
            .call(
                "locator.all_text_contents",
                &json!({ "locator": { "page_id": page, "selector": ".dup-cell" } }),
            )
            .await;
        assert_eq!(
            after["result"]["values"],
            json!(["First Dup", "Second Dup"]),
            "{after}"
        );
    });
}

/// AC2: A getter over a 200-cell table costs exactly one CDP round trip on the
/// CDP command log (`Runtime.callFunctionOn`, zero extra world creations), and
/// an absent attribute returns explicit `null`.
///
/// Covers: `story:5-32`, `story:5-33`, `operation:locator.all_text_contents`,
/// `operation:locator.all_inner_texts`, `operation:locator.count`,
/// `operation:locator.get_attribute`
#[test]
fn table_200_cells_reads_in_one_cdp_round_trip_and_absent_attribute_is_null() {
    let gate = RecordingGate::new();
    let settings = Map::from_iter([
        ("browser".to_owned(), json!({ "cdp_command_log": true })),
        ("consent".to_owned(), json!({ "handling": "off" })),
        ("live_view".to_owned(), json!({ "hiding": "off" })),
    ]);
    with_handler_page(&gate, settings, async |program| {
        program.goto(READS_HOST, "/table").await;
        let page = program.page.clone();
        let cells = json!({ "page_id": page, "selector": "#grid-200 td" });

        // Warm up the document's guard world once and let background
        // post-navigation tasks settle so steady-state reads create zero worlds
        // and send exactly one command each.
        let warm = program
            .call("locator.count", &json!({ "locator": cells }))
            .await;
        assert_eq!(warm["result"]["count"], json!(200), "{warm}");
        let before = wait_cdp_log_quiet(&program.home).await;

        let expected: Vec<String> = (1..=20)
            .flat_map(|r| (1..=10).map(move |c| format!("R{r}C{c}")))
            .collect();

        // 1. all_text_contents over 200 cells -> 1 CDP command, 0 world creations.
        let tc = program
            .call("locator.all_text_contents", &json!({ "locator": cells }))
            .await;
        let tc_cmds = new_cdp_methods_since(&program.home, before).await;
        assert_eq!(tc["result"]["values"], json!(expected), "{tc}");
        assert_eq!(
            tc_cmds,
            vec!["Runtime.callFunctionOn"],
            "200-cell all_text_contents must cost exactly one CDP command: {tc_cmds:?}"
        );

        // 2. all_inner_texts over 200 cells -> 1 CDP command, 0 world creations.
        let before = cdp_log_methods(&program.home).len();
        let it = program
            .call("locator.all_inner_texts", &json!({ "locator": cells }))
            .await;
        let it_cmds = new_cdp_methods_since(&program.home, before).await;
        assert_eq!(it["result"]["values"], json!(expected), "{it}");
        assert_eq!(
            it_cmds,
            vec!["Runtime.callFunctionOn"],
            "200-cell all_inner_texts must cost exactly one CDP command: {it_cmds:?}"
        );

        // 3. count over 200 cells -> 1 CDP command.
        let before = cdp_log_methods(&program.home).len();
        let cnt = program
            .call("locator.count", &json!({ "locator": cells }))
            .await;
        let cnt_cmds = new_cdp_methods_since(&program.home, before).await;
        assert_eq!(cnt["result"]["count"], json!(200), "{cnt}");
        assert_eq!(
            cnt_cmds,
            vec!["Runtime.callFunctionOn"],
            "200-cell count must cost exactly one CDP command: {cnt_cmds:?}"
        );

        // 4. get_attribute for absent attribute -> explicit JSON null, 1 CDP command.
        let attr_el = json!({ "page_id": page, "selector": "#attr-el" });
        let before = cdp_log_methods(&program.home).len();
        let missing = program
            .call(
                "locator.get_attribute",
                &json!({ "locator": attr_el, "name": "data-missing" }),
            )
            .await;
        let attr_cmds = new_cdp_methods_since(&program.home, before).await;
        assert_eq!(missing["result"], json!({ "value": null }), "{missing}");
        assert_eq!(
            attr_cmds,
            vec!["Runtime.callFunctionOn"],
            "get_attribute must cost exactly one CDP command: {attr_cmds:?}"
        );

        let present = program
            .call(
                "locator.get_attribute",
                &json!({ "locator": attr_el, "name": "data-present" }),
            )
            .await;
        assert_eq!(present["result"]["value"], json!("yes"), "{present}");

        let empty = program
            .call(
                "locator.get_attribute",
                &json!({ "locator": attr_el, "name": "data-empty" }),
            )
            .await;
        assert_eq!(empty["result"]["value"], json!(""), "{empty}");

        let bool_attr = program
            .call(
                "locator.get_attribute",
                &json!({ "locator": attr_el, "name": "disabled" }),
            )
            .await;
        assert_eq!(bool_attr["result"]["value"], json!(""), "{bool_attr}");
    });
}

/// AC2 + ADR 0085: Every single-element getter and state question (`text_content`,
/// `inner_text`, `inner_html`, `input_value`, `get_attribute`, `bounding_box`,
/// `is_enabled`, `is_disabled`, `is_checked`, `is_editable`), label retargeting,
/// `target_unsupported` on wrong kind, waiting for unique attachment, deadline
/// errors (`target_not_unique`, `deadline_exceeded`), open/closed shadow roots,
/// and never scrolling off-screen targets.
///
/// Covers: `story:5-32`, `story:5-33`, `operation:locator.text_content`,
/// `operation:locator.inner_text`, `operation:locator.inner_html`,
/// `operation:locator.input_value`, `operation:locator.get_attribute`,
/// `operation:locator.bounding_box`, `operation:locator.is_enabled`,
/// `operation:locator.is_disabled`, `operation:locator.is_checked`,
/// `operation:locator.is_editable`
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "single real-Chromium browser session exercising all 10 single-element getters, label retargeting, wrong-kind refusals, shadow roots, and waiting deadlines"
)]
fn single_element_getters_and_state_questions_follow_playwright_semantics() {
    let gate = RecordingGate::new();
    let settings = Map::from_iter([("timeout".to_owned(), json!({ "action": 400 }))]);
    with_handler_page(&gate, settings, async |program| {
        program.goto(READS_HOST, "/table").await;
        let page = program.page.clone();
        let loc = |selector: &str| json!({ "page_id": page, "selector": selector });

        // text_content includes display:none text; inner_text omits it.
        let tc = program
            .call(
                "locator.text_content",
                &json!({ "locator": loc("#text-sample") }),
            )
            .await;
        assert_eq!(
            tc["result"]["value"],
            json!("Visible SecretHidden Bold"),
            "{tc}"
        );
        let it = program
            .call(
                "locator.inner_text",
                &json!({ "locator": loc("#text-sample") }),
            )
            .await;
        assert_eq!(it["result"]["value"], json!("Visible Bold"), "{it}");

        // inner_html returns raw element markup.
        let ih = program
            .call(
                "locator.inner_html",
                &json!({ "locator": loc("#html-sample") }),
            )
            .await;
        assert_eq!(
            ih["result"]["value"],
            json!("<em>Hello</em> <span>World</span>"),
            "{ih}"
        );

        // input_value works on input, textarea, select, and follows <label>.
        assert_locator_value(
            program,
            &page,
            "locator.input_value",
            "#user-name",
            json!("Alice"),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.input_value",
            "#name-label",
            json!("Alice"),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.input_value",
            "#bio-field",
            json!("Line 1"),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.input_value",
            "#role-select",
            json!("editor"),
        )
        .await;
        // input_value fails immediately with target_unsupported on non-form element.
        let bad_input = program
            .call("locator.input_value", &json!({ "locator": loc("#plain") }))
            .await;
        assert_eq!(
            bad_input["error"]["data"]["code"],
            json!("target_unsupported"),
            "{bad_input}"
        );

        // bounding_box returns geometry for visible element, null for display:none,
        // and reads off-screen element without scrolling the viewport.
        let bbox = program
            .call(
                "locator.bounding_box",
                &json!({ "locator": loc("#box-target") }),
            )
            .await;
        assert_eq!(bbox["result"]["value"]["width"], json!(120.0), "{bbox}");
        assert_eq!(bbox["result"]["value"]["height"], json!(40.0), "{bbox}");

        let hidden_bbox = program
            .call(
                "locator.bounding_box",
                &json!({ "locator": loc("#hidden-box") }),
            )
            .await;
        assert_eq!(
            hidden_bbox["result"],
            json!({ "value": null }),
            "{hidden_bbox}"
        );

        let below_bbox = program
            .call(
                "locator.bounding_box",
                &json!({ "locator": loc("#below-fold") }),
            )
            .await;
        assert!(
            below_bbox["result"]["value"]["y"].as_f64().unwrap_or(0.0) > 1500.0,
            "off-screen element should have y > 1500: {below_bbox}"
        );
        let scroll_y = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.scrollY" }),
            )
            .await;
        assert_eq!(
            scroll_y["result"]["value"],
            json!(0),
            "bounding_box must never scroll the page: {scroll_y}"
        );

        // is_enabled / is_disabled (including aria-disabled and <label> retargeting).
        assert_locator_value(
            program,
            &page,
            "locator.is_enabled",
            "#enabled-btn",
            json!(true),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_disabled",
            "#enabled-btn",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_enabled",
            "#disabled-btn",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_disabled",
            "#disabled-btn",
            json!(true),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_enabled",
            "#aria-disabled-btn",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_disabled",
            "#aria-disabled-btn",
            json!(true),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_enabled",
            "#disabled-label",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_disabled",
            "#disabled-label",
            json!(true),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_enabled",
            "#name-label",
            json!(true),
        )
        .await;

        // is_checked on checkboxes, radios, ARIA checkables, <label>, and target_unsupported on <div>.
        assert_locator_value(
            program,
            &page,
            "locator.is_checked",
            "#checked-cb",
            json!(true),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_checked",
            "#cb-label",
            json!(true),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_checked",
            "#unchecked-cb",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_checked",
            "#radio-on",
            json!(true),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_checked",
            "#radio-off",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_checked",
            "#aria-cb",
            json!(true),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_checked",
            "#aria-switch-off",
            json!(false),
        )
        .await;
        let bad_checked = program
            .call("locator.is_checked", &json!({ "locator": loc("#plain") }))
            .await;
        assert_eq!(
            bad_checked["error"]["data"]["code"],
            json!("target_unsupported"),
            "{bad_checked}"
        );

        // is_editable on inputs, readonly, disabled, textarea, contenteditable, label, plain div.
        assert_locator_value(
            program,
            &page,
            "locator.is_editable",
            "#user-name",
            json!(true),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_editable",
            "#name-label",
            json!(true),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_editable",
            "#bio-field",
            json!(true),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_editable",
            "#editable-div",
            json!(true),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_editable",
            "#ro-input",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_editable",
            "#disabled-input",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_editable",
            "#disabled-label",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_editable",
            "#plain",
            json!(false),
        )
        .await;

        // Open and closed author shadow roots are both reached by getters (ADR 0121).
        let open_text = program
            .call(
                "locator.text_content",
                &json!({ "locator": loc("#open-shadow-text") }),
            )
            .await;
        assert_eq!(
            open_text["result"]["value"],
            json!("Open Shadow Text"),
            "{open_text}"
        );
        let closed_text = program
            .call(
                "locator.text_content",
                &json!({ "locator": loc("#closed-shadow-text") }),
            )
            .await;
        assert_eq!(
            closed_text["result"]["value"],
            json!("Closed Shadow Text"),
            "{closed_text}"
        );
        let closed_attr = program
            .call(
                "locator.get_attribute",
                &json!({ "locator": loc("#closed-shadow-text"), "name": "data-shadow" }),
            )
            .await;
        assert_eq!(
            closed_attr["result"]["value"],
            json!("closed"),
            "{closed_attr}"
        );

        // Waiting for delayed attachment succeeds within timeout.action.
        program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__scheduleDelayed(100)" }),
            )
            .await;
        let delayed = program
            .call(
                "locator.text_content",
                &json!({ "locator": loc("#delayed-target") }),
            )
            .await;
        assert_eq!(
            delayed["result"]["value"],
            json!("Arrived Late"),
            "{delayed}"
        );

        // Persistent ambiguity raises target_not_unique at deadline; persistent
        // absence raises deadline_exceeded with waited_for = target_attached.
        let ambig = program
            .call(
                "locator.text_content",
                &json!({ "locator": loc(".dup-cell") }),
            )
            .await;
        assert_eq!(
            ambig["error"]["data"]["code"],
            json!("target_not_unique"),
            "{ambig}"
        );
        let missing = program
            .call(
                "locator.text_content",
                &json!({ "locator": loc("#still-missing") }),
            )
            .await;
        assert_eq!(
            missing["error"]["data"]["code"],
            json!("deadline_exceeded"),
            "{missing}"
        );
        assert_eq!(
            missing["error"]["data"]["waited_for"],
            json!("target_attached"),
            "{missing}"
        );
    });
}

/// AC3: Reading the Proving ground's 1,000-row virtualized list returns only
/// its rendered rows and never scrolls the list container or the window.
///
/// Covers: `story:5-32`, `story:5-33`, `operation:locator.all_text_contents`,
/// `operation:locator.all_inner_texts`, `operation:locator.count`,
/// `operation:locator.get_attribute`, `operation:locator.bounding_box`
#[test]
fn virtualized_list_read_returns_only_rendered_rows_and_does_not_scroll() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(READS_HOST, "/").await;
        let page = program.page.clone();
        let rows = json!({ "page_id": page, "selector": ".vrow" });

        let declared = program
            .call(
                "locator.get_attribute",
                &json!({ "locator": { "page_id": page, "selector": "#scroller" }, "name": "aria-rowcount" }),
            )
            .await;
        assert_eq!(declared["result"]["value"], json!("1000"), "{declared}");

        let count = program
            .call("locator.count", &json!({ "locator": rows }))
            .await;
        let rendered_count = count["result"]["count"].as_u64().unwrap_or(0);
        assert!(
            (5..50).contains(&rendered_count),
            "expected small rendered window out of 1,000 rows, got {rendered_count}: {count}"
        );

        let all_tc = program
            .call("locator.all_text_contents", &json!({ "locator": rows }))
            .await;
        let tc_values = all_tc["result"]["values"].as_array().expect("values array");
        assert_eq!(tc_values.len() as u64, rendered_count, "{all_tc}");
        assert_eq!(tc_values[0], json!("Row 1"), "{all_tc}");

        let all_it = program
            .call("locator.all_inner_texts", &json!({ "locator": rows }))
            .await;
        assert_eq!(all_it["result"]["values"], json!(tc_values), "{all_it}");

        // Reading an off-screen element below the fold also does not scroll.
        let below = program
            .call(
                "locator.bounding_box",
                &json!({ "locator": { "page_id": page, "selector": "#below-fold" } }),
            )
            .await;
        assert!(
            below["result"]["value"]["y"].as_f64().unwrap_or(0.0) > 1500.0,
            "{below}"
        );

        let scroll_state = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => ({ top: document.getElementById('scroller').scrollTop, y: window.scrollY, events: window.__scrollEvents })" }),
            )
            .await;
        assert_eq!(
            scroll_state["result"]["value"],
            json!({ "top": 0, "y": 0, "events": 0 }),
            "reads must never scroll the virtualized list or window: {scroll_state}"
        );

        // Scroll programmatically to the middle window (~Row 501), wait for
        // Chromium's native async `scroll` event to settle before resetting the
        // counter, and confirm subsequent reads return only that middle window
        // without scrolling.
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "async () => { const s = document.getElementById('scroller'); s.scrollTop = 15000; await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))); window.__scrollEvents = 0; }"
                }),
            )
            .await;
        let mid_tc = program
            .call("locator.all_text_contents", &json!({ "locator": rows }))
            .await;
        let mid_values = mid_tc["result"]["values"]
            .as_array()
            .expect("mid values array");
        assert!(
            (5..50).contains(&mid_values.len()),
            "middle window should only contain rendered rows: {mid_tc}"
        );
        assert!(
            mid_values.iter().any(|v| v == &json!("Row 501")),
            "middle window should contain Row 501: {mid_tc}"
        );
        assert!(
            !mid_values.iter().any(|v| v == &json!("Row 1")),
            "middle window must not include unrendered Row 1: {mid_tc}"
        );
        let after_mid = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => ({ top: document.getElementById('scroller').scrollTop, events: window.__scrollEvents })" }),
            )
            .await;
        assert_eq!(
            after_mid["result"]["value"],
            json!({ "top": 15000, "events": 0 }),
            "read must preserve caller's scroll position: {after_mid}"
        );
    });
}

/// Frame locators across same-origin and cross-origin OOPIF frames work with
/// getters, state questions, `all*` reads, and main-viewport `bounding_box`
/// coordinate translation.
///
/// Covers: `story:5-32`, `story:5-33`, `operation:locator.text_content`,
/// `operation:locator.inner_text`, `operation:locator.inner_html`,
/// `operation:locator.input_value`, `operation:locator.get_attribute`,
/// `operation:locator.bounding_box`, `operation:locator.is_enabled`,
/// `operation:locator.is_editable`, `operation:locator.all_text_contents`,
/// `operation:locator.all_inner_texts`
#[test]
fn frame_locators_support_all_getters_and_offset_bounding_box() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(CLEAN_UP_HOST, "/frame-locators").await;
        let page_id = PageId(program.page.clone());
        let same_frame = FrameLocator::new(page_id.clone(), Some("#same-origin"));
        let cross_frame = FrameLocator::new(page_id.clone(), Some("#cross-origin"));

        assert_frame_getters(
            program,
            &page_id,
            "#same-origin",
            &same_frame,
            "#same-input",
            "same-read",
        )
        .await;
        assert_frame_getters(
            program,
            &page_id,
            "#cross-origin",
            &cross_frame,
            "#cross-input",
            "oopif-read",
        )
        .await;
    });
}

/// Reads an iframe owner's content-box viewport origin `(x, y)` in CSS pixels
/// from `getBoundingClientRect()` plus its border and padding.
async fn iframe_content_origin(program: &mut Program, owner_sel: &str) -> (f64, f64) {
    let reply = program
        .on_page(
            "page.evaluate",
            json!({
                "function": "(sel) => { const el = document.querySelector(sel); const r = el.getBoundingClientRect(); const s = getComputedStyle(el); const n = (v) => Number.parseFloat(v) || 0; return { x: r.left + n(s.borderLeftWidth) + n(s.paddingLeft), y: r.top + n(s.borderTopWidth) + n(s.paddingTop) }; }",
                "arg": owner_sel,
            }),
        )
        .await;
    let x = reply["result"]["value"]["x"].as_f64().expect("owner x");
    let y = reply["result"]["value"]["y"].as_f64().expect("owner y");
    (x, y)
}

/// Reads an element's frame-local `getBoundingClientRect()` through
/// `locator.evaluate_all`.
async fn frame_local_rect(program: &mut Program, locator: &Locator) -> (f64, f64, f64, f64) {
    let reply = program
        .call(
            "locator.evaluate_all",
            &json!({
                "locator": locator,
                "function": "(els) => { const r = els[0].getBoundingClientRect(); return { x: r.x, y: r.y, w: r.width, h: r.height }; }",
                "world": "isolated",
            }),
        )
        .await;
    let v = &reply["result"]["value"];
    (
        v["x"].as_f64().expect("local x"),
        v["y"].as_f64().expect("local y"),
        v["w"].as_f64().expect("local w"),
        v["h"].as_f64().expect("local h"),
    )
}

/// Asserts that `locator.bounding_box` on `locator` inside `owner_sel` matches
/// main-viewport coordinates (`owner_content_origin + local_rect`) without
/// changing `window.scrollY` or firing any `scroll` events.
async fn assert_frame_box_no_scroll(
    program: &mut Program,
    owner_sel: &str,
    locator: &Locator,
    expected_scroll_y: f64,
    min_y: f64,
) {
    let (ox, oy) = iframe_content_origin(program, owner_sel).await;
    let (lx, ly, lw, lh) = frame_local_rect(program, locator).await;
    let bbox = program
        .call("locator.bounding_box", &json!({ "locator": locator }))
        .await;
    let got = &bbox["result"]["value"];
    let gx = got["x"].as_f64().expect("box x");
    let gy = got["y"].as_f64().expect("box y");
    let gw = got["width"].as_f64().expect("box width");
    let gh = got["height"].as_f64().expect("box height");
    assert!(
        gy > min_y,
        "{owner_sel} child bounding_box y ({gy}) should exceed {min_y}: {bbox}"
    );
    assert!(
        (gx - (ox + lx)).abs() <= 1.5
            && (gy - (oy + ly)).abs() <= 1.5
            && (gw - lw).abs() <= 1.5
            && (gh - lh).abs() <= 1.5,
        "{owner_sel} child bounding_box mismatch: got=({gx}, {gy}, {gw}, {gh}) expected=({}, {}, {lw}, {lh})",
        ox + lx,
        oy + ly,
    );
    let scroll = program
        .on_page(
            "page.evaluate",
            json!({ "function": "() => ({ y: window.scrollY, events: window.__scrollEvents })" }),
        )
        .await;
    assert_eq!(
        scroll["result"]["value"]["y"].as_f64(),
        Some(expected_scroll_y),
        "child-frame bounding_box must not scroll main window: {scroll}"
    );
    assert_eq!(
        scroll["result"]["value"]["events"],
        json!(0),
        "child-frame bounding_box must fire 0 scroll events: {scroll}"
    );
}

/// Regression B1 (ADR 0121 / AC3): `locator.bounding_box` inside an off-screen
/// same-origin iframe or cross-origin OOPIF returns accurate main-viewport
/// coordinates (including border/padding and main-window scroll offset) while
/// never scrolling the page (`window.scrollY == 0`, 0 `scroll` events).
///
/// Covers: `story:5-32`, `story:5-33`, `operation:locator.bounding_box`,
/// `operation:locator.evaluate_all`, `operation:locator.text_content`
#[test]
fn offscreen_child_frame_bounding_box_does_not_scroll() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(CLEAN_UP_HOST, "/frame-locators").await;
        let page_id = PageId(program.page.clone());
        let same_btn =
            FrameLocator::new(page_id.clone(), Some("#same-origin")).locator("#shared-btn");
        let cross_btn =
            FrameLocator::new(page_id.clone(), Some("#cross-origin")).locator("#shared-btn");

        // Wait until both iframes have loaded their documents before moving them off-screen.
        let same_ready = program
            .call("locator.text_content", &json!({ "locator": same_btn }))
            .await;
        assert!(same_ready.get("result").is_some(), "{same_ready}");
        let cross_ready = program
            .call("locator.text_content", &json!({ "locator": cross_btn }))
            .await;
        assert!(cross_ready.get("result").is_some(), "{cross_ready}");

        // Push both iframes well below the fold with non-zero border and padding,
        // keep window.scrollY == 0, and count scroll events.
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "async () => { for (const sel of ['#same-origin', '#cross-origin']) { const f = document.querySelector(sel); f.style.display = 'block'; f.style.marginTop = '2000px'; f.style.border = '6px solid #333'; f.style.padding = '4px'; } window.scrollTo(0, 0); await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))); window.__scrollEvents = 0; window.addEventListener('scroll', () => { window.__scrollEvents += 1; }); }"
                }),
            )
            .await;

        assert_frame_box_no_scroll(program, "#same-origin", &same_btn, 0.0, 1900.0).await;
        assert_frame_box_no_scroll(program, "#cross-origin", &cross_btn, 0.0, 3900.0).await;

        // Scroll the main page programmatically and confirm viewport-relative
        // coordinates track scrollY without triggering additional scrolls.
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "async () => { window.scrollTo(0, 500); await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))); window.__scrollEvents = 0; }"
                }),
            )
            .await;

        assert_frame_box_no_scroll(program, "#same-origin", &same_btn, 500.0, 1400.0).await;
        assert_frame_box_no_scroll(program, "#cross-origin", &cross_btn, 500.0, 3400.0).await;
    });
}

/// Regression B3: On a fresh page with no prior closed-shadow sync,
/// `locator.all_text_contents` and `locator.all_inner_texts` discover both
/// declarative (`<template shadowrootmode="closed">`) and imperative
/// (`attachShadow({ mode: "closed" })`) author shadow roots.
///
/// Covers: `story:5-32`, `story:5-33`, `operation:locator.all_text_contents`,
/// `operation:locator.all_inner_texts`
#[test]
fn fresh_page_all_reads_sync_imperative_and_declarative_closed_shadow_roots() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        // Fresh page 1: first read is `all_text_contents`.
        program.goto(READS_HOST, "/closed-shadow").await;
        let page1 = program.page.clone();
        let all_tc = program
            .call(
                "locator.all_text_contents",
                &json!({ "locator": { "page_id": page1, "selector": ".closed-item" } }),
            )
            .await;
        assert_eq!(
            all_tc["result"]["values"],
            json!(["Declarative Hidden One", "Imperative Secret Two"]),
            "fresh-page all_text_contents must discover declarative + imperative closed shadow roots: {all_tc}"
        );

        // Fresh page 2: first read is `all_inner_texts` (no prior sync on this document).
        let opened = program
            .call("run.new_page", &json!({ "run_id": RUN }))
            .await;
        let page2 = opened["result"]["page_id"]
            .as_str()
            .expect("second page_id")
            .to_owned();
        let url = program.proving_ground.url(READS_HOST, "/closed-shadow");
        let went = program
            .call("page.goto", &json!({ "page_id": page2, "url": url }))
            .await;
        assert!(went.get("result").is_some(), "{went}");

        let all_it = program
            .call(
                "locator.all_inner_texts",
                &json!({ "locator": { "page_id": page2, "selector": ".closed-item" } }),
            )
            .await;
        assert_eq!(
            all_it["result"]["values"],
            json!(["Declarative One", "Imperative Two"]),
            "fresh-page all_inner_texts must discover declarative + imperative closed shadow roots: {all_it}"
        );
    });
}

/// Regression B4: Closed author shadow roots (declarative and imperative)
/// inside a same-origin `<iframe>` are discovered through `content_document`.
///
/// Covers: `story:5-32`, `story:5-33`, `operation:locator.all_text_contents`,
/// `operation:locator.all_inner_texts`, `operation:locator.text_content`,
/// `operation:locator.is_enabled`
#[test]
fn same_origin_iframe_closed_shadow_roots_are_discovered() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(READS_HOST, "/closed-shadow").await;
        let page_id = PageId(program.page.clone());
        let iframe = FrameLocator::new(page_id, Some("#closed-iframe"));

        let all_tc = program
            .call(
                "locator.all_text_contents",
                &json!({ "locator": iframe.locator(".iframe-closed-item") }),
            )
            .await;
        assert_eq!(
            all_tc["result"]["values"],
            json!(["Iframe Declarative", "Iframe Imperative"]),
            "{all_tc}"
        );

        let all_it = program
            .call(
                "locator.all_inner_texts",
                &json!({ "locator": iframe.locator(".iframe-closed-item") }),
            )
            .await;
        assert_eq!(
            all_it["result"]["values"],
            json!(["Iframe Declarative", "Iframe Imperative"]),
            "{all_it}"
        );

        let decl_tc = program
            .call(
                "locator.text_content",
                &json!({ "locator": iframe.locator("#iframe-decl-target") }),
            )
            .await;
        assert_eq!(
            decl_tc["result"]["value"],
            json!("Iframe Declarative"),
            "{decl_tc}"
        );

        let imp_tc = program
            .call(
                "locator.text_content",
                &json!({ "locator": iframe.locator("#iframe-closed-target") }),
            )
            .await;
        assert_eq!(
            imp_tc["result"]["value"],
            json!("Iframe Imperative"),
            "{imp_tc}"
        );

        let btn_enabled = program
            .call(
                "locator.is_enabled",
                &json!({ "locator": iframe.locator("#iframe-closed-btn") }),
            )
            .await;
        assert_eq!(btn_enabled["result"]["value"], json!(true), "{btn_enabled}");
    });
}

/// Regression B5: Under `timeout.action = 500ms`, waiting reads discover a
/// dynamically attached closed shadow root (100ms delay), discover a closed
/// shadow root after mid-wait navigation, and report `target_not_unique` (not
/// `deadline_exceeded` / `target_attached`) when 0->2 elements attach
/// mid-slice.
///
/// Covers: `story:5-32`, `story:5-33`, `operation:locator.text_content`
#[test]
fn waiting_read_discovers_dynamic_and_post_navigation_closed_shadow_under_short_timeout() {
    let gate = RecordingGate::new();
    let settings = Map::from_iter([("timeout".to_owned(), json!({ "action": 500 }))]);
    with_handler_page(&gate, settings, async |program| {
        // 1. Dynamically attached closed shadow root after 100ms under 500ms timeout.
        program.goto(READS_HOST, "/closed-shadow").await;
        let page = program.page.clone();
        program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__scheduleDynamicClosed(100)" }),
            )
            .await;
        let dynamic = program
            .call(
                "locator.text_content",
                &json!({ "locator": { "page_id": page, "selector": "#dyn-closed-target" } }),
            )
            .await;
        assert_eq!(
            dynamic["result"]["value"],
            json!("Dynamic Closed Arrived"),
            "dynamic closed shadow root attached after 100ms must resolve under 500ms timeout: {dynamic}"
        );

        // 2. Mid-wait navigation to a page whose match lives in a closed shadow root.
        program.goto(READS_HOST, "/wait-nav-start").await;
        program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__scheduleNav(80)" }),
            )
            .await;
        let post_nav = program
            .call(
                "locator.text_content",
                &json!({ "locator": { "page_id": page, "selector": "#imp-closed-target" } }),
            )
            .await;
        assert_eq!(
            post_nav["result"]["value"],
            json!("Imperative Secret Two"),
            "mid-wait navigation to closed shadow root must resolve under 500ms timeout: {post_nav}"
        );

        // 3. 0 -> 2 matches attaching mid-slice must report target_not_unique at deadline.
        program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__scheduleDelayedDuplicates(50)" }),
            )
            .await;
        let ambig = program
            .call(
                "locator.text_content",
                &json!({ "locator": { "page_id": page, "selector": ".late-dup" } }),
            )
            .await;
        assert_eq!(
            ambig["error"]["data"]["code"],
            json!("target_not_unique"),
            "0->2 mid-slice attachment must report target_not_unique instead of deadline_exceeded: {ambig}"
        );
    });
}

/// Regression B6: `is_enabled`, `is_disabled`, and `is_editable` walk
/// composed/shadow-host ancestors for `aria-disabled`, honor nearest
/// `aria-disabled="false"` overrides, match `aria-disabled` / `aria-readonly`
/// case-insensitively, and honor `aria-readonly="true"` on inputs, textareas,
/// and `contenteditable`.
///
/// Covers: `story:5-32`, `story:5-33`, `operation:locator.is_enabled`,
/// `operation:locator.is_disabled`, `operation:locator.is_editable`
#[test]
fn aria_disabled_and_readonly_follow_composed_tree_and_case_insensitivity() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(READS_HOST, "/aria-states").await;
        let page = program.page.clone();

        // 1. Open and closed shadow hosts with aria-disabled="true".
        assert_locator_value(
            program,
            &page,
            "locator.is_enabled",
            "#open-host-dis-btn",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_disabled",
            "#open-host-dis-btn",
            json!(true),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_editable",
            "#open-host-dis-input",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_enabled",
            "#open-host-override-btn",
            json!(true),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_disabled",
            "#open-host-override-btn",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_enabled",
            "#closed-host-dis-btn",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_disabled",
            "#closed-host-dis-btn",
            json!(true),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_editable",
            "#closed-host-dis-input",
            json!(false),
        )
        .await;

        // 2. Explicit aria-disabled="false"/"FALSE" override inside disabled ancestor
        //    (while native :disabled still wins).
        assert_locator_value(
            program,
            &page,
            "locator.is_enabled",
            "#inherited-dis-btn",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_enabled",
            "#override-enabled-btn",
            json!(true),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_disabled",
            "#override-enabled-btn",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_enabled",
            "#override-upper-enabled-btn",
            json!(true),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_editable",
            "#inherited-dis-input",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_editable",
            "#override-enabled-input",
            json!(true),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_enabled",
            "#native-dis-override-false",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_disabled",
            "#native-dis-override-false",
            json!(true),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_editable",
            "#native-dis-override-false",
            json!(false),
        )
        .await;

        // 3. Case-insensitive aria-disabled="TRUE".
        assert_locator_value(
            program,
            &page,
            "locator.is_enabled",
            "#upper-dis-btn",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_disabled",
            "#upper-dis-btn",
            json!(true),
        )
        .await;

        // 4. Case-insensitive aria-readonly="true"/"TRUE" on inputs, textareas, and contenteditable.
        assert_locator_value(
            program,
            &page,
            "locator.is_editable",
            "#aria-ro-input",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_editable",
            "#aria-ro-upper-input",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_editable",
            "#aria-ro-textarea",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_editable",
            "#aria-ro-ce",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_editable",
            "#aria-ro-ce-child",
            json!(false),
        )
        .await;
        assert_locator_value(
            program,
            &page,
            "locator.is_editable",
            "#aria-ro-ce-override-child",
            json!(true),
        )
        .await;
    });
}

/// Run secret masking: locator getters and `all*` reads mask Run secret
/// values in returned JSON-RPC payloads without leaking the canary.
///
/// Covers: `story:5-32`, `story:5-33`, `operation:locator.input_value`,
/// `operation:locator.text_content`, `operation:locator.inner_text`,
/// `operation:locator.get_attribute`, `operation:locator.all_text_contents`
#[test]
fn locator_getters_mask_run_secrets_in_returned_values() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 721).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let mut canaries = Canaries::new(env.seed());
    let secret_value = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let engine = real_collie_engine(RecordingGate::new());
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");

    let replies = runtime.block_on(async {
        let (network, dialer) = transport::in_memory();
        let table_url = proving_ground.url(READS_HOST, "/table");
        let mut settings = Map::new();
        settings.insert(
            "secrets".to_owned(),
            json!({
                "placeholders": {
                    "site_secret": {
                        "reference": "env:LOCATOR_READ_SECRET",
                        "domains": ["actionability.test"]
                    }
                }
            }),
        );
        let run_settings = proving_ground_settings(&proving_ground, settings);

        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;
            client
                .call(
                    "run.start",
                    &json!({ "run_id": RUN, "settings": run_settings }),
                )
                .await;
            let page_id = client
                .call("run.new_page", &json!({ "run_id": RUN }))
                .await["page_id"]
                .as_str()
                .expect("page_id")
                .to_owned();
            client
                .call("page.goto", &json!({ "page_id": page_id, "url": table_url }))
                .await;

            // Fill #user-name with the Run secret and mirror its live value into
            // #plain's textContent and data-secret attribute.
            client
                .call(
                    "locator.fill",
                    &json!({
                        "locator": { "page_id": page_id, "selector": "#user-name" },
                        "value": "",
                        "secret": "site_secret",
                    }),
                )
                .await;
            client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "() => { const v = document.getElementById('user-name').value; const p = document.getElementById('plain'); p.textContent = v; p.setAttribute('data-secret', v); }"
                    }),
                )
                .await;

            let iv = client
                .ask(
                    "locator.input_value",
                    &json!({ "locator": { "page_id": page_id, "selector": "#user-name" } }),
                )
                .await;
            assert_eq!(iv["result"]["value"], json!("%site_secret%"), "{iv}");

            let tc = client
                .ask(
                    "locator.text_content",
                    &json!({ "locator": { "page_id": page_id, "selector": "#plain" } }),
                )
                .await;
            assert_eq!(tc["result"]["value"], json!("%site_secret%"), "{tc}");

            let it = client
                .ask(
                    "locator.inner_text",
                    &json!({ "locator": { "page_id": page_id, "selector": "#plain" } }),
                )
                .await;
            assert_eq!(it["result"]["value"], json!("%site_secret%"), "{it}");

            let attr = client
                .ask(
                    "locator.get_attribute",
                    &json!({
                        "locator": { "page_id": page_id, "selector": "#plain" },
                        "name": "data-secret",
                    }),
                )
                .await;
            assert_eq!(attr["result"]["value"], json!("%site_secret%"), "{attr}");

            let all_tc = client
                .ask(
                    "locator.all_text_contents",
                    &json!({ "locator": { "page_id": page_id, "selector": "#plain" } }),
                )
                .await;
            assert_eq!(all_tc["result"]["values"], json!(["%site_secret%"]), "{all_tc}");

            client.call("run.finish", &json!({ "run_id": RUN })).await;
            client.close().await;
            vec![
                iv.to_string().into_bytes(),
                tc.to_string().into_bytes(),
                it.to_string().into_bytes(),
                attr.to_string().into_bytes(),
                all_tc.to_string().into_bytes(),
            ]
        };

        let mut deps = dependencies(env.home(), &cache, Clock::system());
        deps.environment
            .insert("LOCATOR_READ_SECRET".into(), secret_value.clone().into());
        let (ended, out) =
            tokio::join!(engine.run_attached(Network::InMemory(network), deps), driver);
        ended.unwrap();
        out
    });

    let leaks = canaries
        .leaks(&[
            Output::Read {
                name: "input_value",
                bytes: &replies[0],
            },
            Output::Read {
                name: "text_content",
                bytes: &replies[1],
            },
            Output::Read {
                name: "inner_text",
                bytes: &replies[2],
            },
            Output::Read {
                name: "get_attribute",
                bytes: &replies[3],
            },
            Output::Read {
                name: "all_text_contents",
                bytes: &replies[4],
            },
            Output::Path(env.home()),
        ])
        .unwrap();
    assert!(leaks.is_empty(), "Run secret canary leaked: {leaks:?}");
}
