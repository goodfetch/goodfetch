//! Locator handlers (`page.add_locator_handler`, `locator_handler.handle`,
//! ADR 0085; pitfall B07; story 5-54; issue #3283) against real Chrome for
//! Testing and the Proving ground's overlay page (`2.actionability.test`):
//! - clears an overlay modal before each attempt of a guarded click so the
//!   click lands once; handler time counts toward `timeout.action`;
//! - yields the page's Gesture turn while the handler runs so a handler that
//!   itself clicks/fills never deadlocks the interrupted action, and re-checks
//!   the target afresh afterwards;
//! - fails the interrupted action with `page_handler_failed` when the handler
//!   throws while keeping the handler registered for the next action;
//! - honors `times`, `no_wait_after`, `$/cancel`, and `force: true` skipping.

use goodfetch_protocol::page::{FrameLocator, PageId};
use goodfetch_recording_gate::RecordingGate;
use serde_json::{Map, Value, json};

use crate::handler_page::with_handler_page;

/// The Proving ground's `overlay` actionability page (`actionability.toml` #2).
const OVERLAY_PAGE: &str = "2.actionability.test";

fn action_timeout_settings(ms: u64) -> Map<String, Value> {
    let mut settings = Map::new();
    settings.insert("timeout".to_owned(), json!({ "action": ms }));
    settings
}

/// Pitfall B07: a modal appearing on the Proving ground's overlay page
/// (`2.actionability.test`) is cleared before each attempt of a guarded click
/// (including a second modal appearing while `#target` is still waiting to
/// become enabled), and `#target` receives exactly one trusted click with no
/// unintended click on `#overlay` or `#signup-modal`.
/// Covers: `story:5-54`, `operation:page.add_locator_handler`, `operation:locator.click`, `operation:page.evaluate`
#[test]
fn random_modal_on_overlay_page_is_cleared_before_each_attempt_and_click_lands_once() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, action_timeout_settings(10_000), async |program| {
        program.goto(OVERLAY_PAGE, "/").await;
        let page = program.page.clone();

        // Register a locator handler for the sign-up modal.
        let sub_id = program
            .request(
                "page.add_locator_handler",
                &json!({
                    "page_id": page,
                    "locator": { "page_id": page, "selector": "#signup-modal" },
                }),
            )
            .await;

        // Inject a modal that appears asynchronously while `#target` waits
        // (attempt 1) and drops in a second time as the pointer moves onto
        // `#target` (intercepting attempt 2 so the guard retries and clears it
        // before attempt 3), proving clearing before *each* attempt.
        let setup = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        const target = document.querySelector('#target');
                        target.disabled = true;
                        window.__modalClicks = 0;
                        window.__targetClicks = 0;
                        window.__overlayClicks = 0;
                        document.querySelector('#overlay')?.addEventListener('click', () => {
                            window.__overlayClicks += 1;
                        });
                        target.addEventListener('click', () => { window.__targetClicks += 1; });

                        let appearances = 0;
                        const spawnModal = () => {
                            appearances += 1;
                            const modal = document.createElement('div');
                            modal.id = 'signup-modal';
                            modal.style = 'position:fixed;inset:0;z-index:200;background:#0008;display:flex;align-items:center;justify-content:center';
                            const btn = document.createElement('button');
                            btn.id = 'dismiss-modal';
                            btn.textContent = 'Dismiss ' + appearances;
                            btn.style = 'width:140px;height:40px';
                            btn.addEventListener('click', () => {
                                window.__modalClicks += 1;
                                modal.remove();
                                if (appearances === 1) {
                                    target.disabled = false;
                                }
                            });
                            modal.append(btn);
                            document.body.append(modal);
                        };
                        // Second modal drops over `#target` right as the pointer arrives,
                        // so the guard suppresses the intercepted click and clears the
                        // modal again before retrying.
                        target.addEventListener('pointerover', () => { spawnModal(); }, { once: true });
                        setTimeout(spawnModal, 40);
                    }",
                }),
            )
            .await;
        assert!(setup.get("result").is_some(), "{setup}");

        let click_id = program
            .request(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#target" } }),
            )
            .await;

        // Two modal appearances before `#target` is clicked: clear each.
        for turn in 1..=2 {
            let req = program.until_request("locator_handler.handle").await;
            assert_eq!(req["params"]["id"], json!(sub_id), "turn {turn}: {req}");
            assert_eq!(req["params"]["page_id"], json!(page), "turn {turn}: {req}");
            assert_eq!(
                req["params"]["locator"]["selector"],
                json!("#signup-modal"),
                "turn {turn}: {req}"
            );
            let dismissed = program
                .call(
                    "locator.click",
                    &json!({ "locator": { "page_id": page, "selector": "#dismiss-modal" } }),
                )
                .await;
            assert!(
                dismissed.get("result").is_some(),
                "turn {turn} dismiss failed: {dismissed}"
            );
            program.reply(&req, json!({})).await;
        }

        let clicked = program.answer(click_id).await;
        assert!(
            clicked.get("result").is_some(),
            "guarded click on #target failed: {clicked}"
        );

        // `#done` is written after `/effects` resolves asynchronously.
        let done_wait = program
            .on_page(
                "page.wait_for_function",
                json!({ "function": "() => document.querySelector('#done')?.textContent === 'done'" }),
            )
            .await;
        assert!(done_wait.get("result").is_some(), "{done_wait}");

        let counts = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({ modalClicks: window.__modalClicks, targetClicks: window.__targetClicks, overlayClicks: window.__overlayClicks, done: document.querySelector('#done').textContent })",
                }),
            )
            .await;
        assert_eq!(
            counts["result"]["value"],
            json!({ "modalClicks": 2, "targetClicks": 1, "overlayClicks": 0, "done": "done" }),
            "{counts}"
        );

        program.notify("$/cancel", &json!({ "id": sub_id })).await;
    });
}

/// Time spent inside a locator handler (and waiting for its overlay to hide
/// afterwards) counts toward the interrupted action's `timeout.action`
/// deadline (ADR 0085; pitfall B07).
/// Covers: `story:5-54`, `operation:page.add_locator_handler`, `operation:locator.click`, `error:deadline_exceeded`
#[test]
fn locator_handler_time_counts_toward_action_deadline() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, action_timeout_settings(500), async |program| {
        program.goto(OVERLAY_PAGE, "/").await;
        let page = program.page.clone();

        let _sub_id = program
            .request(
                "page.add_locator_handler",
                &json!({
                    "page_id": page,
                    "locator": { "page_id": page, "selector": "#sticky-modal" },
                }),
            )
            .await;

        let setup = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        const modal = document.createElement('div');
                        modal.id = 'sticky-modal';
                        modal.style = 'position:fixed;inset:0;z-index:200;background:#0008';
                        modal.textContent = 'Blocking modal';
                        document.body.append(modal);
                    }",
                }),
            )
            .await;
        assert!(setup.get("result").is_some(), "{setup}");

        // Case 1: handler never replies -> interrupted click hits deadline_exceeded.
        let stalled_click = program
            .request(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#target" } }),
            )
            .await;
        let handle_req_1 = program.until_request("locator_handler.handle").await;
        let timed_out_1 = program.answer(stalled_click).await;
        assert_eq!(
            timed_out_1["error"]["data"]["code"],
            json!("deadline_exceeded"),
            "stalled handler must fail interrupted action with deadline_exceeded: {timed_out_1}"
        );
        // Reply late to clean up the cancelled request cleanly.
        program.reply(&handle_req_1, json!({})).await;

        // Case 2: handler returns `{}` without hiding `#sticky-modal` ->
        // post-handler hidden wait counts toward `timeout.action` and fails
        // with `deadline_exceeded` (`waited_for: "target_hidden"`).
        let unhidden_click = program
            .request(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#target" } }),
            )
            .await;
        let handle_req_2 = program.until_request("locator_handler.handle").await;
        program.reply(&handle_req_2, json!({})).await;
        let timed_out_2 = program.answer(unhidden_click).await;
        assert_eq!(
            timed_out_2["error"]["data"]["code"],
            json!("deadline_exceeded"),
            "unhidden overlay must fail with deadline_exceeded: {timed_out_2}"
        );
        assert_eq!(
            timed_out_2["error"]["data"]["waited_for"],
            json!("target_hidden"),
            "expected waited_for=target_hidden: {timed_out_2}"
        );
    });
}

