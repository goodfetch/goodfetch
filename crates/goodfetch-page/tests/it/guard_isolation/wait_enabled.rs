//! Real-Chromium integration tests for `locator.wait_for` with
//! `state: "enabled"` against the local Proving ground: transitions across
//! `:disabled`, `<fieldset disabled>`, `aria-disabled="true"`, `<label>`
//! retargeting, re-renders, hidden-enabled controls, closed author shadow
//! roots, cross-origin OOPIFs, frame locators, and typed `deadline_exceeded` /
//! `target_not_unique` reporting.

use goodfetch_protocol::page::{FrameLocator, PageId};
use goodfetch_recording_gate::RecordingGate;
use serde_json::{Map, json};

use crate::handler_page::{Program, with_handler_page};

const HISTORY: &str = "2.navigation.test";
const CLEAN_UP_HOST: &str = "clean-up.test";

/// Sets up controls that transition from disabled to enabled across native
/// `disabled`, DOM replacement, `<fieldset disabled>`, ancestor
/// `aria-disabled="true"`, `<label for>`, wrapped `<label>` descendants, and
/// a hidden-but-enabled button.
const TRANSITIONS_PAGE: &str = r#"() => {
  document.body.innerHTML = `
    <button id="native" disabled>Save</button>
    <div id="rerender-host"><button id="rerender" disabled>Old</button></div>
    <fieldset id="fs" disabled><input id="fs-input" type="text"></fieldset>
    <div id="aria-wrap" aria-disabled="true"><button id="aria-btn">Run</button></div>
    <label id="lbl-for" for="cb-for">Agree</label>
    <input id="cb-for" type="checkbox" disabled>
    <label><span id="lbl-span">Opt in</span><input id="cb-wrap" type="checkbox" disabled></label>
    <button id="hidden-enabled" style="display:none">Hidden</button>
  `;
  globalThis.scheduleEnable = (kind) => {
    setTimeout(() => {
      if (kind === "native") {
        document.getElementById("native").disabled = false;
      } else if (kind === "rerender") {
        const host = document.getElementById("rerender-host");
        host.innerHTML = '<button id="rerender">New</button>';
      } else if (kind === "fieldset") {
        document.getElementById("fs").disabled = false;
      } else if (kind === "aria") {
        document.getElementById("aria-wrap").removeAttribute("aria-disabled");
      } else if (kind === "label_for") {
        document.getElementById("cb-for").disabled = false;
      } else if (kind === "label_span") {
        document.getElementById("cb-wrap").disabled = false;
      }
    }, 80);
  };
}"#;

async fn assert_enables_after_transition(
    program: &mut Program,
    page: &str,
    kind: &str,
    selector: &str,
) {
    program
        .on_page(
            "page.evaluate",
            json!({ "function": "(k) => globalThis.scheduleEnable(k)", "arg": kind }),
        )
        .await;
    let waited = program
        .call(
            "locator.wait_for",
            &json!({
                "locator": { "page_id": page, "selector": selector },
                "state": "enabled",
                "timeout": 5_000,
            }),
        )
        .await;
    assert_eq!(waited["result"], json!({}), "{kind} ({selector}): {waited}");
}

async fn assert_wait_enabled_deadline(
    program: &mut Program,
    page: &str,
    selector: &str,
    expected_waited_for: &str,
) {
    let reply = program
        .call(
            "locator.wait_for",
            &json!({
                "locator": { "page_id": page, "selector": selector },
                "state": "enabled",
                "timeout": 150,
            }),
        )
        .await;
    assert_eq!(
        (
            reply["error"]["data"]["code"].as_str(),
            reply["error"]["data"]["waited_for"].as_str(),
            reply["error"]["data"]["limit"]["key"].as_str(),
        ),
        (
            Some("deadline_exceeded"),
            Some(expected_waited_for),
            Some("timeout.wait"),
        ),
        "selector `{selector}`: {reply}"
    );
}

/// `locator.wait_for` with `state: "enabled"` resolves once a unique matching
/// element is attached and enabled across native `:disabled`, DOM re-render,
/// `<fieldset disabled>`, `aria-disabled="true"`, `<label>`-to-control
/// retargeting, and hidden-but-enabled controls.
///
/// Covers: `operation:locator.wait_for`
#[test]
fn wait_for_enabled_resolves_across_guard_enabled_transitions() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(HISTORY, "/").await;
        program
            .on_page("page.evaluate", json!({ "function": TRANSITIONS_PAGE }))
            .await;
        let page = program.page.clone();

        assert_enables_after_transition(program, &page, "native", "#native").await;
        assert_enables_after_transition(program, &page, "rerender", "#rerender").await;
        assert_enables_after_transition(program, &page, "fieldset", "#fs-input").await;
        assert_enables_after_transition(program, &page, "aria", "#aria-btn").await;
        assert_enables_after_transition(program, &page, "label_for", "#lbl-for").await;
        assert_enables_after_transition(program, &page, "label_span", "#lbl-span").await;

        // Hidden-but-enabled button resolves without requiring visibility.
        let hidden = program
            .call(
                "locator.wait_for",
                &json!({
                    "locator": { "page_id": page, "selector": "#hidden-enabled" },
                    "state": "enabled",
                    "timeout": 1_000,
                }),
            )
            .await;
        assert_eq!(hidden["result"], json!({}), "hidden-enabled: {hidden}");

        let observed = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({ native: !document.getElementById('native').disabled, rerender: document.getElementById('rerender').textContent, fs: !document.getElementById('fs-input').matches(':disabled'), aria: !document.getElementById('aria-wrap').hasAttribute('aria-disabled'), cbFor: !document.getElementById('cb-for').disabled, cbWrap: !document.getElementById('cb-wrap').disabled })"
                }),
            )
            .await;
        assert_eq!(
            observed["result"]["value"],
            json!({
                "native": true,
                "rerender": "New",
                "fs": true,
                "aria": true,
                "cbFor": true,
                "cbWrap": true,
            }),
            "{observed}"
        );
    });
}

