//! Real-Chromium guard tests for closed author shadow roots
//! (`attachShadow({ mode: "closed" })` and `<template shadowrootmode="closed">`)
//! and cross-origin out-of-process iframes (OOPIFs) against the local Proving
//! ground (`#4227` / `#726`).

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

/// Real-Chromium proof for `#3286` (ADR 0121): CSS and `getBy*` locators,
/// `count`, `is_visible`, strictness (`target_not_unique` across light + closed
/// roots), XPath non-piercing, user-agent / inert `<template>` exclusion,
/// native `attachShadow` + `shadowRoot === null`, and `locator.evaluate` in
/// both `main` and `isolated` worlds (plus `target_not_unique`,
/// `page_value_invalid`, and `page_function_failed`).
///
/// Covers: story:5-17, operation:locator.evaluate
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "single real-Chromium browser session proving CSS/getBy* matching, exclusions, strictness, and locator.evaluate across closed shadow roots"
)]
fn closed_shadow_root_locators_strictness_exclusions_and_locator_evaluate() {
    let gate = RecordingGate::new();
    let settings = serde_json::from_value::<Map<String, serde_json::Value>>(json!({
        "timeout": { "action": 750 }
    }))
    .expect("settings map");
    with_handler_page(&gate, settings, async |program| {
        program.goto(CLEAN_UP_HOST, "/guard-closed-shadow").await;
        let page = program.page.clone();

        // 1. CSS & getByRole/getByText/getByLabel/getByTestId reach imperative & declarative closed roots.
        let positive_counts = [
            (
                "getByRole imperative",
                json!({ "page_id": page, "selector": "", "by": { "kind": "role", "role": "button", "name": "Closed button", "exact": true } }),
                1,
            ),
            (
                "getByRole declarative",
                json!({ "page_id": page, "selector": "", "by": { "kind": "role", "role": "button", "name": "Declarative closed", "exact": true } }),
                1,
            ),
            (
                "getByText imperative",
                json!({ "page_id": page, "selector": "", "by": { "kind": "text", "text": "Inside imperative closed root" } }),
                1,
            ),
            (
                "getByLabel imperative",
                json!({ "page_id": page, "selector": "", "by": { "kind": "label", "text": "Closed field" } }),
                1,
            ),
            (
                "getByTestId imperative",
                json!({ "page_id": page, "selector": "", "by": { "kind": "test_id", "test_id": "closed-btn-tid" } }),
                1,
            ),
            (
                "getByTestId declarative",
                json!({ "page_id": page, "selector": "", "by": { "kind": "test_id", "test_id": "decl-btn-tid" } }),
                1,
            ),
            (
                "CSS across light + closed",
                json!({ "page_id": page, "selector": ".dup-item" }),
                2,
            ),
        ];
        for (label, locator, expected) in positive_counts {
            let reply = program
                .call("locator.count", &json!({ "locator": locator }))
                .await;
            assert_eq!(
                reply["result"]["count"],
                json!(expected),
                "{label} count mismatch: {reply}"
            );
        }

        // 2. XPath enters neither open nor closed shadow roots; UA roots & inert <template> are never entered.
        let excluded = [
            (
                "XPath imperative closed",
                json!({ "page_id": page, "selector": "//button[@id='closed-btn']" }),
            ),
            (
                "XPath declarative closed",
                json!({ "page_id": page, "selector": "xpath=//button[@id='decl-closed-btn']" }),
            ),
            (
                "XPath open shadow",
                json!({ "page_id": page, "selector": "//button[@id='open-btn']" }),
            ),
            (
                "UA shadow #editing-view-port",
                json!({ "page_id": page, "selector": "#editing-view-port" }),
            ),
            (
                "UA shadow #placeholder",
                json!({ "page_id": page, "selector": "#placeholder" }),
            ),
            (
                "UA shadow getByText",
                json!({ "page_id": page, "selector": "", "by": { "kind": "text", "text": "ua-placeholder" } }),
            ),
            (
                "inert template CSS",
                json!({ "page_id": page, "selector": "#inert-btn" }),
            ),
            (
                "inert template getByRole",
                json!({ "page_id": page, "selector": "", "by": { "kind": "role", "role": "button", "name": "Inert template button" } }),
            ),
        ];
        for (label, locator) in excluded {
            let reply = program
                .call("locator.count", &json!({ "locator": locator }))
                .await;
            assert_eq!(
                reply["result"]["count"],
                json!(0),
                "{label} must match 0 elements: {reply}"
            );
        }

        // 3. `is_visible` and strictness across light + closed roots.
        let closed_vis = program
            .call(
                "locator.is_visible",
                &json!({ "locator": { "page_id": page, "selector": "#closed-btn" } }),
            )
            .await;
        assert_eq!(closed_vis["result"]["value"], json!(true));

        let dup_vis = program
            .call(
                "locator.is_visible",
                &json!({ "locator": { "page_id": page, "selector": ".dup-item" } }),
            )
            .await;
        assert_eq!(
            dup_vis["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "is_visible across light + closed roots must raise target_not_unique: {dup_vis}"
        );

        // 4. `locator.evaluate` inside closed roots in `main` and `isolated` worlds.
        let main_eval = program
            .call(
                "locator.evaluate",
                &json!({
                    "locator": { "page_id": page, "selector": "#closed-btn" },
                    "function": "(el, suffix) => ({ id: `${el.id}-${suffix}`, secret: window.__pageSecret, closedNull: document.getElementById('closed-host').shadowRoot === null, attachNative: Function.prototype.toString.call(Element.prototype.attachShadow).includes('[native code]') })",
                    "arg": "main",
                    "world": "main"
                }),
            )
            .await;
        assert_eq!(
            main_eval["result"]["value"],
            json!({
                "id": "closed-btn-main",
                "secret": "closed-shadow-page-global",
                "closedNull": true,
                "attachNative": true
            }),
            "locator.evaluate(main) on imperative closed root failed: {main_eval}"
        );

        let iso_eval = program
            .call(
                "locator.evaluate",
                &json!({
                    "locator": { "page_id": page, "selector": "#decl-closed-btn" },
                    "function": "(el, suffix) => ({ id: `${el.id}-${suffix}`, globalType: typeof window.__pageSecret })",
                    "arg": "iso",
                    "world": "isolated"
                }),
            )
            .await;
        assert_eq!(
            iso_eval["result"]["value"],
            json!({
                "id": "decl-closed-btn-iso",
                "globalType": "undefined"
            }),
            "locator.evaluate(isolated) on declarative closed root failed: {iso_eval}"
        );

        // 5. `locator.evaluate` error contracts: `target_not_unique`, `page_value_invalid`, `page_function_failed`.
        let ambig_eval = program
            .call(
                "locator.evaluate",
                &json!({
                    "locator": { "page_id": page, "selector": ".dup-item" },
                    "function": "(el) => el.id",
                    "world": "isolated"
                }),
            )
            .await;
        assert_eq!(
            ambig_eval["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "locator.evaluate on ambiguous light+closed locator must raise target_not_unique: {ambig_eval}"
        );

        let invalid_val = program
            .call(
                "locator.evaluate",
                &json!({
                    "locator": { "page_id": page, "selector": "#closed-btn" },
                    "function": "(el) => ({ el })",
                    "world": "isolated"
                }),
            )
            .await;
        assert_eq!(
            invalid_val["error"]["data"]["code"].as_str(),
            Some("page_value_invalid"),
            "locator.evaluate returning DOM node must raise page_value_invalid: {invalid_val}"
        );

        let failed_fn = program
            .call(
                "locator.evaluate",
                &json!({
                    "locator": { "page_id": page, "selector": "#closed-btn" },
                    "function": "(el) => missingVar + el.id",
                    "world": "main"
                }),
            )
            .await;
        assert_eq!(
            failed_fn["error"]["data"]["code"].as_str(),
            Some("page_function_failed"),
            "locator.evaluate throwing ReferenceError must raise page_function_failed: {failed_fn}"
        );
    });
}