/// A locator handler that itself executes guarded gestures (`locator.fill` and
/// `locator.click`) on the same page never deadlocks the interrupted action
/// and never recursively triggers itself; once the handler returns and the
/// overlay hides, the interrupted action re-acquires its turn and re-checks
/// its moved/re-rendered target afresh before clicking (ADR 0085).
/// Covers: `story:5-54`, `story:5-8`, `operation:page.add_locator_handler`, `operation:locator.click`, `operation:locator.fill`, `operation:page.evaluate`
#[test]
fn handler_that_clicks_never_deadlocks_and_interrupted_gesture_rechecks_target() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, action_timeout_settings(10_000), async |program| {
        program.goto(OVERLAY_PAGE, "/").await;
        let page = program.page.clone();

        let _sub_id = program
            .request(
                "page.add_locator_handler",
                &json!({
                    "page_id": page,
                    "locator": { "page_id": page, "selector": "#modal" },
                }),
            )
            .await;

        let setup = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.querySelector('#overlay')?.remove();
                        window.__events = [];
                        const modal = document.createElement('div');
                        modal.id = 'modal';
                        modal.style = 'position:fixed;inset:0;z-index:200;background:#fffd;padding:24px';
                        modal.innerHTML = '<input id=\"reason\" type=\"text\"><button id=\"close-modal\" style=\"width:120px;height:40px\">Close</button>';
                        document.body.append(modal);

                        document.querySelector('#close-modal').addEventListener('click', () => {
                            window.__events.push('dismiss:' + document.querySelector('#reason').value);
                            modal.remove();
                            // Replace and move `#target` so the interrupted Gesture MUST re-check
                            // the target element and its new geometry afresh after resuming.
                            const oldTarget = document.querySelector('#target');
                            const fresh = document.createElement('button');
                            fresh.id = 'target';
                            fresh.textContent = 'Target';
                            fresh.style = 'position:fixed;left:260px;top:180px;width:140px;height:44px';
                            fresh.addEventListener('click', () => { window.__events.push('fresh-target'); });
                            oldTarget.replaceWith(fresh);
                        });
                    }",
                }),
            )
            .await;
        assert!(setup.get("result").is_some(), "{setup}");

        let click_target = program
            .request(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#target" } }),
            )
            .await;

        let handle_req = program.until_request("locator_handler.handle").await;

        // Inside the handler: both `locator.fill` and `locator.click` succeed
        // without deadlocking or re-triggering `#modal`'s handler.
        let filled = program
            .call(
                "locator.fill",
                &json!({
                    "locator": { "page_id": page, "selector": "#reason" },
                    "value": "not-now",
                }),
            )
            .await;
        assert!(
            filled.get("result").is_some(),
            "handler fill failed: {filled}"
        );

        let closed = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#close-modal" } }),
            )
            .await;
        assert!(
            closed.get("result").is_some(),
            "handler click failed: {closed}"
        );

        program.reply(&handle_req, json!({})).await;

        let acted = program.answer(click_target).await;
        assert!(
            acted.get("result").is_some(),
            "interrupted click failed after handler returned: {acted}"
        );

        let events = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__events" }),
            )
            .await;
        assert_eq!(
            events["result"]["value"],
            json!(["dismiss:not-now", "fresh-target"]),
            "{events}"
        );
    });
}

/// A locator handler that throws fails the interrupted guarded action with
/// `page_handler_failed` (`handler: "locator"`, `retryable: false`) and stays
/// registered so the next guarded action triggers it again (ADR 0085).
/// Covers: `story:5-54`, `operation:page.add_locator_handler`, `operation:locator.click`, `error:page_handler_failed`
#[test]
fn throwing_handler_fails_interrupted_action_with_page_handler_failed_and_stays_registered() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, action_timeout_settings(10_000), async |program| {
        program.goto(OVERLAY_PAGE, "/").await;
        let page = program.page.clone();

        let sub_id = program
            .request(
                "page.add_locator_handler",
                &json!({
                    "page_id": page,
                    "locator": { "page_id": page, "selector": "#error-modal" },
                }),
            )
            .await;

        let setup = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.querySelector('#overlay')?.remove();
                        window.__targetClicks = 0;
                        document.querySelector('#target').addEventListener('click', () => {
                            window.__targetClicks += 1;
                        });
                        const modal = document.createElement('div');
                        modal.id = 'error-modal';
                        modal.style = 'position:fixed;inset:0;z-index:200;background:#0008';
                        modal.innerHTML = '<button id=\"dismiss-err\" style=\"width:120px;height:40px\">Dismiss</button>';
                        document.body.append(modal);
                        document.querySelector('#dismiss-err').addEventListener('click', () => modal.remove());
                    }",
                }),
            )
            .await;
        assert!(setup.get("result").is_some(), "{setup}");

        // First action: handler throws -> action fails with `page_handler_failed`.
        let first_click = program
            .request(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#target" } }),
            )
            .await;
        let first_handle = program.until_request("locator_handler.handle").await;
        assert_eq!(first_handle["params"]["id"], json!(sub_id));
        program
            .reply_error(&first_handle, "modal dismiss threw")
            .await;

        let first_result = program.answer(first_click).await;
        assert_eq!(
            first_result["error"]["data"]["code"],
            json!("page_handler_failed"),
            "expected page_handler_failed: {first_result}"
        );
        assert_eq!(
            first_result["error"]["data"]["retryable"],
            json!(false),
            "{first_result}"
        );
        assert_eq!(
            first_result["error"]["data"]["handler"],
            json!("locator"),
            "{first_result}"
        );
        assert!(
            first_result["error"]["data"]["url"]
                .as_str()
                .is_some_and(|url| url.contains(OVERLAY_PAGE)),
            "expected overlay page URL in details: {first_result}"
        );
        assert_eq!(
            first_result["error"]["data"]["failure"],
            json!("modal dismiss threw"),
            "{first_result}"
        );

        // Second action: the handler MUST still be registered and run again.
        let second_click = program
            .request(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#target" } }),
            )
            .await;
        let second_handle = program.until_request("locator_handler.handle").await;
        assert_eq!(second_handle["params"]["id"], json!(sub_id));
        let dismissed = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#dismiss-err" } }),
            )
            .await;
        assert!(dismissed.get("result").is_some(), "{dismissed}");
        program.reply(&second_handle, json!({})).await;

        let second_result = program.answer(second_click).await;
        assert!(
            second_result.get("result").is_some(),
            "second click should succeed once handler clears modal: {second_result}"
        );

        let clicks = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__targetClicks" }),
            )
            .await;
        assert_eq!(clicks["result"]["value"], json!(1), "{clicks}");
    });
}

