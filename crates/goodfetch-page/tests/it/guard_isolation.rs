//! Real-Chromium guard tests for closed author shadow roots
//! (`attachShadow({ mode: "closed" })` and `<template shadowrootmode="closed">`)
//! and cross-origin out-of-process iframes (OOPIFs) against the local Proving
//! ground (`#4227` / `#726`).

mod frame_locators;

use goodfetch_recording_gate::RecordingGate;
use serde_json::{Map, json};

use crate::handler_page::with_handler_page;

const CLEAN_UP_HOST: &str = "clean-up.test";

/// The guard's `locator.wait_for`, `locator.click`, and `locator.fill` reach
/// elements inside both imperative (`attachShadow({ mode: "closed" })`) and
/// declarative (`<template shadowrootmode="closed">`) closed shadow roots on
/// real Chrome for Testing while leaving `element.shadowRoot === null` in the
/// page's main world.
#[test]
fn guard_reaches_imperative_and_declarative_closed_shadow_roots_without_exposing_shadow_root() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(CLEAN_UP_HOST, "/guard-closed-shadow").await;
        let page = program.page.clone();

        let waited = program
            .call(
                "locator.wait_for",
                &json!({
                    "locator": { "page_id": page, "selector": "#closed-btn" },
                    "state": "visible"
                }),
            )
            .await;
        assert!(
            waited.get("result").is_some(),
            "wait_for inside closed shadow root failed: {waited}"
        );

        let clicked = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#closed-btn" } }),
            )
            .await;
        assert!(
            clicked.get("result").is_some(),
            "click inside imperative closed shadow root failed: {clicked}"
        );

        let filled = program
            .call(
                "locator.fill",
                &json!({
                    "locator": { "page_id": page, "selector": "#closed-input" },
                    "value": "closed-shadow-ok"
                }),
            )
            .await;
        assert!(
            filled.get("result").is_some(),
            "fill inside imperative closed shadow root failed: {filled}"
        );

        let decl_clicked = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#decl-closed-btn" } }),
            )
            .await;
        assert!(
            decl_clicked.get("result").is_some(),
            "click inside declarative closed shadow root failed: {decl_clicked}"
        );

        let state = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({
                        closedClicks: window.__closedClicks,
                        declClicks: window.__declClicks,
                        closedValue: window.__closedValue,
                        hostShadowNull: document.getElementById('closed-host').shadowRoot === null,
                        declShadowNull: document.getElementById('decl-host').shadowRoot === null
                    })"
                }),
            )
            .await;

        assert_eq!(
            state["result"]["value"],
            json!({
                "closedClicks": 1,
                "declClicks": 1,
                "closedValue": "closed-shadow-ok",
                "hostShadowNull": true,
                "declShadowNull": true
            }),
            "unexpected closed-shadow page state: {state}"
        );
    });
}

/// The guard's `locator.wait_for`, `locator.click`, and `locator.fill` reach
/// elements inside a cross-origin out-of-process iframe (`clean-up.test` ->
/// `clean-up-frame.test`), including a closed shadow root inside that OOPIF.
#[test]
fn guard_reaches_targets_and_closed_shadow_roots_inside_cross_origin_oopifs() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(CLEAN_UP_HOST, "/guard-oopif").await;
        let page = program.page.clone();

        let waited = program
            .call(
                "locator.wait_for",
                &json!({
                    "locator": { "page_id": page, "selector": "#oopif-btn" },
                    "state": "visible"
                }),
            )
            .await;
        assert!(
            waited.get("result").is_some(),
            "wait_for inside cross-origin OOPIF failed: {waited}"
        );

        let clicked = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#oopif-btn" } }),
            )
            .await;
        assert!(
            clicked.get("result").is_some(),
            "click inside cross-origin OOPIF failed: {clicked}"
        );

        let filled = program
            .call(
                "locator.fill",
                &json!({
                    "locator": { "page_id": page, "selector": "#oopif-input" },
                    "value": "oopif-ok"
                }),
            )
            .await;
        assert!(
            filled.get("result").is_some(),
            "fill inside cross-origin OOPIF failed: {filled}"
        );

        let oopif_closed_clicked = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#oopif-closed-btn" } }),
            )
            .await;
        assert!(
            oopif_closed_clicked.get("result").is_some(),
            "click inside closed shadow root inside OOPIF failed: {oopif_closed_clicked}"
        );

        let events = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__oopifEvents" }),
            )
            .await;
        let list = events["result"]["value"]
            .as_array()
            .expect("__oopifEvents array");
        assert!(
            list.contains(&json!({ "kind": "oopif_click" })),
            "missing oopif_click event: {events}"
        );
        assert!(
            list.contains(&json!({ "kind": "oopif_fill", "value": "oopif-ok" })),
            "missing oopif_fill event: {events}"
        );
        assert!(
            list.contains(&json!({ "kind": "oopif_closed_click" })),
            "missing oopif_closed_click event: {events}"
        );
    });
}

