//! Real-Chromium guard tests for closed author shadow roots
//! (`attachShadow({ mode: "closed" })` and `<template shadowrootmode="closed">`)
//! and cross-origin out-of-process iframes (OOPIFs) against the local Proving
//! ground (`#4227` / `#726`).

mod closed_shadow_regressions;
mod frame_locators;
mod wait_enabled;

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

/// Real-Chromium proof for `#3286` (ADR 0121): CSS and `getBy*` locators,
/// `count`, `is_visible`, strictness (`target_not_unique` across light + closed
/// roots), XPath non-piercing, user-agent / inert `<template>` exclusion,
/// native `attachShadow` + `shadowRoot === null`, and `locator.evaluate` in
/// both `main` and `isolated` worlds (plus `target_not_unique`,
/// `page_value_invalid`, and `page_function_failed`).
///
/// Covers: story:5-17, operation:locator.evaluate
#[test]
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

        // 6. Wrapper variable scope isolation (ADR 0085 / walk.js): neither `walker`
        //    nor `matches` may leak into user page-function scope.
        let iso_scope = program
            .call(
                "locator.evaluate",
                &json!({
                    "locator": { "page_id": page, "selector": "#closed-btn" },
                    "function": "(el) => ({ id: el.id, walker: typeof walker, matches: typeof matches })",
                    "world": "isolated"
                }),
            )
            .await;
        assert_eq!(
            iso_scope["result"]["value"],
            json!({ "id": "closed-btn", "walker": "undefined", "matches": "undefined" }),
            "locator.evaluate(isolated) leaked wrapper variables: {iso_scope}"
        );

        let main_all_scope = program
            .call(
                "locator.evaluate_all",
                &json!({
                    "locator": { "page_id": page, "selector": ".dup-item" },
                    "function": "(els) => ({ count: els.length, walker: typeof walker, matches: typeof matches })",
                    "world": "main"
                }),
            )
            .await;
        assert_eq!(
            main_all_scope["result"]["value"],
            json!({ "count": 2, "walker": "undefined", "matches": "undefined" }),
            "locator.evaluate_all(main) leaked wrapper variables: {main_all_scope}"
        );

        // 7. `locator.wait_for_function` (default `World::Main` and `World::Isolated`)
        //    and `locator.scroll_collect` (`World::Main` and `World::Isolated`) reach
        //    closed shadow roots.
        let wait_fn_main = program
            .call(
                "locator.wait_for_function",
                &json!({
                    "locator": { "page_id": page, "selector": "#closed-btn" },
                    "function": "(el) => ({ id: el.id, secret: window.__pageSecret })",
                    "timeout": 2000
                }),
            )
            .await;
        assert_eq!(
            wait_fn_main["result"]["value"],
            json!({ "id": "closed-btn", "secret": "closed-shadow-page-global" }),
            "locator.wait_for_function(default main) must reach closed shadow root: {wait_fn_main}"
        );

        let wait_fn_iso = program
            .call(
                "locator.wait_for_function",
                &json!({
                    "locator": { "page_id": page, "selector": "#decl-closed-btn" },
                    "function": "(el) => ({ id: el.id, secretType: typeof window.__pageSecret })",
                    "world": "isolated",
                    "timeout": 2000
                }),
            )
            .await;
        assert_eq!(
            wait_fn_iso["result"]["value"],
            json!({ "id": "decl-closed-btn", "secretType": "undefined" }),
            "locator.wait_for_function(isolated) must reach closed shadow root: {wait_fn_iso}"
        );

        let collect_main = program
            .call(
                "locator.scroll_collect",
                &json!({
                    "locator": { "page_id": page, "selector": ".dup-item" },
                    "function": "(el) => ({ key: el.id, value: { secret: window.__pageSecret, matches: typeof matches } })",
                    "world": "main",
                    "step_wait": 50,
                    "idle_steps": 1,
                    "timeout": 2000
                }),
            )
            .await;
        assert_eq!(
            collect_main["result"]["rows"].as_array().map(Vec::len),
            Some(2),
            "locator.scroll_collect(main) must reach light + closed shadow roots: {collect_main}"
        );
        assert_eq!(
            collect_main["result"]["rows"][0]["matches"],
            json!("undefined"),
            "locator.scroll_collect(main) must not leak `matches`: {collect_main}"
        );
        assert_eq!(
            collect_main["result"]["rows"][0]["secret"],
            json!("closed-shadow-page-global"),
            "locator.scroll_collect(main) must run in the page's main world: {collect_main}"
        );
    });
}