/// Verifies `times` auto-removal (ending the subscription cleanly),
/// `no_wait_after` proceeding without waiting for the overlay to hide, and
/// `force: true` skipping registered locator handlers (ADR 0085).
/// Covers: `story:5-54`, `operation:page.add_locator_handler`, `operation:locator.click`
#[test]
fn times_no_wait_after_and_force_behave_as_specified() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, action_timeout_settings(10_000), async |program| {
        program.goto(OVERLAY_PAGE, "/").await;
        let page = program.page.clone();

        let setup = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.querySelector('#overlay')?.remove();
                        window.__clicks = 0;
                        document.querySelector('#target').addEventListener('click', () => {
                            window.__clicks += 1;
                        });
                        const banner = document.createElement('div');
                        banner.id = 'banner';
                        banner.style = 'position:fixed;bottom:0;left:0;width:120px;height:30px;background:#eee';
                        banner.textContent = 'Banner';
                        document.body.append(banner);
                    }",
                }),
            )
            .await;
        assert!(setup.get("result").is_some(), "{setup}");

        // 1. `times: 1` + `no_wait_after: true`: handler fires once without
        //    hiding `#banner`, click proceeds immediately, and the
        //    subscription ends cleanly with `{}`.
        let once_sub = program
            .request(
                "page.add_locator_handler",
                &json!({
                    "page_id": page,
                    "locator": { "page_id": page, "selector": "#banner" },
                    "times": 1,
                    "no_wait_after": true,
                }),
            )
            .await;

        let click_1 = program
            .request(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#target" } }),
            )
            .await;
        let handle_1 = program.until_request("locator_handler.handle").await;
        assert_eq!(handle_1["params"]["id"], json!(once_sub));
        // Reply without hiding `#banner`.
        program.reply(&handle_1, json!({})).await;

        let acted_1 = program.answer(click_1).await;
        assert!(
            acted_1.get("result").is_some(),
            "no_wait_after click failed: {acted_1}"
        );
        let ended_sub = program.answer(once_sub).await;
        assert_eq!(
            ended_sub["result"],
            json!({}),
            "times=1 subscription must end cleanly: {ended_sub}"
        );

        // 2. Subsequent click does not trigger the exhausted handler.
        let click_2 = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#target" } }),
            )
            .await;
        assert!(click_2.get("result").is_some(), "{click_2}");

        // 3. Re-register a handler for `#banner` and issue a `force: true`
        //    click: unguarded `force` skips locator handlers.
        let forced_sub = program
            .request(
                "page.add_locator_handler",
                &json!({
                    "page_id": page,
                    "locator": { "page_id": page, "selector": "#banner" },
                }),
            )
            .await;
        let forced_click = program
            .call(
                "locator.click",
                &json!({
                    "locator": { "page_id": page, "selector": "#target" },
                    "force": true,
                }),
            )
            .await;
        assert!(
            forced_click.get("result").is_some(),
            "forced click should skip locator handlers: {forced_click}"
        );
        program
            .notify("$/cancel", &json!({ "id": forced_sub }))
            .await;

        let clicks = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__clicks" }),
            )
            .await;
        assert_eq!(clicks["result"]["value"], json!(3), "{clicks}");
    });
}

/// Blocker 1 regression: when Gesture 1 triggers a locator handler and drops
/// its turn while a concurrent Gesture 2 is already queued in `GestureOrder`,
/// Gesture 2 must yield its turn while the handler is running so the handler's
/// own `locator.click` never deadlocks until `timeout.action` (ADR 0085).
/// Covers: `story:5-54`, `operation:page.add_locator_handler`, `operation:locator.click`, `operation:page.evaluate`
#[test]
fn concurrent_gestures_behind_modal_do_not_deadlock_handler_click() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, action_timeout_settings(3_000), async |program| {
        program.goto(OVERLAY_PAGE, "/").await;
        let page = program.page.clone();

        let sub_id = program
            .request(
                "page.add_locator_handler",
                &json!({
                    "page_id": page,
                    "locator": { "page_id": page, "selector": "#modal" },
                }),
            )
            .await;

        let setup = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.querySelector('#overlay')?.remove();
                        window.__clicks = [];
                        const target = document.querySelector('#target');
                        target.addEventListener('click', () => window.__clicks.push('target'));

                        const other = document.createElement('button');
                        other.id = 'other';
                        other.textContent = 'Other';
                        other.style = 'position:fixed;left:220px;top:40px;width:120px;height:40px';
                        other.addEventListener('click', () => window.__clicks.push('other'));
                        document.body.append(other);

                        const modal = document.createElement('div');
                        modal.id = 'modal';
                        modal.style = 'position:fixed;inset:0;z-index:200;background:#0008;display:flex;align-items:center;justify-content:center';
                        modal.innerHTML = '<button id=\"dismiss-modal\" style=\"width:140px;height:44px\">Dismiss</button>';
                        document.body.append(modal);
                        document.querySelector('#dismiss-modal').addEventListener('click', () => {
                            window.__clicks.push('dismiss');
                            modal.remove();
                        });
                    }",
                }),
            )
            .await;
        assert!(setup.get("result").is_some(), "{setup}");

        // Pipeline two concurrent guarded gestures while `#modal` covers both.
        let click_target = program
            .request(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#target" } }),
            )
            .await;
        let click_other = program
            .request(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#other" } }),
            )
            .await;

        let handle_req = program.until_request("locator_handler.handle").await;
        assert_eq!(handle_req["params"]["id"], json!(sub_id), "{handle_req}");

        let dismissed = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#dismiss-modal" } }),
            )
            .await;
        assert!(
            dismissed.get("result").is_some(),
            "handler click on #dismiss-modal must not deadlock behind queued gesture: {dismissed}"
        );
        program.reply(&handle_req, json!({})).await;

        let first = program.answer(click_target).await;
        let second = program.answer(click_other).await;
        assert!(
            first.get("result").is_some(),
            "click #target failed: {first}"
        );
        assert!(
            second.get("result").is_some(),
            "click #other failed: {second}"
        );

        let clicks = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__clicks" }),
            )
            .await;
        let recorded = clicks["result"]["value"].as_array().expect("clicks array");
        assert_eq!(recorded.len(), 3, "{clicks}");
        assert_eq!(recorded[0], json!("dismiss"), "{clicks}");
        assert!(recorded.contains(&json!("target")), "{clicks}");
        assert!(recorded.contains(&json!("other")), "{clicks}");

        program.notify("$/cancel", &json!({ "id": sub_id })).await;
    });
}