/// `locator.wait_for` with `state: "enabled"` reports typed deadline errors
/// (`target_enabled` when `:disabled`, `aria-disabled="true"`, or a
/// `<label>`'s control stays disabled; `target_attached` when absent) and
/// `target_not_unique` when multiple elements match.
///
/// Covers: `operation:locator.wait_for`, `error:deadline_exceeded`, `error:target_not_unique`
#[test]
fn wait_for_enabled_reports_typed_deadline_and_uniqueness_errors() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(HISTORY, "/").await;
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": r#"() => {
                        document.body.innerHTML = `
                            <button id="stay-disabled" disabled>Locked</button>
                            <div aria-disabled="true"><button id="stay-aria">Aria Locked</button></div>
                            <label id="stay-lbl" for="stay-cb">Locked label</label>
                            <input id="stay-cb" type="checkbox" disabled>
                            <button class="dup">First</button>
                            <button class="dup">Second</button>
                        `;
                    }"#
                }),
            )
            .await;
        let page = program.page.clone();

        assert_wait_enabled_deadline(program, &page, "#stay-disabled", "target_enabled").await;
        assert_wait_enabled_deadline(program, &page, "#stay-aria", "target_enabled").await;
        assert_wait_enabled_deadline(program, &page, "#stay-lbl", "target_enabled").await;
        assert_wait_enabled_deadline(program, &page, "#absent", "target_attached").await;

        let ambiguous = program
            .call(
                "locator.wait_for",
                &json!({
                    "locator": { "page_id": page, "selector": ".dup" },
                    "state": "enabled",
                    "timeout": 150,
                }),
            )
            .await;
        assert_eq!(
            ambiguous["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "{ambiguous}"
        );
        assert_eq!(
            ambiguous["error"]["data"]["matches"]
                .as_array()
                .map(Vec::len),
            Some(2),
            "{ambiguous}"
        );
    });
}

/// `locator.wait_for` with `state: "enabled"` reaches targets inside closed
/// author shadow roots (resolving on transition and reporting
/// `target_enabled` when permanently disabled), cross-origin OOPIFs, and
/// explicit frame locators.
///
/// Covers: `operation:locator.wait_for`, `error:deadline_exceeded`
#[test]
fn wait_for_enabled_reaches_closed_shadow_roots_and_cross_origin_oopifs() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(CLEAN_UP_HOST, "/guard-closed-shadow").await;
        let page = program.page.clone();

        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": r#"() => {
                        const host = document.createElement('div');
                        host.id = 'enabled-closed-host';
                        const sr = host.attachShadow({ mode: 'closed' });
                        sr.innerHTML = '<button id="closed-enabling" disabled>Wait</button><button id="closed-locked" disabled>Locked</button>';
                        document.body.appendChild(host);
                        setTimeout(() => { sr.getElementById('closed-enabling').disabled = false; }, 80);
                    }"#
                }),
            )
            .await;

        let enabled = program
            .call(
                "locator.wait_for",
                &json!({
                    "locator": { "page_id": page, "selector": "#closed-enabling" },
                    "state": "enabled",
                    "timeout": 5_000,
                }),
            )
            .await;
        assert_eq!(enabled["result"], json!({}), "closed-enabling: {enabled}");

        let locked = program
            .call(
                "locator.wait_for",
                &json!({
                    "locator": { "page_id": page, "selector": "#closed-locked" },
                    "state": "enabled",
                    "timeout": 200,
                }),
            )
            .await;
        assert_eq!(
            (
                locked["error"]["data"]["code"].as_str(),
                locked["error"]["data"]["waited_for"].as_str(),
            ),
            (Some("deadline_exceeded"), Some("target_enabled")),
            "closed-locked: {locked}"
        );

        program.goto(CLEAN_UP_HOST, "/guard-oopif").await;
        let oopif = program
            .call(
                "locator.wait_for",
                &json!({
                    "locator": { "page_id": page, "selector": "#oopif-btn" },
                    "state": "enabled",
                    "timeout": 5_000,
                }),
            )
            .await;
        assert_eq!(oopif["result"], json!({}), "oopif-btn: {oopif}");

        let page_id = PageId(page);
        let oopif_frame = FrameLocator::new(page_id, Some("iframe"));
        let frame_enabled = program
            .call(
                "locator.wait_for",
                &json!({
                    "locator": oopif_frame.locator("#oopif-btn"),
                    "state": "enabled",
                    "timeout": 5_000,
                }),
            )
            .await;
        assert_eq!(
            frame_enabled["result"],
            json!({}),
            "frame-scoped oopif-btn: {frame_enabled}"
        );

        let frame_missing = program
            .call(
                "locator.wait_for",
                &json!({
                    "locator": oopif_frame.locator("#missing-in-oopif"),
                    "state": "enabled",
                    "timeout": 150,
                }),
            )
            .await;
        assert_eq!(
            (
                frame_missing["error"]["data"]["code"].as_str(),
                frame_missing["error"]["data"]["waited_for"].as_str(),
            ),
            (Some("deadline_exceeded"), Some("target_attached")),
            "frame-scoped missing-in-oopif: {frame_missing}"
        );
    });
}