/// Real-Chromium proof for dynamic closed shadow roots attached AFTER zero
/// closed roots were cached on a normal document: covers `drag_to`,
/// `evaluate_all`, `wait_for_function`, `scroll_collect`, strictness
/// (`target_not_unique` / `count`), and short-timeout (`<= 1000ms`) `click` /
/// `wait_for` / `evaluate` (including timer-attached roots without
/// `page.evaluate`).
#[test]
fn dynamic_closed_shadow_roots_after_none_cached_work_across_all_operations() {
    let gate = RecordingGate::new();
    let settings = serde_json::from_value::<Map<String, serde_json::Value>>(json!({
        "timeout": { "action": 650 }
    }))
    .expect("settings map");
    with_handler_page(&gate, settings, async |program| {
        program.goto(CLEAN_UP_HOST, "/").await;
        let page = program.page.clone();

        // Populate a normal document with 0 closed roots, a light `.dyn-dup`, and
        // a timer that will attach a closed root onto an existing host without
        // a light-DOM mutation so we can also test short-timeout reprobe.
        let _ = program
            .call(
                "page.evaluate",
                &json!({
                    "page_id": page,
                    "world": "main",
                    "function": "() => { \
                        document.body.innerHTML = '<div id=\"timer-host\"></div><button id=\"light-dup\" class=\"dyn-dup\">Light</button><div id=\"dyn-host\"></div><div id=\"drop-host\"></div>'; \
                        window.__dragDropped = false; \
                        window.__timerClicked = false; \
                        setTimeout(() => { \
                            const r = document.getElementById('timer-host').attachShadow({ mode: 'closed' }); \
                            const b = document.createElement('button'); \
                            b.id = 'timer-closed-btn'; \
                            b.textContent = 'Timer Closed'; \
                            b.addEventListener('click', () => { window.__timerClicked = true; }); \
                            r.appendChild(b); \
                        }, 150); \
                    }"
                }),
            )
            .await;

        // 1. Cache zero closed roots before the 150ms timer fires.
        let initial_count = program
            .call(
                "locator.count",
                &json!({ "locator": { "page_id": page, "selector": "#timer-closed-btn" } }),
            )
            .await;
        assert_eq!(initial_count["result"]["count"], json!(0));

        // 2. Short-timeout (<= 1000ms, timeout.action = 650ms) `locator.click`
        //    must still discover `#timer-closed-btn` when the timer attaches the
        //    closed root on an existing element with zero light-DOM mutation.
        let clicked = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#timer-closed-btn" } }),
            )
            .await;
        assert!(
            clicked.get("error").is_none(),
            "short-timeout click on timer-attached closed root must succeed: {clicked}"
        );
        let clicked_flag = program
            .call(
                "page.evaluate",
                &json!({ "page_id": page, "world": "main", "function": "() => window.__timerClicked" }),
            )
            .await;
        assert_eq!(clicked_flag["result"]["value"], json!(true));

        // 3. Navigate to a fresh normal document, cache zero closed roots,
        //    then dynamically attach closed roots via `page.evaluate` (existing hosts)
        //    and verify count, strictness, evaluate_all, wait_for_function,
        //    scroll_collect, and drag_to.
        program.goto(CLEAN_UP_HOST, "/").await;
        let _ = program
            .call(
                "page.evaluate",
                &json!({
                    "page_id": page,
                    "world": "main",
                    "function": "() => { \
                        document.body.innerHTML = '<button id=\"light-dup\" class=\"dyn-dup\">Light</button><div id=\"dyn-host\"></div><div id=\"drop-host\"></div>'; \
                        window.__dragDropped = false; \
                    }"
                }),
            )
            .await;
        let pre_count = program
            .call(
                "locator.count",
                &json!({ "locator": { "page_id": page, "selector": ".dyn-dup" } }),
            )
            .await;
        assert_eq!(pre_count["result"]["count"], json!(1));

        let _ = program
            .call(
                "page.evaluate",
                &json!({
                    "page_id": page,
                    "world": "main",
                    "function": "() => { \
                        const r1 = document.getElementById('dyn-host').attachShadow({ mode: 'closed' }); \
                        const src = document.createElement('button'); \
                        src.id = 'dyn-drag-src'; \
                        src.className = 'dyn-dup'; \
                        src.textContent = 'Drag me'; \
                        src.style.cssText = 'width:80px;height:40px;'; \
                        r1.appendChild(src); \
                        const r2 = document.getElementById('drop-host').attachShadow({ mode: 'closed' }); \
                        const dst = document.createElement('div'); \
                        dst.id = 'dyn-drag-dst'; \
                        dst.textContent = 'Drop here'; \
                        dst.style.cssText = 'width:120px;height:60px;margin-top:20px;background:#eee;'; \
                        dst.addEventListener('pointerup', () => { window.__dragDropped = true; }); \
                        r2.appendChild(dst); \
                    }"
                }),
            )
            .await;

        // Count & strictness across light + dynamically attached closed root.
        let post_count = program
            .call(
                "locator.count",
                &json!({ "locator": { "page_id": page, "selector": ".dyn-dup" } }),
            )
            .await;
        assert_eq!(
            post_count["result"]["count"],
            json!(2),
            "count must see dynamically attached closed-root match: {post_count}"
        );
        let ambig = program
            .call(
                "locator.is_visible",
                &json!({ "locator": { "page_id": page, "selector": ".dyn-dup" } }),
            )
            .await;
        assert_eq!(
            ambig["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "is_visible must raise target_not_unique across light + dynamic closed root: {ambig}"
        );

        // `evaluate_all` in both `main` and `isolated`.
        let mut check_evaluate_all = async |world: &str| {
            let ids = program
                .call(
                    "locator.evaluate_all",
                    &json!({
                        "locator": { "page_id": page, "selector": ".dyn-dup" },
                        "function": "(els) => els.map((e) => e.id)",
                        "world": world
                    }),
                )
                .await;
            assert_eq!(
                ids["result"]["value"],
                json!(["light-dup", "dyn-drag-src"]),
                "evaluate_all({world}) must find dynamic closed-root match: {ids}"
            );
        };
        check_evaluate_all("main").await;
        check_evaluate_all("isolated").await;

        // `wait_for_function` in both `main` (default) and `isolated`.
        let mut check_wait_for_function = async |world: Option<&str>| {
            let mut params = json!({
                "locator": { "page_id": page, "selector": "#dyn-drag-src" },
                "function": "(el) => el.id",
                "timeout": 2000
            });
            if let Some(world) = world {
                params["world"] = json!(world);
            }
            let waited = program.call("locator.wait_for_function", &params).await;
            assert_eq!(
                waited["result"]["value"],
                json!("dyn-drag-src"),
                "wait_for_function({world:?}) must find dynamic closed root: {waited}"
            );
        };
        check_wait_for_function(None).await;
        check_wait_for_function(Some("isolated")).await;

        // `scroll_collect` in both `main` and `isolated`.
        let mut check_scroll_collect = async |world: &str| {
            let collected = program
                .call(
                    "locator.scroll_collect",
                    &json!({
                        "locator": { "page_id": page, "selector": ".dyn-dup" },
                        "function": "(el) => ({ key: el.id, value: el.textContent })",
                        "world": world,
                        "step_wait": 50,
                        "idle_steps": 1,
                        "timeout": 2000
                    }),
                )
                .await;
            assert_eq!(
                collected["result"]["rows"].as_array().map(Vec::len),
                Some(2),
                "scroll_collect({world}) must find light + dynamic closed root: {collected}"
            );
        };
        check_scroll_collect("main").await;
        check_scroll_collect("isolated").await;

        // `drag_to` between two dynamically attached closed shadow roots.
        let dragged = program
            .call(
                "locator.drag_to",
                &json!({
                    "locator": { "page_id": page, "selector": "#dyn-drag-src" },
                    "target": { "page_id": page, "selector": "#dyn-drag-dst" }
                }),
            )
            .await;
        assert!(
            dragged.get("error").is_none(),
            "drag_to across dynamic closed roots must succeed: {dragged}"
        );
        let dropped = program
            .call(
                "page.evaluate",
                &json!({ "page_id": page, "world": "main", "function": "() => window.__dragDropped" }),
            )
            .await;
        assert_eq!(dropped["result"]["value"], json!(true));
    });
}