/// Blocker 2a regression: a handler locator matching multiple `.modal` divs
/// hidden via `display: none` (staying attached in the DOM) must pass
/// `wait_until_hidden`, and when one stays visible past `timeout.action`, the
/// failure must be `deadline_exceeded` (`waited_for: "target_hidden"`), never
/// a bogus `target_not_unique` blaming the action's target.
/// Covers: `story:5-54`, `operation:page.add_locator_handler`, `operation:locator.click`, `operation:page.evaluate`, `error:deadline_exceeded`
#[test]
fn multi_match_overlay_wait_until_hidden_succeeds_and_never_emits_target_not_unique() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, action_timeout_settings(1_500), async |program| {
        program.goto(OVERLAY_PAGE, "/").await;
        let page = program.page.clone();

        let sub_id = program
            .request(
                "page.add_locator_handler",
                &json!({
                    "page_id": page,
                    "locator": { "page_id": page, "selector": ".modal" },
                }),
            )
            .await;

        let setup = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.querySelector('#overlay')?.remove();
                        window.__targetClicks = 0;
                        document.querySelector('#target').addEventListener('click', () => {
                            window.__targetClicks += 1;
                        });
                        for (let i = 1; i <= 2; i += 1) {
                            const m = document.createElement('div');
                            m.className = 'modal';
                            m.id = 'modal-' + i;
                            m.style = 'position:fixed;inset:0;z-index:' + (200 + i) + ';background:#0006;display:flex;align-items:center;justify-content:center';
                            if (i === 2) {
                                m.innerHTML = '<button id=\"hide-all\" style=\"width:140px;height:44px\">Hide All</button>';
                            }
                            document.body.append(m);
                        }
                        document.querySelector('#hide-all').addEventListener('click', () => {
                            for (const el of document.querySelectorAll('.modal')) {
                                el.style.display = 'none';
                            }
                        });
                    }",
                }),
            )
            .await;
        assert!(setup.get("result").is_some(), "{setup}");

        // Case 1: handler hides both `.modal` elements via `display: none`
        // (both remain attached, so strict `count > 1` would fail).
        let click_1 = program
            .request(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#target" } }),
            )
            .await;
        let handle_1 = program.until_request("locator_handler.handle").await;
        assert_eq!(handle_1["params"]["id"], json!(sub_id));
        let hidden = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#hide-all" } }),
            )
            .await;
        assert!(hidden.get("result").is_some(), "{hidden}");
        program.reply(&handle_1, json!({})).await;

        let acted_1 = program.answer(click_1).await;
        assert!(
            acted_1.get("result").is_some(),
            "click #target must succeed after hiding 2 .modal divs via display:none: {acted_1}"
        );

        // Case 2: re-show both `.modal` divs and return without hiding them;
        // `wait_until_hidden` must fail with `deadline_exceeded` / `target_hidden`,
        // never `target_not_unique`.
        let reshow = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        for (const el of document.querySelectorAll('.modal')) {
                            el.style.display = 'flex';
                        }
                    }",
                }),
            )
            .await;
        assert!(reshow.get("result").is_some(), "{reshow}");

        let click_2 = program
            .request(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#target" } }),
            )
            .await;
        let handle_2 = program.until_request("locator_handler.handle").await;
        program.reply(&handle_2, json!({})).await;

        let timed_out = program.answer(click_2).await;
        assert_eq!(
            timed_out["error"]["data"]["code"],
            json!("deadline_exceeded"),
            "unhidden multi-match overlay must fail with deadline_exceeded, never target_not_unique: {timed_out}"
        );
        assert_eq!(
            timed_out["error"]["data"]["waited_for"],
            json!("target_hidden"),
            "expected waited_for=target_hidden: {timed_out}"
        );

        program.notify("$/cancel", &json!({ "id": sub_id })).await;
    });
}

/// Blocker 2b + mixed FIFO regression: two hidden `.modal` divs (`display: none`)
/// in the main frame must NOT false-trigger a registered handler when acting on
/// `#inner` inside an iframe (non-inline `any_visible` path), and when both a
/// main-frame handler (registered first) and a child-frame handler (registered
/// second) are visible, FIFO registration order must be preserved.
/// Covers: `story:5-54`, `operation:page.add_locator_handler`, `operation:locator.click`, `operation:page.evaluate`
#[test]
fn multi_match_hidden_overlays_do_not_false_trigger_for_iframe_action_and_fifo_holds() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, action_timeout_settings(3_000), async |program| {
        program.goto(OVERLAY_PAGE, "/").await;
        let page = program.page.clone();
        let page_id = PageId(page.clone());
        let child_frame = FrameLocator::new(page_id.clone(), Some("#child"));

        let setup = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.querySelector('#overlay')?.remove();
                        window.__innerClicks = 0;
                        window.__targetClicks = 0;
                        document.querySelector('#target').addEventListener('click', () => {
                            window.__targetClicks += 1;
                        });
                        for (let i = 1; i <= 2; i += 1) {
                            const m = document.createElement('div');
                            m.className = 'modal';
                            m.id = 'hidden-modal-' + i;
                            m.style = 'display:none;position:fixed;inset:0;z-index:200;background:#0006';
                            m.textContent = 'Modal ' + i;
                            document.body.append(m);
                        }
                        const iframe = document.createElement('iframe');
                        iframe.id = 'child';
                        iframe.style = 'position:fixed;left:20px;top:140px;width:260px;height:140px;border:1px solid #888';
                        iframe.srcdoc = '<!doctype html><body>'
                            + '<div id=\"frame-banner\" style=\"display:none;width:100px;height:24px;background:#fdd\">Banner</div>'
                            + '<button id=\"inner\" style=\"width:120px;height:40px\">Inner</button>'
                            + '<script>document.getElementById(\"inner\").addEventListener(\"click\", () => { window.parent.__innerClicks += 1; });</script>'
                            + '</body>';
                        document.body.append(iframe);
                    }",
                }),
            )
            .await;
        assert!(setup.get("result").is_some(), "{setup}");

        // Register main-frame `.modal` handler FIRST.
        let main_sub = program
            .request(
                "page.add_locator_handler",
                &json!({
                    "page_id": page,
                    "locator": { "page_id": page, "selector": ".modal" },
                }),
            )
            .await;

        // Clicking `#inner` inside `#child` exercises non-inline visibility checks
        // for the 2 hidden `.modal` divs; it must succeed without triggering `main_sub`.
        let inner_click = program
            .call(
                "locator.click",
                &json!({ "locator": child_frame.locator("#inner") }),
            )
            .await;
        assert!(
            inner_click.get("result").is_some(),
            "2 hidden .modal divs must not false-trigger handler on iframe click: {inner_click}"
        );

        // Now register a child-frame handler SECOND, show both overlays, and
        // click main-frame `#target`: FIFO order must run `main_sub` before `child_sub`.
        let child_sub = program
            .request(
                "page.add_locator_handler",
                &json!({
                    "page_id": page,
                    "locator": child_frame.locator("#frame-banner"),
                }),
            )
            .await;

        let show_both = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.querySelector('#hidden-modal-1').style.display = 'block';
                        document.querySelector('#child').contentDocument.querySelector('#frame-banner').style.display = 'block';
                    }",
                }),
            )
            .await;
        assert!(show_both.get("result").is_some(), "{show_both}");

        let target_click = program
            .request(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#target" } }),
            )
            .await;

        let first_handle = program.until_request("locator_handler.handle").await;
        assert_eq!(
            first_handle["params"]["id"],
            json!(main_sub),
            "FIFO order must invoke main-frame handler registered first before child-frame handler: {first_handle}"
        );
        let hide_main = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => { document.querySelector('#hidden-modal-1').style.display = 'none'; }",
                }),
            )
            .await;
        assert!(hide_main.get("result").is_some(), "{hide_main}");
        program.reply(&first_handle, json!({})).await;

        let second_handle = program.until_request("locator_handler.handle").await;
        assert_eq!(
            second_handle["params"]["id"],
            json!(child_sub),
            "child-frame handler registered second must run next: {second_handle}"
        );
        let hide_child = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => { document.querySelector('#child').contentDocument.querySelector('#frame-banner').style.display = 'none'; }",
                }),
            )
            .await;
        assert!(hide_child.get("result").is_some(), "{hide_child}");
        program.reply(&second_handle, json!({})).await;

        let acted = program.answer(target_click).await;
        assert!(
            acted.get("result").is_some(),
            "main-frame click #target failed after mixed FIFO handlers: {acted}"
        );

        let counts = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({ inner: window.__innerClicks, target: window.__targetClicks })",
                }),
            )
            .await;
        assert_eq!(
            counts["result"]["value"],
            json!({ "inner": 1, "target": 1 }),
            "{counts}"
        );

        program.notify("$/cancel", &json!({ "id": main_sub })).await;
        program
            .notify("$/cancel", &json!({ "id": child_sub }))
            .await;
    });
}