/// `locator.wait_for` with `state: "hidden"` or `state: "detached"` must not
/// falsely report ready when a visible target still exists inside a closed
/// shadow root or cross-origin OOPIF (`F4`).
#[test]
fn guard_wait_for_hidden_and_detached_do_not_false_ready_on_isolated_targets() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(CLEAN_UP_HOST, "/guard-closed-shadow").await;
        let page = program.page.clone();

        for state in ["hidden", "detached"] {
            let reply = program
                .call(
                    "locator.wait_for",
                    &json!({
                        "locator": { "page_id": page, "selector": "#closed-btn" },
                        "state": state,
                        "timeout": 250
                    }),
                )
                .await;
            assert_eq!(
                reply["error"]["data"]["code"].as_str(),
                Some("deadline_exceeded"),
                "wait_for({state}) on visible closed-shadow #closed-btn should time out, got: {reply}"
            );
        }

        program.goto(CLEAN_UP_HOST, "/guard-oopif").await;
        let visible = program
            .call(
                "locator.wait_for",
                &json!({
                    "locator": { "page_id": page, "selector": "#oopif-btn" },
                    "state": "visible"
                }),
            )
            .await;
        assert!(
            visible.get("result").is_some(),
            "OOPIF #oopif-btn should become visible before checking hidden/detached timeouts: {visible}"
        );
        for state in ["hidden", "detached"] {
            let reply = program
                .call(
                    "locator.wait_for",
                    &json!({
                        "locator": { "page_id": page, "selector": "#oopif-btn" },
                        "state": state,
                        "timeout": 250
                    }),
                )
                .await;
            assert_eq!(
                reply["error"]["data"]["code"].as_str(),
                Some("deadline_exceeded"),
                "wait_for({state}) on visible OOPIF #oopif-btn should time out, got: {reply}"
            );
        }
    });
}

/// Even with navigation-generation closed-shadow caching active, a closed
/// author shadow root attached dynamically *after* navigation via
/// `element.attachShadow({ mode: "closed" })` is still discovered and acted on
/// by `locator.click` and `locator.aria_snapshot` (spec #4662, #4698).
#[test]
fn guard_discovers_dynamically_attached_closed_shadow_root_after_navigation() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(CLEAN_UP_HOST, "/guard-closed-shadow").await;
        let page = program.page.clone();

        // Warm the closed-shadow cache on the initial document first.
        let initial = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": "#closed-btn" } }),
            )
            .await;
        assert!(
            initial.get("result").is_some(),
            "initial closed-shadow aria_snapshot failed: {initial}"
        );

        // Schedule a dynamically attached closed shadow root after navigation.
        let scheduled = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        window.__dynClosedClicks = 0;
                        setTimeout(() => {
                            const host = document.createElement('div');
                            host.id = 'dyn-closed-host';
                            document.body.appendChild(host);
                            const root = host.attachShadow({ mode: 'closed' });
                            const btn = document.createElement('button');
                            btn.id = 'dyn-closed-btn';
                            btn.textContent = 'Dynamic Closed Button';
                            btn.addEventListener('click', () => { window.__dynClosedClicks += 1; });
                            root.appendChild(btn);
                        }, 80);
                        return true;
                    }"
                }),
            )
            .await;
        assert_eq!(scheduled["result"]["value"], json!(true));

        let clicked = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#dyn-closed-btn" } }),
            )
            .await;
        assert!(
            clicked.get("result").is_some(),
            "click inside dynamically attached closed shadow root failed: {clicked}"
        );

        let snap = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": "#dyn-closed-btn" } }),
            )
            .await;
        assert!(
            snap["result"]["snapshot"]
                .as_str()
                .is_some_and(|s| s.contains("Dynamic Closed Button")),
            "aria_snapshot inside dynamically attached closed shadow root failed: {snap}"
        );

        let clicks = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__dynClosedClicks" }),
            )
            .await;
        assert_eq!(clicks["result"]["value"], json!(1));
    });
}