/// Blocker 4 regression: a `no_wait_after: true` handler with `times: 3` must
/// fire only ONCE while waiting across multiple `SLICE` polls (e.g. >1.3s for
/// a delayed disabled `#target`), without exhausting `times` mid-wait, and
/// must re-fire when an actual dispatch retry (`PointerOutcome::Suppressed`)
/// occurs.
/// Covers: `story:5-54`, `operation:page.add_locator_handler`, `operation:locator.click`, `operation:page.evaluate`
#[test]
fn no_wait_after_runs_once_per_attempt_across_wait_slices_and_refires_on_suppressed_retry() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, action_timeout_settings(4_000), async |program| {
        program.goto(OVERLAY_PAGE, "/").await;
        let page = program.page.clone();

        let setup = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.querySelector('#overlay')?.remove();
                        window.__clicks = 0;
                        const target = document.querySelector('#target');
                        target.disabled = true;
                        target.addEventListener('click', () => { window.__clicks += 1; });
                        const banner = document.createElement('div');
                        banner.id = 'banner';
                        banner.style = 'position:fixed;bottom:0;left:0;width:120px;height:30px;background:#eee';
                        banner.textContent = 'Persistent banner';
                        document.body.append(banner);
                        setTimeout(() => { target.disabled = false; }, 1350);
                    }",
                }),
            )
            .await;
        assert!(setup.get("result").is_some(), "{setup}");

        let sub_id = program
            .request(
                "page.add_locator_handler",
                &json!({
                    "page_id": page,
                    "locator": { "page_id": page, "selector": "#banner" },
                    "times": 3,
                    "no_wait_after": true,
                }),
            )
            .await;

        // Click 1: `#target` stays disabled for 1.35s (> 1s `SLICE`).
        // The `no_wait_after` handler must fire exactly ONCE for this attempt.
        let click_1 = program
            .request(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#target" } }),
            )
            .await;
        let handle_1 = program.until_request("locator_handler.handle").await;
        assert_eq!(handle_1["params"]["id"], json!(sub_id));
        program.reply(&handle_1, json!({})).await;

        let acted_1 = program.answer(click_1).await;
        assert!(
            acted_1.get("result").is_some(),
            "click 1 across >1.3s wait must not re-fire no_wait_after handler mid-wait: {acted_1}"
        );

        // Click 2: click a separate `#target2` (so the pointer moves onto it
        // and fires `pointerover`), dropping a one-shot `#shield` to force an
        // actual dispatch retry (`PointerOutcome::Suppressed`), proving the
        // remaining 2 runs of `times: 3` fire once before attempt 1 and once
        // on retry before attempt 2, then cleanly end the subscription.
        let arm_shield = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        const target2 = document.createElement('button');
                        target2.id = 'target2';
                        target2.textContent = 'Target 2';
                        target2.style = 'position:fixed;left:260px;top:40px;width:120px;height:40px';
                        target2.addEventListener('click', () => { window.__clicks += 1; });
                        target2.addEventListener('pointerover', () => {
                            const shield = document.createElement('div');
                            shield.id = 'shield';
                            shield.style = 'position:fixed;inset:0;z-index:200;background:#0002';
                            document.body.append(shield);
                            setTimeout(() => shield.remove(), 80);
                        }, { once: true });
                        document.body.append(target2);
                    }",
                }),
            )
            .await;
        assert!(arm_shield.get("result").is_some(), "{arm_shield}");

        let click_2 = program
            .request(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#target2" } }),
            )
            .await;
        for turn in 2..=3 {
            let handle = program.until_request("locator_handler.handle").await;
            assert_eq!(
                handle["params"]["id"],
                json!(sub_id),
                "turn {turn}: {handle}"
            );
            program.reply(&handle, json!({})).await;
        }
        let acted_2 = program.answer(click_2).await;
        assert!(
            acted_2.get("result").is_some(),
            "click 2 with suppressed retry failed: {acted_2}"
        );
        let ended = program.answer(sub_id).await;
        assert_eq!(
            ended["result"],
            json!({}),
            "times=3 subscription must end cleanly after 1 + 2 runs: {ended}"
        );

        let clicks = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__clicks" }),
            )
            .await;
        assert_eq!(clicks["result"]["value"], json!(2), "{clicks}");
    });
}

/// R2 Blocker 1 (Repro A) regression: pipelined `locator.click #target`
/// (covered by `#modal`) + `locator.drag_to #source -> #drop` (where `#source`
/// is uncovered and `#drop` is covered by `#modal`) must not deadlock when the
/// `#modal` handler clicks `#dismiss-modal`; all three succeed and
/// `#dismiss-modal` runs before `#target` and `#drop` (ADR 0085).
/// Covers: `story:5-54`, `operation:page.add_locator_handler`, `operation:locator.click`, `operation:locator.drag_to`, `operation:page.evaluate`
#[test]
fn pipelined_click_and_drag_to_with_uncovered_source_do_not_deadlock_handler() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, action_timeout_settings(3_000), async |program| {
        program.goto(OVERLAY_PAGE, "/").await;
        let page = program.page.clone();

        let sub_id = program
            .request(
                "page.add_locator_handler",
                &json!({
                    "page_id": page,
                    "locator": { "page_id": page, "selector": "#modal" },
                }),
            )
            .await;

        let setup = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.querySelector('#overlay')?.remove();
                        window.__events = [];

                        const target = document.querySelector('#target');
                        target.style = 'position:fixed;left:220px;top:40px;width:120px;height:40px';
                        target.addEventListener('click', () => window.__events.push('target'));

                        // `#source` sits on the uncovered left side while `#modal` covers `#target` and `#drop`.
                        const source = document.createElement('div');
                        source.id = 'source';
                        source.textContent = 'Drag Source';
                        source.style = 'position:fixed;left:20px;top:120px;width:120px;height:44px;background:#def';
                        source.addEventListener('pointerdown', () => window.__events.push('source-down'));
                        document.body.append(source);

                        const drop = document.createElement('div');
                        drop.id = 'drop';
                        drop.textContent = 'Drop Target';
                        drop.style = 'position:fixed;left:220px;top:180px;width:140px;height:60px;background:#dfd';
                        drop.addEventListener('pointerup', () => window.__events.push('drop'));
                        document.body.append(drop);

                        const modal = document.createElement('div');
                        modal.id = 'modal';
                        modal.style = 'position:fixed;left:180px;top:0;right:0;bottom:0;z-index:200;background:#0008;display:flex;align-items:center;justify-content:center';
                        modal.innerHTML = '<button id=\"dismiss-modal\" style=\"width:140px;height:44px\">Dismiss</button>';
                        document.body.append(modal);
                        document.querySelector('#dismiss-modal').addEventListener('click', () => {
                            window.__events.push('dismiss');
                            modal.remove();
                        });
                    }",
                }),
            )
            .await;
        assert!(setup.get("result").is_some(), "{setup}");

        // Pipeline `click #target` followed immediately by `drag_to #source -> #drop`.
        let click_id = program
            .request(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#target" } }),
            )
            .await;
        let drag_id = program
            .request(
                "locator.drag_to",
                &json!({
                    "locator": { "page_id": page, "selector": "#source" },
                    "target": { "page_id": page, "selector": "#drop" },
                }),
            )
            .await;

        let handle_req = program.until_request("locator_handler.handle").await;
        assert_eq!(handle_req["params"]["id"], json!(sub_id), "{handle_req}");

        let dismissed = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#dismiss-modal" } }),
            )
            .await;
        assert!(
            dismissed.get("result").is_some(),
            "handler click on #dismiss-modal must not deadlock behind drag_to: {dismissed}"
        );
        program.reply(&handle_req, json!({})).await;

        let clicked = program.answer(click_id).await;
        let dragged = program.answer(drag_id).await;
        assert!(
            clicked.get("result").is_some(),
            "click #target failed: {clicked}"
        );
        assert!(
            dragged.get("result").is_some(),
            "drag_to #source -> #drop failed: {dragged}"
        );

        let events = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__events" }),
            )
            .await;
        let recorded = events["result"]["value"].as_array().expect("events array");
        assert_eq!(
            recorded.first(),
            Some(&json!("dismiss")),
            "dismiss must run before #target and #drop: {events}"
        );
        let dismiss_pos = recorded
            .iter()
            .position(|v| v == &json!("dismiss"))
            .expect("dismiss recorded");
        let target_pos = recorded
            .iter()
            .position(|v| v == &json!("target"))
            .expect("target recorded");
        let drop_pos = recorded
            .iter()
            .position(|v| v == &json!("drop"))
            .expect("drop recorded");
        assert!(dismiss_pos < target_pos, "{events}");
        assert!(dismiss_pos < drop_pos, "{events}");

        program.notify("$/cancel", &json!({ "id": sub_id })).await;
    });
}

/// R2 Blocker 1 (Repro B + S1) regression: 5 pipelined clicks + pipelined
/// `page.keyboard.press` behind `#modal` with `timeout.action: 1000` must not
/// starve the handler past 1000ms whether the handler dismisses via
/// `locator.click` or via `page.keyboard.press("Escape")` (ADR 0085).
/// Covers: `story:5-54`, `operation:page.add_locator_handler`, `operation:locator.click`, `operation:page.keyboard.press`, `operation:page.evaluate`
#[test]
fn pipelined_five_clicks_and_keyboard_press_do_not_starve_handler_click_or_escape() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, action_timeout_settings(1_000), async |program| {
        program.goto(OVERLAY_PAGE, "/").await;
        let page = program.page.clone();

        let sub_id = program
            .request(
                "page.add_locator_handler",
                &json!({
                    "page_id": page,
                    "locator": { "page_id": page, "selector": "#modal" },
                }),
            )
            .await;

        let setup = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.querySelector('#overlay')?.remove();
                        window.__events = [];
                        for (let i = 1; i <= 5; i += 1) {
                            const btn = document.createElement('button');
                            btn.id = 'b' + i;
                            btn.textContent = 'B' + i;
                            btn.style = 'position:fixed;left:' + (20 + (i - 1) * 90) + 'px;top:120px;width:80px;height:36px';
                            btn.addEventListener('click', () => window.__events.push('b' + i));
                            document.body.append(btn);
                        }
                        document.addEventListener('keydown', (e) => {
                            if (e.key === 'Escape') {
                                const modal = document.querySelector('#modal');
                                if (modal) {
                                    window.__events.push('dismiss-esc');
                                    modal.remove();
                                }
                            } else {
                                window.__events.push('key:' + e.key);
                            }
                        });
                        window.__spawnModal = () => {
                            const modal = document.createElement('div');
                            modal.id = 'modal';
                            modal.style = 'position:fixed;inset:0;z-index:200;background:#0008;display:flex;align-items:center;justify-content:center';
                            modal.innerHTML = '<button id=\"dismiss-modal\" style=\"width:140px;height:44px\">Dismiss</button>';
                            document.body.append(modal);
                            document.querySelector('#dismiss-modal').addEventListener('click', () => {
                                window.__events.push('dismiss-click');
                                modal.remove();
                            });
                        };
                        window.__spawnModal();
                    }",
                }),
            )
            .await;
        assert!(setup.get("result").is_some(), "{setup}");

        // Sub-case 1: 5 pipelined clicks + pipelined `page.keyboard.press("a")`;
        // handler dismisses with `locator.click #dismiss-modal`.
        let mut click_ids = Vec::with_capacity(5);
        for i in 1..=5 {
            click_ids.push(
                program
                    .request(
                        "locator.click",
                        &json!({ "locator": { "page_id": page, "selector": format!("#b{i}") } }),
                    )
                    .await,
            );
        }
        let first_key_id = program
            .request(
                "page.keyboard.press",
                &json!({ "page_id": page, "key": "a" }),
            )
            .await;

        let handle_1 = program.until_request("locator_handler.handle").await;
        assert_eq!(handle_1["params"]["id"], json!(sub_id), "{handle_1}");
        let dismissed_1 = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#dismiss-modal" } }),
            )
            .await;
        assert!(
            dismissed_1.get("result").is_some(),
            "handler click #dismiss-modal starved under 1000ms timeout: {dismissed_1}"
        );
        program.reply(&handle_1, json!({})).await;

        for (idx, id) in click_ids.into_iter().enumerate() {
            let res = program.answer(id).await;
            assert!(
                res.get("result").is_some(),
                "pipelined click #{} failed: {res}",
                idx + 1
            );
        }
        let first_key_res = program.answer(first_key_id).await;
        assert!(
            first_key_res.get("result").is_some(),
            "pipelined 'a' failed: {first_key_res}"
        );

        let events_1 = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__events" }),
            )
            .await;
        let arr_1 = events_1["result"]["value"]
            .as_array()
            .expect("events_1 array");
        assert_eq!(
            arr_1.first(),
            Some(&json!("dismiss-click")),
            "dismiss-click must run before all pipelined clicks and 'a': {events_1}"
        );
        for i in 1..=5 {
            assert!(arr_1.contains(&json!(format!("b{i}"))), "{events_1}");
        }
        assert!(arr_1.contains(&json!("key:a")), "{events_1}");

        // Sub-case 2 (S1): re-spawn `#modal`, pipeline 5 clicks + `'b'`,
        // handler dismisses with `page.keyboard.press("Escape")`.
        let reset = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => { window.__events = []; window.__spawnModal(); }",
                }),
            )
            .await;
        assert!(reset.get("result").is_some(), "{reset}");

        let mut click_ids_2 = Vec::with_capacity(5);
        for i in 1..=5 {
            click_ids_2.push(
                program
                    .request(
                        "locator.click",
                        &json!({ "locator": { "page_id": page, "selector": format!("#b{i}") } }),
                    )
                    .await,
            );
        }
        let second_key_id = program
            .request(
                "page.keyboard.press",
                &json!({ "page_id": page, "key": "b" }),
            )
            .await;

        let handle_2 = program.until_request("locator_handler.handle").await;
        assert_eq!(handle_2["params"]["id"], json!(sub_id), "{handle_2}");
        let dismissed_2 = program
            .call(
                "page.keyboard.press",
                &json!({ "page_id": page, "key": "Escape" }),
            )
            .await;
        assert!(
            dismissed_2.get("result").is_some(),
            "handler Escape press starved behind pipelined gestures: {dismissed_2}"
        );
        program.reply(&handle_2, json!({})).await;

        for (idx, id) in click_ids_2.into_iter().enumerate() {
            let res = program.answer(id).await;
            assert!(
                res.get("result").is_some(),
                "sub-case 2 click #{} failed: {res}",
                idx + 1
            );
        }
        let second_key_res = program.answer(second_key_id).await;
        assert!(
            second_key_res.get("result").is_some(),
            "sub-case 2 'b' failed: {second_key_res}"
        );

        let events_2 = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__events" }),
            )
            .await;
        let arr_2 = events_2["result"]["value"]
            .as_array()
            .expect("events_2 array");
        assert_eq!(
            arr_2.first(),
            Some(&json!("dismiss-esc")),
            "handler Escape must run before all pipelined clicks and 'b': {events_2}"
        );
        for i in 1..=5 {
            assert!(arr_2.contains(&json!(format!("b{i}"))), "{events_2}");
        }
        assert!(arr_2.contains(&json!("key:b")), "{events_2}");

        program.notify("$/cancel", &json!({ "id": sub_id })).await;
    });
}

/// R2 Blocker 2 + S7/S8 regression: 3 iframes matching
/// `frame_locator("iframe").locator(".modal")` with `timeout.action: 1000`,
/// where frames 1 and 2 hide at 450ms and 850ms while frame 3 stays visible,
/// must respect the remaining budget per frame and fail near 1000ms (< 1500ms,
/// never ~2000ms) with `deadline_exceeded` + `waited_for: "target_hidden"`.
/// Covers: `story:5-54`, `operation:page.add_locator_handler`, `operation:locator.click`, `operation:page.evaluate`, `error:deadline_exceeded`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "measures real Chrome action-deadline bound (< 1500ms vs old ~2003ms multi-iframe overrun; ADR 0060)"
)]
fn multi_iframe_wait_until_hidden_enforces_remaining_budget_and_waited_for_target_hidden() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, action_timeout_settings(1_000), async |program| {
        program.goto(OVERLAY_PAGE, "/").await;
        let page = program.page.clone();
        let page_id = PageId(page.clone());

        let setup = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.querySelector('#overlay')?.remove();
                        for (let i = 1; i <= 3; i += 1) {
                            const f = document.createElement('iframe');
                            f.id = 'f' + i;
                            f.style = 'position:fixed;left:' + (20 + (i - 1) * 140) + 'px;top:140px;width:120px;height:80px;border:1px solid #888';
                            f.srcdoc = '<!doctype html><body><div class=\"modal\" style=\"width:90px;height:40px;background:#f88\">M' + i + '</div></body>';
                            document.body.append(f);
                        }
                    }",
                }),
            )
            .await;
        assert!(setup.get("result").is_some(), "{setup}");

        // Wait until all 3 iframes finish parsing their `.modal` elements.
        let frames_ready = program
            .on_page(
                "page.wait_for_function",
                json!({
                    "function": "() => ['f1', 'f2', 'f3'].every((id) => document.getElementById(id)?.contentDocument?.querySelector('.modal'))",
                }),
            )
            .await;
        assert!(frames_ready.get("result").is_some(), "{frames_ready}");

        let sub_id = program
            .request(
                "page.add_locator_handler",
                &json!({
                    "page_id": page,
                    "locator": FrameLocator::new(page_id, Some("iframe")).locator(".modal"),
                }),
            )
            .await;

        let started = std::time::Instant::now();
        let click_id = program
            .request(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#target" } }),
            )
            .await;

        let handle_req = program.until_request("locator_handler.handle").await;
        assert_eq!(handle_req["params"]["id"], json!(sub_id), "{handle_req}");

        // Hide frame 1 at 450ms and frame 2 at 850ms; leave frame 3 visible.
        let schedule = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        setTimeout(() => {
                            const el = document.getElementById('f1')?.contentDocument?.querySelector('.modal');
                            if (el) el.style.display = 'none';
                        }, 450);
                        setTimeout(() => {
                            const el = document.getElementById('f2')?.contentDocument?.querySelector('.modal');
                            if (el) el.style.display = 'none';
                        }, 850);
                    }",
                }),
            )
            .await;
        assert!(schedule.get("result").is_some(), "{schedule}");
        program.reply(&handle_req, json!({})).await;

        let timed_out = program.answer(click_id).await;
        let elapsed = started.elapsed();

        assert_eq!(
            timed_out["error"]["data"]["code"],
            json!("deadline_exceeded"),
            "expected deadline_exceeded: {timed_out}"
        );
        assert_eq!(
            timed_out["error"]["data"]["waited_for"],
            json!("target_hidden"),
            "multi-iframe hidden wait must emit waited_for=target_hidden, never target_attached: {timed_out}"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(1_500),
            "multi-iframe wait_until_hidden overran timeout.action=1000ms: elapsed={elapsed:?}, reply={timed_out}"
        );

        program.notify("$/cancel", &json!({ "id": sub_id })).await;
    });
}

/// R2 Blocker 3 + S10/S11 regression: when child-frame handler `C0` is
/// registered BEFORE main-frame handler `M1` and both overlays appear at 120ms
/// mid-slice, `C0` must fire before `M1` in BOTH `locator.click` AND
/// `locator.drag_to` Phase 1 (ADR 0085).
/// Covers: `story:5-54`, `operation:page.add_locator_handler`, `operation:locator.click`, `operation:locator.drag_to`, `operation:page.evaluate`
#[test]
fn child_handler_before_main_handler_preserves_fifo_mid_slice_for_click_and_drag_to() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, action_timeout_settings(5_000), async |program| {
        program.goto(OVERLAY_PAGE, "/").await;
        let page = program.page.clone();
        let page_id = PageId(page.clone());
        let child_frame = FrameLocator::new(page_id, Some("#child"));

        let setup = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.querySelector('#overlay')?.remove();
                        window.__targetClicks = 0;
                        window.__drops = 0;
                        const target = document.querySelector('#target');
                        target.disabled = true;
                        target.addEventListener('click', () => { window.__targetClicks += 1; });

                        const source = document.createElement('div');
                        source.id = 'source';
                        source.textContent = 'Source';
                        source.style = 'display:none;position:fixed;left:20px;top:120px;width:100px;height:40px;background:#def';
                        document.body.append(source);

                        const drop = document.createElement('div');
                        drop.id = 'drop';
                        drop.textContent = 'Drop';
                        drop.style = 'position:fixed;left:240px;top:120px;width:120px;height:50px;background:#dfd';
                        drop.addEventListener('pointerup', () => { window.__drops += 1; });
                        document.body.append(drop);

                        const mainModal = document.createElement('div');
                        mainModal.id = 'main-modal';
                        mainModal.style = 'display:none;position:fixed;inset:0;z-index:200;background:#0006';
                        mainModal.textContent = 'Main Modal';
                        document.body.append(mainModal);

                        const iframe = document.createElement('iframe');
                        iframe.id = 'child';
                        iframe.style = 'position:fixed;left:20px;top:220px;width:220px;height:100px;border:1px solid #888';
                        iframe.srcdoc = '<!doctype html><body><div id=\"child-modal\" style=\"display:none;width:100px;height:40px;background:#fdd\">Child Modal</div></body>';
                        document.body.append(iframe);
                    }",
                }),
            )
            .await;
        assert!(setup.get("result").is_some(), "{setup}");

        let child_ready = program
            .on_page(
                "page.wait_for_function",
                json!({
                    "function": "() => Boolean(document.getElementById('child')?.contentDocument?.querySelector('#child-modal'))",
                }),
            )
            .await;
        assert!(child_ready.get("result").is_some(), "{child_ready}");

        // Register child-frame handler C0 FIRST, then main-frame handler M1 SECOND.
        let child_sub = program
            .request(
                "page.add_locator_handler",
                &json!({
                    "page_id": page,
                    "locator": child_frame.locator("#child-modal"),
                }),
            )
            .await;
        let main_sub = program
            .request(
                "page.add_locator_handler",
                &json!({
                    "page_id": page,
                    "locator": { "page_id": page, "selector": "#main-modal" },
                }),
            )
            .await;

        // Case 1 (`locator.click`): both overlays appear at 120ms mid-slice.
        let schedule_click = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        setTimeout(() => {
                            document.getElementById('child').contentDocument.querySelector('#child-modal').style.display = 'block';
                            document.querySelector('#main-modal').style.display = 'block';
                        }, 120);
                    }",
                }),
            )
            .await;
        assert!(schedule_click.get("result").is_some(), "{schedule_click}");

        let click_id = program
            .request(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#target" } }),
            )
            .await;

        let click_h1 = program.until_request("locator_handler.handle").await;
        assert_eq!(
            click_h1["params"]["id"],
            json!(child_sub),
            "locator.click: child handler C0 registered first must fire before main handler M1: {click_h1}"
        );
        let hide_child_1 = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => { document.getElementById('child').contentDocument.querySelector('#child-modal').style.display = 'none'; }",
                }),
            )
            .await;
        assert!(hide_child_1.get("result").is_some(), "{hide_child_1}");
        program.reply(&click_h1, json!({})).await;

        let click_h2 = program.until_request("locator_handler.handle").await;
        assert_eq!(
            click_h2["params"]["id"],
            json!(main_sub),
            "locator.click: main handler M1 must fire second: {click_h2}"
        );
        let hide_main_1 = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => { document.querySelector('#main-modal').style.display = 'none'; document.querySelector('#target').disabled = false; }",
                }),
            )
            .await;
        assert!(hide_main_1.get("result").is_some(), "{hide_main_1}");
        program.reply(&click_h2, json!({})).await;

        let click_res = program.answer(click_id).await;
        assert!(
            click_res.get("result").is_some(),
            "locator.click failed after mixed FIFO mid-slice handlers: {click_res}"
        );

        // Case 2 (`locator.drag_to` Phase 1 — S10): `#source` is hidden initially
        // so Phase 1 waits inside its slice while both overlays appear at 120ms.
        let schedule_drag = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        setTimeout(() => {
                            document.getElementById('child').contentDocument.querySelector('#child-modal').style.display = 'block';
                            document.querySelector('#main-modal').style.display = 'block';
                        }, 120);
                    }",
                }),
            )
            .await;
        assert!(schedule_drag.get("result").is_some(), "{schedule_drag}");

        let drag_id = program
            .request(
                "locator.drag_to",
                &json!({
                    "locator": { "page_id": page, "selector": "#source" },
                    "target": { "page_id": page, "selector": "#drop" },
                }),
            )
            .await;

        let drag_h1 = program.until_request("locator_handler.handle").await;
        assert_eq!(
            drag_h1["params"]["id"],
            json!(child_sub),
            "locator.drag_to Phase 1: child handler C0 registered first must fire before main handler M1: {drag_h1}"
        );
        let hide_child_2 = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => { document.getElementById('child').contentDocument.querySelector('#child-modal').style.display = 'none'; }",
                }),
            )
            .await;
        assert!(hide_child_2.get("result").is_some(), "{hide_child_2}");
        program.reply(&drag_h1, json!({})).await;

        let drag_h2 = program.until_request("locator_handler.handle").await;
        assert_eq!(
            drag_h2["params"]["id"],
            json!(main_sub),
            "locator.drag_to Phase 1: main handler M1 must fire second: {drag_h2}"
        );
        let hide_main_2 = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => { document.querySelector('#main-modal').style.display = 'none'; document.querySelector('#source').style.display = 'block'; }",
                }),
            )
            .await;
        assert!(hide_main_2.get("result").is_some(), "{hide_main_2}");
        program.reply(&drag_h2, json!({})).await;

        let drag_res = program.answer(drag_id).await;
        assert!(
            drag_res.get("result").is_some(),
            "locator.drag_to failed after mixed FIFO mid-slice handlers: {drag_res}"
        );

        let counts = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => ({ targetClicks: window.__targetClicks, drops: window.__drops })" }),
            )
            .await;
        assert_eq!(
            counts["result"]["value"],
            json!({ "targetClicks": 1, "drops": 1 }),
            "{counts}"
        );

        program
            .notify("$/cancel", &json!({ "id": child_sub }))
            .await;
        program.notify("$/cancel", &json!({ "id": main_sub })).await;
    });
}
