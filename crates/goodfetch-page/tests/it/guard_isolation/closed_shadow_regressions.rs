//! Real-Chromium AC1 detach/replace + cancellation cleanup tests and R1
//! regression coverage (`#3286`, ADR 0121):
//! - AC1: detach/replace between observation and input on closed shadow roots,
//!   independent per-context input attribution, strict uniqueness, deadline,
//!   and cancellation listener cleanup.
//! - Same-origin & cross-origin OOPIF `World::Main` `evaluate_all`,
//!   `wait_for_function`, and `scroll_collect` over closed shadow roots.
//! - Subframe `locator.aria_snapshot` and `page.aria_snapshot` over closed
//!   shadow roots.
//! - Fresh-document eager strictness (`wait_for(visible)`, `wait_for_count`,
//!   `drag_to`) and cold child-frame strictness (`count`, `is_visible`,
//!   `evaluate`).
//! - Single execution of `evaluate_all(isolated)` under DOM mutation,
//!   `Function.prototype.bind` / `Array.prototype[1]` tamper resistance,
//!   non-array `evaluate_all(main)` reprobe, and `XPath + hasText` consistency.

use goodfetch_protocol::page::{FrameLocator, PageId};
use goodfetch_recording_gate::RecordingGate;
use serde_json::{Map, json};

use crate::handler_page::{Program, settled_or, with_handler_page};

const CLEAN_UP_HOST: &str = "clean-up.test";

/// Waits deterministically in the isolated world (`WalkerDomMode::Plain`,
/// without invalidating `ClosedShadowCache` or draining `SHADOW_OBSERVER_JS`)
/// for a page timer to mark `document.documentElement.dataset.<flag> = '1'`.
async fn wait_for_dataset_flag(program: &mut Program, flag: &str) {
    let ready = program
        .on_page(
            "page.wait_for_function",
            json!({
                "function": format!("() => document.documentElement.dataset.{flag} === '1'"),
                "world": "isolated",
                "timeout": 2000
            }),
        )
        .await;
    assert_eq!(
        ready["result"]["value"],
        json!(true),
        "expected documentElement.dataset.{flag} === '1': {ready}"
    );
}

/// Waits until the engine's CDP command log has sent at least `min_calls`
/// `Runtime.callFunctionOn` commands after `before_cdp`, proving an in-flight
/// guarded call is actively executing in the browser before `$/cancel`.
async fn wait_for_guard_check_in_flight(program: &Program, before_cdp: usize, min_calls: usize) {
    settled_or(
        || {
            program.cdp_commands()[before_cdp..]
                .iter()
                .filter(|method| method.as_str() == "Runtime.callFunctionOn")
                .count()
                >= min_calls
        },
        || {
            format!(
                "expected at least {min_calls} Runtime.callFunctionOn commands after index {before_cdp}; saw {:?}",
                &program.cdp_commands()[before_cdp..]
            )
        },
    )
    .await;
}

/// Real-Chromium AC1 proof for `#3286` (ADR 0121):
/// 1. Detaching and replacing a closed shadow host between `Seen::Armed`
///    observation and pointer landing (on `pointerover`) at the exact same
///    coordinates dispatches zero clicks to the replacement and expires with
///    `deadline_exceeded`.
/// 2. Replacing a closed shadow host on `pointerover` with a duplicate
///    light+closed match preserves strict uniqueness (`target_not_unique`) and
///    dispatches zero clicks to any context.
/// 3. Independent per-context counters prove which closed shadow root received
///    input.
/// 4. Cancelling an in-flight guarded click on a closed shadow root via
///    `$/cancel` leaves no suppressing listener on the closed root and allows
///    subsequent clicks to land cleanly.
///
/// Covers: story:5-17
#[test]
fn closed_shadow_detach_replace_attribution_and_cancel_cleanup() {
    let gate = RecordingGate::new();
    let settings = serde_json::from_value::<Map<String, serde_json::Value>>(json!({
        "browser": { "cdp_command_log": true },
        "timeout": { "action": 700 }
    }))
    .expect("settings map");
    with_handler_page(&gate, settings, async |program| {
        program.goto(CLEAN_UP_HOST, "/").await;
        let page = program.page.clone();

        // 1. Detach/replace closed host on `pointerover` with non-matching
        //    replacement at identical coordinates -> deadline_exceeded, zero
        //    clicks to original or replacement.
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<div id=\"host-orig\"></div>';
                        window.__ac1 = { orig: 0, repl: 0 };
                        const origHost = document.getElementById('host-orig');
                        const origRoot = origHost.attachShadow({ mode: 'closed' });
                        const btn = document.createElement('button');
                        btn.id = 'swap-btn';
                        btn.textContent = 'Original';
                        btn.style.cssText = 'position:fixed;left:80px;top:80px;width:140px;height:40px;';
                        btn.addEventListener('pointerover', () => {
                            origHost.remove();
                            const replHost = document.createElement('div');
                            replHost.id = 'host-repl';
                            document.body.appendChild(replHost);
                            const replRoot = replHost.attachShadow({ mode: 'closed' });
                            const replBtn = document.createElement('button');
                            replBtn.id = 'repl-btn';
                            replBtn.textContent = 'Replacement';
                            replBtn.style.cssText = 'position:fixed;left:80px;top:80px;width:140px;height:40px;';
                            replBtn.addEventListener('click', () => { window.__ac1.repl += 1; });
                            replRoot.appendChild(replBtn);
                        }, { once: true });
                        btn.addEventListener('click', () => { window.__ac1.orig += 1; });
                        origRoot.appendChild(btn);
                    }"
                }),
            )
            .await;

        let replaced_miss = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#swap-btn" } }),
            )
            .await;
        assert_eq!(
            replaced_miss["error"]["data"]["code"].as_str(),
            Some("deadline_exceeded"),
            "detach/replace to non-matching closed root must expire with deadline_exceeded: {replaced_miss}"
        );
        let counts = program
            .on_page("page.evaluate", json!({ "function": "() => window.__ac1" }))
            .await;
        assert_eq!(
            counts["result"]["value"],
            json!({ "orig": 0, "repl": 0 }),
            "zero clicks may dispatch to detached or replacement closed root: {counts}"
        );

        // 2. Detach/replace closed host on `pointerover` introducing a duplicate
        //    match across light DOM + replacement closed root -> target_not_unique,
        //    zero clicks dispatched to any context.
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<div id=\"dup-host-orig\"></div>';
                        window.__ac1Dup = { orig: 0, repl: 0, light: 0 };
                        const origHost = document.getElementById('dup-host-orig');
                        const origRoot = origHost.attachShadow({ mode: 'closed' });
                        const btn = document.createElement('button');
                        btn.className = 'dup-swap';
                        btn.textContent = 'Original';
                        btn.style.cssText = 'position:fixed;left:80px;top:220px;width:140px;height:40px;';
                        btn.addEventListener('pointerover', () => {
                            origHost.remove();
                            const lightBtn = document.createElement('button');
                            lightBtn.className = 'dup-swap';
                            lightBtn.textContent = 'Light dup';
                            lightBtn.style.cssText = 'position:fixed;left:80px;top:280px;width:140px;height:40px;';
                            lightBtn.addEventListener('click', () => { window.__ac1Dup.light += 1; });
                            document.body.appendChild(lightBtn);
                            const replHost = document.createElement('div');
                            document.body.appendChild(replHost);
                            const replRoot = replHost.attachShadow({ mode: 'closed' });
                            const replBtn = document.createElement('button');
                            replBtn.className = 'dup-swap';
                            replBtn.textContent = 'Replacement dup';
                            replBtn.style.cssText = 'position:fixed;left:80px;top:220px;width:140px;height:40px;';
                            replBtn.addEventListener('click', () => { window.__ac1Dup.repl += 1; });
                            replRoot.appendChild(replBtn);
                        }, { once: true });
                        btn.addEventListener('click', () => { window.__ac1Dup.orig += 1; });
                        origRoot.appendChild(btn);
                    }"
                }),
            )
            .await;

        let replaced_dup = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": ".dup-swap" } }),
            )
            .await;
        let dup_counts = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__ac1Dup" }),
            )
            .await;
        assert_eq!(
            replaced_dup["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "replacement introducing light+closed duplicate must raise target_not_unique: {replaced_dup}; counts={dup_counts}"
        );
        assert_eq!(
            dup_counts["result"]["value"],
            json!({ "orig": 0, "repl": 0, "light": 0 }),
            "zero clicks may land when replacement breaks uniqueness: {dup_counts}"
        );

        // 2b. B1 Window A/B race: replace disabled original closed host via
        //     setTimeout(0)/rAF with light+closed duplicates while pre_sync probes
        //     -> target_not_unique, zero clicks.
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<div id=\"race-ab-host\"></div>';
                        window.__ac1RaceAb = { orig: 0, light: 0, repl: 0 };
                        const origHost = document.getElementById('race-ab-host');
                        const origRoot = origHost.attachShadow({ mode: 'closed' });
                        const origBtn = document.createElement('button');
                        origBtn.className = 'race-ab-dup';
                        origBtn.textContent = 'Original disabled';
                        origBtn.disabled = true;
                        origBtn.style.cssText = 'position:fixed;left:80px;top:340px;width:140px;height:40px;';
                        origBtn.addEventListener('click', () => { window.__ac1RaceAb.orig += 1; });
                        origRoot.appendChild(origBtn);
                        setTimeout(() => {
                            requestAnimationFrame(() => {
                                origHost.remove();
                                const lightBtn = document.createElement('button');
                                lightBtn.className = 'race-ab-dup';
                                lightBtn.textContent = 'Light race dup';
                                lightBtn.style.cssText = 'position:fixed;left:80px;top:340px;width:140px;height:40px;';
                                lightBtn.addEventListener('click', () => { window.__ac1RaceAb.light += 1; });
                                document.body.appendChild(lightBtn);
                                const replHost = document.createElement('div');
                                document.body.appendChild(replHost);
                                const replRoot = replHost.attachShadow({ mode: 'closed' });
                                const replBtn = document.createElement('button');
                                replBtn.className = 'race-ab-dup';
                                replBtn.textContent = 'Closed race dup';
                                replBtn.style.cssText = 'position:fixed;left:80px;top:400px;width:140px;height:40px;';
                                replBtn.addEventListener('click', () => { window.__ac1RaceAb.repl += 1; });
                                replRoot.appendChild(replBtn);
                            });
                        }, 0);
                    }"
                }),
            )
            .await;

        let race_ab = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": ".race-ab-dup" } }),
            )
            .await;
        let race_ab_counts = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__ac1RaceAb" }),
            )
            .await;
        assert_eq!(
            race_ab["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "Window A/B light+closed duplicate must raise target_not_unique: {race_ab}; counts={race_ab_counts}"
        );
        assert_eq!(
            race_ab_counts["result"]["value"],
            json!({ "orig": 0, "light": 0, "repl": 0 }),
            "zero clicks may land under Window A/B race: {race_ab_counts}"
        );

        // 2c. B1 existing-host `attachShadow` epoch-bump: attach a closed shadow
        //     root onto an already-tracked light-DOM element with zero light-DOM
        //     `childList` mutation while `#epoch-light` becomes enabled ->
        //     `DOM.shadowRootPushed` bumps epoch, triggers resync, raises
        //     `target_not_unique`, zero clicks.
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<div id=\"epoch-seed\"></div><div id=\"epoch-host\"></div><button id=\"epoch-light\" class=\"epoch-dup\" disabled style=\"position:fixed;left:260px;top:220px;width:140px;height:40px;\">Light</button>';
                        window.__ac1Epoch = { light: 0, closed: 0 };
                        document.getElementById('epoch-seed').attachShadow({ mode: 'closed' });
                        document.getElementById('epoch-light').addEventListener('click', () => {
                            window.__ac1Epoch.light += 1;
                        });
                    }"
                }),
            )
            .await;
        let pre_epoch_count = program
            .call(
                "locator.count",
                &json!({ "locator": { "page_id": page, "selector": ".epoch-dup" } }),
            )
            .await;
        assert_eq!(pre_epoch_count["result"]["count"], json!(1));
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        setTimeout(() => {
                            const host = document.getElementById('epoch-host');
                            const root = host.attachShadow({ mode: 'closed' });
                            const btn = document.createElement('button');
                            btn.className = 'epoch-dup';
                            btn.textContent = 'Closed epoch dup';
                            btn.style.cssText = 'position:fixed;left:260px;top:280px;width:140px;height:40px;';
                            btn.addEventListener('click', () => { window.__ac1Epoch.closed += 1; });
                            root.appendChild(btn);
                            document.getElementById('epoch-light').disabled = false;
                        }, 40);
                    }"
                }),
            )
            .await;

        let epoch_dup = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": ".epoch-dup" } }),
            )
            .await;
        let epoch_counts = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__ac1Epoch" }),
            )
            .await;
        assert_eq!(
            epoch_dup["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "existing-host attachShadow epoch bump must raise target_not_unique: {epoch_dup}; counts={epoch_counts}"
        );
        assert_eq!(
            epoch_counts["result"]["value"],
            json!({ "light": 0, "closed": 0 }),
            "zero clicks may land after existing-host attachShadow epoch bump: {epoch_counts}"
        );

        // 3. Independent per-context attribution across two sibling closed shadow roots.
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<div id=\"host-a\"></div><div id=\"host-b\"></div>';
                        window.__ac1Attr = { a: 0, b: 0 };
                        const ra = document.getElementById('host-a').attachShadow({ mode: 'closed' });
                        const btnA = document.createElement('button');
                        btnA.id = 'ctx-a-btn';
                        btnA.textContent = 'Context A';
                        btnA.addEventListener('click', (e) => { if (e.isTrusted) window.__ac1Attr.a += 1; });
                        ra.appendChild(btnA);
                        const rb = document.getElementById('host-b').attachShadow({ mode: 'closed' });
                        const btnB = document.createElement('button');
                        btnB.id = 'ctx-b-btn';
                        btnB.textContent = 'Context B';
                        btnB.addEventListener('click', (e) => { if (e.isTrusted) window.__ac1Attr.b += 1; });
                        rb.appendChild(btnB);
                    }"
                }),
            )
            .await;

        let clicked_b = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#ctx-b-btn" } }),
            )
            .await;
        assert!(
            clicked_b.get("result").is_some(),
            "click on context B closed root failed: {clicked_b}"
        );
        let attr = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__ac1Attr" }),
            )
            .await;
        assert_eq!(
            attr["result"]["value"],
            json!({ "a": 0, "b": 1 }),
            "input must be attributed exclusively to context B: {attr}"
        );

        // 4. Cancellation cleanup via `$/cancel` on a waiting closed-shadow click:
        //    leaves no suppressing capture listener on the closed shadow root and
        //    allows a follow-up click to land cleanly.
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<div id=\"cancel-host\"></div>';
                        window.__cancelClicks = 0;
                        const root = document.getElementById('cancel-host').attachShadow({ mode: 'closed' });
                        const btn = document.createElement('button');
                        btn.id = 'cancel-btn';
                        btn.textContent = 'Cancel Target';
                        btn.disabled = true;
                        btn.addEventListener('click', (e) => { if (e.isTrusted) window.__cancelClicks += 1; });
                        root.appendChild(btn);
                        window.__enableAndProbeCancelBtn = () => {
                            btn.disabled = false;
                            const ev = new PointerEvent('pointerdown', { bubbles: true, composed: true, cancelable: true });
                            btn.dispatchEvent(ev);
                            return ev.defaultPrevented;
                        };
                    }"
                }),
            )
            .await;

        let before_cdp = program.cdp_commands().len();
        let sent = program
            .request(
                "locator.click",
                &json!({
                    "locator": { "page_id": page, "selector": "#cancel-btn" }
                }),
            )
            .await;
        wait_for_guard_check_in_flight(program, before_cdp, 2).await;
        program.notify("$/cancel", &json!({ "id": sent })).await;
        let cancelled = program.answer(sent).await;
        assert_eq!(
            cancelled["error"]["data"]["code"].as_str(),
            Some("call_cancelled"),
            "cancelled closed-shadow click must return call_cancelled: {cancelled}"
        );

        let prevented = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__enableAndProbeCancelBtn()" }),
            )
            .await;
        assert_eq!(
            prevented["result"]["value"],
            json!(false),
            "cancelled closed-shadow click must not leave suppressing listeners on the closed root: {prevented}"
        );

        let after_cancel = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#cancel-btn" } }),
            )
            .await;
        assert!(
            after_cancel.get("result").is_some(),
            "follow-up closed-shadow click after cancellation failed: {after_cancel}"
        );
        let cancel_clicks = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__cancelClicks" }),
            )
            .await;
        assert_eq!(cancel_clicks["result"]["value"], json!(1));
    });
}

/// Real-Chromium regression proof for Disp B1, B2, B3 & N1 / Spec B2, B3, B4:
/// - Fresh-page eager strictness (`wait_for(visible)`, `wait_for_count`, `drag_to`).
/// - `page.aria_snapshot` over imperative + declarative closed shadow roots.
/// - Fresh `XPath + hasText` filter consistency before and after CSS sync.
/// - Cold same-origin subframe strictness (`count`, `is_visible`, `evaluate`).
/// - Same-origin & cross-origin OOPIF `World::Main` `evaluate_all`,
///   `wait_for_function`, `scroll_collect`, `LocatorFrame::Any`, and
///   subframe `locator.aria_snapshot` over closed shadow roots.
///
/// Covers: story:5-17
#[test]
fn closed_shadow_subframe_main_world_aria_snapshot_and_fresh_strictness() {
    let gate = RecordingGate::new();
    let settings = serde_json::from_value::<Map<String, serde_json::Value>>(json!({
        "timeout": { "action": 750, "wait": 750 }
    }))
    .expect("settings map");
    with_handler_page(&gate, settings, async |program| {
        let page = program.page.clone();
        let page_id = PageId(page.clone());

        // 1. Fresh-page eager `wait_for(visible)` strictness across light + closed roots.
        program.goto(CLEAN_UP_HOST, "/guard-closed-shadow").await;
        let fresh_wait_vis = program
            .call(
                "locator.wait_for",
                &json!({
                    "locator": { "page_id": page, "selector": ".dup-item" },
                    "state": "visible"
                }),
            )
            .await;
        assert_eq!(
            fresh_wait_vis["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "fresh-page wait_for(visible) on light+closed dup must raise target_not_unique: {fresh_wait_vis}"
        );

        // 1b. B3 boundary-timeout main-frame wait_for(visible, timeout=1015) -> target_not_unique.
        let boundary_main_wait = program
            .call(
                "locator.wait_for",
                &json!({
                    "locator": { "page_id": page, "selector": ".dup-item" },
                    "state": "visible",
                    "timeout": 1015
                }),
            )
            .await;
        assert_eq!(
            boundary_main_wait["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "boundary-timeout (1015 ms) main-frame wait_for on light+closed dup must raise target_not_unique: {boundary_main_wait}"
        );

        // 2. Fresh-page eager `wait_for_count` sees both light + closed matches (count == 2, so max=1 times out).
        program.goto(CLEAN_UP_HOST, "/guard-closed-shadow").await;
        let fresh_wait_count = program
            .call(
                "locator.wait_for_count",
                &json!({
                    "locator": { "page_id": page, "selector": ".dup-item" },
                    "count": { "min": 1, "max": 1 },
                    "timeout": 400
                }),
            )
            .await;
        assert_eq!(
            fresh_wait_count["error"]["data"]["code"].as_str(),
            Some("deadline_exceeded"),
            "fresh-page wait_for_count(1..=1) on light+closed dup (actual 2) must time out: {fresh_wait_count}"
        );

        // 3. Fresh-page eager `drag_to` strictness across light + closed roots.
        program.goto(CLEAN_UP_HOST, "/guard-closed-shadow").await;
        let fresh_drag = program
            .call(
                "locator.drag_to",
                &json!({
                    "locator": { "page_id": page, "selector": ".dup-item" },
                    "target": { "page_id": page, "selector": "#closed-btn" }
                }),
            )
            .await;
        assert_eq!(
            fresh_drag["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "fresh-page drag_to on light+closed dup must raise target_not_unique: {fresh_drag}"
        );

        // 4. `page.aria_snapshot` reaches imperative & declarative closed roots without exposing shadowRoot.
        let page_snap = program
            .call("page.aria_snapshot", &json!({ "page_id": page }))
            .await;
        let snap_text = page_snap["result"]["snapshot"]
            .as_str()
            .expect("page.aria_snapshot string");
        assert!(
            snap_text.contains("Closed button") && snap_text.contains("Declarative closed"),
            "page.aria_snapshot missed closed shadow root nodes: {snap_text}"
        );

        // 5. Fresh-page `XPath + hasText` filter returns the same count before and after CSS sync (Disp N1).
        program.goto(CLEAN_UP_HOST, "/guard-closed-shadow").await;
        let xpath_has_text = json!({
            "page_id": page,
            "selector": "//div[@id='closed-host']",
            "steps": [{ "kind": "filter", "has_text": "Closed button" }]
        });
        let before_css = program
            .call("locator.count", &json!({ "locator": xpath_has_text }))
            .await;
        assert_eq!(
            before_css["result"]["count"],
            json!(1),
            "fresh XPath+hasText must sync closed roots and return 1: {before_css}"
        );
        let _ = program
            .call(
                "locator.count",
                &json!({ "locator": { "page_id": page, "selector": "#closed-btn" } }),
            )
            .await;
        let after_css = program
            .call("locator.count", &json!({ "locator": xpath_has_text }))
            .await;
        assert_eq!(
            after_css["result"]["count"],
            json!(1),
            "XPath+hasText must stay consistent after CSS sync: {after_css}"
        );

        // 6. Same-origin iframe (`/guard-closed-shadow`) + cross-origin OOPIF (`/guard-oopif-frame`):
        //    verify cold subframe strictness, World::Main evaluate_all / wait_for_function /
        //    scroll_collect, LocatorFrame::Any, and subframe locator.aria_snapshot.
        program.goto(CLEAN_UP_HOST, "/guard-oopif").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => new Promise((resolve) => {
                        const f = document.createElement('iframe');
                        f.id = 'same';
                        f.width = '420';
                        f.height = '260';
                        f.onload = () => resolve(true);
                        f.src = '/guard-closed-shadow';
                        document.body.appendChild(f);
                    })"
                }),
            )
            .await;

        let same_frame = FrameLocator::new(page_id.clone(), Some("#same"));
        let oopif_frame = FrameLocator::new(page_id.clone(), Some("#oopif"));
        let any_frame = FrameLocator::new(page_id, None);

        // Wait for cross-origin OOPIF closed root to finish loading.
        let oopif_ready = program
            .call(
                "locator.wait_for",
                &json!({
                    "locator": oopif_frame.locator("#oopif-closed-btn"),
                    "state": "visible",
                    "timeout": 2000
                }),
            )
            .await;
        assert!(
            oopif_ready.get("result").is_some(),
            "OOPIF closed-shadow button did not become visible: {oopif_ready}"
        );

        // Cold `#same` child frame: first touch must see light + closed dup (2, target_not_unique).
        let same_dup_count = program
            .call(
                "locator.count",
                &json!({ "locator": same_frame.locator(".dup-item") }),
            )
            .await;
        assert_eq!(
            same_dup_count["result"]["count"],
            json!(2),
            "cold same-origin subframe count must include closed shadow match: {same_dup_count}"
        );
        let same_dup_vis = program
            .call(
                "locator.is_visible",
                &json!({ "locator": same_frame.locator(".dup-item") }),
            )
            .await;
        assert_eq!(
            same_dup_vis["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "same-origin subframe is_visible across light+closed must raise target_not_unique: {same_dup_vis}"
        );
        let same_dup_eval = program
            .call(
                "locator.evaluate",
                &json!({
                    "locator": same_frame.locator(".dup-item"),
                    "function": "(el) => el.id",
                    "world": "isolated"
                }),
            )
            .await;
        assert_eq!(
            same_dup_eval["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "same-origin subframe locator.evaluate across light+closed must raise target_not_unique: {same_dup_eval}"
        );

        // Same-origin subframe `World::Main` evaluate_all, wait_for_function, scroll_collect.
        let same_eval_all = program
            .call(
                "locator.evaluate_all",
                &json!({
                    "locator": same_frame.locator("#closed-btn"),
                    "function": "(els) => ({ ids: els.map((e) => e.id), secret: window.__pageSecret })",
                    "world": "main"
                }),
            )
            .await;
        assert_eq!(
            same_eval_all["result"]["value"],
            json!({ "ids": ["closed-btn"], "secret": "closed-shadow-page-global" }),
            "same-origin subframe evaluate_all(main) failed: {same_eval_all}"
        );
        let same_wait_fn = program
            .call(
                "locator.wait_for_function",
                &json!({
                    "locator": same_frame.locator("#closed-btn"),
                    "function": "(el) => ({ id: el.id, secret: window.__pageSecret })",
                    "world": "main",
                    "timeout": 2000
                }),
            )
            .await;
        assert_eq!(
            same_wait_fn["result"]["value"],
            json!({ "id": "closed-btn", "secret": "closed-shadow-page-global" }),
            "same-origin subframe wait_for_function(main) failed: {same_wait_fn}"
        );
        let same_collect = program
            .call(
                "locator.scroll_collect",
                &json!({
                    "locator": same_frame.locator(".dup-item"),
                    "function": "(el) => ({ key: el.id, value: { id: el.id, secret: window.__pageSecret } })",
                    "world": "main",
                    "step_wait": 50,
                    "idle_steps": 1,
                    "timeout": 2000
                }),
            )
            .await;
        assert_eq!(
            same_collect["result"]["rows"].as_array().map(Vec::len),
            Some(2),
            "same-origin subframe scroll_collect(main) must return light + closed rows: {same_collect}"
        );

        // Cross-origin OOPIF `World::Main` evaluate_all, wait_for_function, scroll_collect, and LocatorFrame::Any.
        let oopif_eval_all = program
            .call(
                "locator.evaluate_all",
                &json!({
                    "locator": oopif_frame.locator("#oopif-closed-btn"),
                    "function": "(els) => els.map((e) => e.id)",
                    "world": "main"
                }),
            )
            .await;
        assert_eq!(
            oopif_eval_all["result"]["value"],
            json!(["oopif-closed-btn"]),
            "OOPIF evaluate_all(main) failed: {oopif_eval_all}"
        );
        let oopif_wait_fn = program
            .call(
                "locator.wait_for_function",
                &json!({
                    "locator": oopif_frame.locator("#oopif-closed-btn"),
                    "function": "(el) => el.id",
                    "world": "main",
                    "timeout": 2000
                }),
            )
            .await;
        assert_eq!(
            oopif_wait_fn["result"]["value"],
            json!("oopif-closed-btn"),
            "OOPIF wait_for_function(main) failed: {oopif_wait_fn}"
        );
        let oopif_collect = program
            .call(
                "locator.scroll_collect",
                &json!({
                    "locator": oopif_frame.locator("#oopif-closed-btn"),
                    "function": "(el) => ({ key: el.id, value: el.textContent })",
                    "world": "main",
                    "step_wait": 50,
                    "idle_steps": 1,
                    "timeout": 2000
                }),
            )
            .await;
        assert_eq!(
            oopif_collect["result"]["rows"],
            json!(["OOPIF closed button"]),
            "OOPIF scroll_collect(main) failed: {oopif_collect}"
        );
        let any_eval_all = program
            .call(
                "locator.evaluate_all",
                &json!({
                    "locator": any_frame.locator("#oopif-closed-btn"),
                    "function": "(els) => els.map((e) => e.id)",
                    "world": "main"
                }),
            )
            .await;
        assert_eq!(
            any_eval_all["result"]["value"],
            json!(["oopif-closed-btn"]),
            "LocatorFrame::Any evaluate_all(main) failed: {any_eval_all}"
        );

        // Subframe `locator.aria_snapshot` in both same-origin iframe and cross-origin OOPIF.
        let same_snap = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": same_frame.locator("#closed-btn") }),
            )
            .await;
        assert!(
            same_snap["result"]["snapshot"]
                .as_str()
                .is_some_and(|s| s.contains("Closed button")),
            "same-origin subframe locator.aria_snapshot failed: {same_snap}"
        );
        let oopif_snap = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": oopif_frame.locator("#oopif-closed-btn") }),
            )
            .await;
        assert!(
            oopif_snap["result"]["snapshot"]
                .as_str()
                .is_some_and(|s| s.contains("OOPIF closed button")),
            "OOPIF locator.aria_snapshot failed: {oopif_snap}"
        );

        // 7. B3 boundary-timeout subframe wait_for(visible, timeout=1020 & 1050) -> target_not_unique.
        let sub_boundary_1020 = program
            .call(
                "locator.wait_for",
                &json!({
                    "locator": same_frame.locator(".dup-item"),
                    "state": "visible",
                    "timeout": 1020
                }),
            )
            .await;
        assert_eq!(
            sub_boundary_1020["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "boundary-timeout (1020 ms) #same subframe wait_for must raise target_not_unique: {sub_boundary_1020}"
        );
        let sub_boundary_1050 = program
            .call(
                "locator.wait_for",
                &json!({
                    "locator": same_frame.locator(".dup-item"),
                    "state": "visible",
                    "timeout": 1050
                }),
            )
            .await;
        assert_eq!(
            sub_boundary_1050["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "boundary-timeout (1050 ms) #same subframe wait_for must raise target_not_unique: {sub_boundary_1050}"
        );

        // 8. B4 same-origin subframe prototype tampering (`Array.prototype[0]`/`[1]` +
        //    `Function.prototype.bind`) must not break `scroll_collect(main)`.
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        const w = document.getElementById('same').contentWindow;
                        w.Function.prototype.bind = () => { throw new Error('TAMPERED_BIND'); };
                        w.Object.defineProperty(w.Array.prototype, 0, {
                            configurable: true,
                            set() { throw new Error('TAMPERED_ARRAY_0'); }
                        });
                        w.Object.defineProperty(w.Array.prototype, 1, {
                            configurable: true,
                            set() { throw new Error('TAMPERED_ARRAY_1'); }
                        });
                    }"
                }),
            )
            .await;
        let same_tamper_collect = program
            .call(
                "locator.scroll_collect",
                &json!({
                    "locator": same_frame.locator(".dup-item"),
                    "function": "(el) => ({ key: el.id, value: el.id })",
                    "world": "main",
                    "step_wait": 50,
                    "idle_steps": 1,
                    "timeout": 2000
                }),
            )
            .await;
        assert_eq!(
            same_tamper_collect["result"]["rows"],
            json!(["light-dup", "closed-dup"]),
            "#same subframe scroll_collect(main) broke under prototype tampering: {same_tamper_collect}"
        );
    });
}

/// Real-Chromium regression proof for Disp B4, B5, B6 & Std B3:
/// - `evaluate_all(isolated)` never double-executes user callbacks when the
///   callback itself mutates the DOM or when DOM mutated beforehand.
/// - `locator.evaluate(main)` and `locator.evaluate_all(main)` survive page
///   prototype tampering (`Function.prototype.bind` and `Array.prototype[1]`).
/// - `evaluate_all(main)` with a non-array return shape still discovers
///   timer-attached closed shadow roots via pre-eval reprobe and runs once.
#[test]
fn closed_shadow_single_exec_prototype_tamper_and_non_array_reprobe() {
    let gate = RecordingGate::new();
    let settings = Map::from_iter([("browser".to_owned(), json!({ "cdp_command_log": true }))]);
    with_handler_page(&gate, settings, async |program| {
        program.goto(CLEAN_UP_HOST, "/guard-closed-shadow").await;
        let page = program.page.clone();

        // Warm closed shadow roots on `/guard-closed-shadow`.
        let warmed = program
            .call(
                "locator.count",
                &json!({ "locator": { "page_id": page, "selector": "#closed-btn" } }),
            )
            .await;
        assert_eq!(warmed["result"]["count"], json!(1));

        // 0. B2: `World::Isolated` wrapper must not bind `m` in user function scope (ADR 0085).
        let global_m = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => { globalThis.m = 'user-global'; return m; }",
                    "world": "isolated"
                }),
            )
            .await;
        assert_eq!(
            global_m["result"]["value"],
            json!("user-global"),
            "World::Isolated wrapper must not shadow globalThis.m: {global_m}"
        );
        let undeclared_m = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => { delete globalThis.m; return m; }",
                    "world": "isolated"
                }),
            )
            .await;
        assert_eq!(
            undeclared_m["error"]["data"]["code"].as_str(),
            Some("page_function_failed"),
            "undeclared m after delete globalThis.m must fail: {undeclared_m}"
        );
        assert_eq!(
            undeclared_m["error"]["data"]["name"].as_str(),
            Some("ReferenceError"),
            "undeclared m must throw ReferenceError: {undeclared_m}"
        );
        let eval_all_m = program
            .call(
                "locator.evaluate_all",
                &json!({
                    "locator": { "page_id": page, "selector": "#closed-btn" },
                    "function": "(els) => ({ len: els.length, typeof_m: typeof m })",
                    "world": "isolated"
                }),
            )
            .await;
        assert_eq!(
            eval_all_m["result"]["value"],
            json!({ "len": 1, "typeof_m": "undefined" }),
            "isolated locator.evaluate_all must not leak wrapper parameter m: {eval_all_m}"
        );

        // 1. Disp B4: isolated `evaluate_all` whose callback mutates the DOM runs ONCE.
        let single_exec = program
            .call(
                "locator.evaluate_all",
                &json!({
                    "locator": { "page_id": page, "selector": "#closed-btn" },
                    "function": "(els) => { globalThis.__b4Calls = (globalThis.__b4Calls || 0) + 1; document.body.appendChild(document.createElement('div')); return { calls: globalThis.__b4Calls, len: els.length }; }",
                    "world": "isolated"
                }),
            )
            .await;
        assert_eq!(
            single_exec["result"]["value"],
            json!({ "calls": 1, "len": 1 }),
            "isolated evaluate_all must not double-execute callback when callback mutates DOM: {single_exec}"
        );

        // Prior DOM mutation adding a new closed root syncs BEFORE executing callback once.
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        const host = document.createElement('div');
                        document.body.appendChild(host);
                        const root = host.attachShadow({ mode: 'closed' });
                        const btn = document.createElement('button');
                        btn.id = 'late-closed-btn';
                        btn.textContent = 'Late';
                        root.appendChild(btn);
                    }"
                }),
            )
            .await;
        let after_prior_mut = program
            .call(
                "locator.evaluate_all",
                &json!({
                    "locator": { "page_id": page, "selector": "#closed-btn, #late-closed-btn" },
                    "function": "(els) => { globalThis.__b4PriorCalls = (globalThis.__b4PriorCalls || 0) + 1; return { calls: globalThis.__b4PriorCalls, ids: els.map((e) => e.id) }; }",
                    "world": "isolated"
                }),
            )
            .await;
        assert_eq!(
            after_prior_mut["result"]["value"],
            json!({ "calls": 1, "ids": ["closed-btn", "late-closed-btn"] }),
            "prior DOM mutation must sync before running isolated callback once: {after_prior_mut}"
        );

        // 2. Disp B5 + B4: prototype tampering on `Function.prototype.bind` and
        //    `Array.prototype[0]`/`[1]` must not break `locator.evaluate(main)`,
        //    `locator.evaluate_all(main)`, or `locator.scroll_collect(main)`.
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        Function.prototype.bind = () => { throw new Error('TAMPERED_BIND'); };
                        Object.defineProperty(Array.prototype, 0, {
                            configurable: true,
                            set() { throw new Error('TAMPERED_ARRAY_0'); }
                        });
                        Object.defineProperty(Array.prototype, 1, {
                            configurable: true,
                            set() { throw new Error('TAMPERED_ARRAY_1'); }
                        });
                    }"
                }),
            )
            .await;
        let tamper_one = program
            .call(
                "locator.evaluate",
                &json!({
                    "locator": { "page_id": page, "selector": "#closed-btn" },
                    "function": "(el) => el.id",
                    "world": "main"
                }),
            )
            .await;
        assert_eq!(
            tamper_one["result"]["value"],
            json!("closed-btn"),
            "locator.evaluate(main) broke under prototype tampering: {tamper_one}"
        );
        let tamper_all = program
            .call(
                "locator.evaluate_all",
                &json!({
                    "locator": { "page_id": page, "selector": ".dup-item" },
                    "function": "(els) => { const out = []; Object.defineProperty(out, 0, { value: els[0].id, enumerable: true, configurable: true, writable: true }); Object.defineProperty(out, 1, { value: els[1].id, enumerable: true, configurable: true, writable: true }); return out; }",
                    "world": "main"
                }),
            )
            .await;
        assert_eq!(
            tamper_all["result"]["value"],
            json!(["light-dup", "closed-dup"]),
            "locator.evaluate_all(main) broke under prototype tampering: {tamper_all}"
        );
        let tamper_collect = program
            .call(
                "locator.scroll_collect",
                &json!({
                    "locator": { "page_id": page, "selector": ".dup-item" },
                    "function": "(el) => ({ key: el.id, value: el.id })",
                    "world": "main",
                    "step_wait": 50,
                    "idle_steps": 1,
                    "timeout": 2000
                }),
            )
            .await;
        assert_eq!(
            tamper_collect["result"]["rows"],
            json!(["light-dup", "closed-dup"]),
            "locator.scroll_collect(main) on /guard-closed-shadow broke under prototype tampering: {tamper_collect}"
        );

        // 3. Disp B6: non-array return shape in `evaluate_all(main)` discovers a
        //    timer-attached closed root on an existing host after None was cached,
        //    and executes the user callback exactly once.
        program.goto(CLEAN_UP_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<div id=\"timer-host\"></div>';
                        window.__b6Calls = 0;
                        setTimeout(() => {
                            const r = document.getElementById('timer-host').attachShadow({ mode: 'closed' });
                            const b = document.createElement('button');
                            b.id = 'timer-closed-btn';
                            b.textContent = 'Timer';
                            r.appendChild(b);
                            document.documentElement.dataset.b6Ready = '1';
                        }, 100);
                    }"
                }),
            )
            .await;
        let pre = program
            .call(
                "locator.count",
                &json!({ "locator": { "page_id": page, "selector": "#timer-closed-btn" } }),
            )
            .await;
        assert_eq!(pre["result"]["count"], json!(0));
        wait_for_dataset_flag(program, "b6Ready").await;

        let non_array = program
            .call(
                "locator.evaluate_all",
                &json!({
                    "locator": { "page_id": page, "selector": "#timer-closed-btn" },
                    "function": "(els) => { window.__b6Calls += 1; return { count: els.length, calls: window.__b6Calls }; }",
                    "world": "main"
                }),
            )
            .await;
        assert_eq!(
            non_array["result"]["value"],
            json!({ "count": 1, "calls": 1 }),
            "non-array evaluate_all(main) must discover timer-attached closed root and run once: {non_array}"
        );

        // 4. Std B3: cancelling an in-flight `locator.evaluate` on a closed
        //    shadow target returns `call_cancelled` and subsequent `locator.evaluate`
        //    and `locator.evaluate_all(main)` continue recycling `evalTargets` cleanly.
        let before_eval_cdp = program.cdp_commands().len();
        let eval_sent = program
            .request(
                "locator.evaluate",
                &json!({
                    "locator": { "page_id": page, "selector": "#never-present-closed" },
                    "function": "(el) => el.id",
                    "world": "main"
                }),
            )
            .await;
        wait_for_guard_check_in_flight(program, before_eval_cdp, 2).await;
        program
            .notify("$/cancel", &json!({ "id": eval_sent }))
            .await;
        let eval_cancelled = program.answer(eval_sent).await;
        assert_eq!(
            eval_cancelled["error"]["data"]["code"].as_str(),
            Some("call_cancelled"),
            "cancelled locator.evaluate must return call_cancelled: {eval_cancelled}"
        );
        let follow_up_eval = program
            .call(
                "locator.evaluate",
                &json!({
                    "locator": { "page_id": page, "selector": "#timer-closed-btn" },
                    "function": "(el) => el.id",
                    "world": "main"
                }),
            )
            .await;
        assert_eq!(
            follow_up_eval["result"]["value"],
            json!("timer-closed-btn"),
            "follow-up locator.evaluate after cancellation failed: {follow_up_eval}"
        );

        // 5. B4 on 0-closed-root `/`: tampering `Array.prototype[0]`/`[1]` and
        //    `Function.prototype.bind` must not break `locator.scroll_collect(main)`.
        program.goto(CLEAN_UP_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<div class=\"zero-item\" id=\"z1\">First</div><div class=\"zero-item\" id=\"z2\">Second</div>';
                        Function.prototype.bind = () => { throw new Error('TAMPERED_BIND'); };
                        Object.defineProperty(Array.prototype, 0, {
                            configurable: true,
                            set() { throw new Error('TAMPERED_ARRAY_0'); }
                        });
                        Object.defineProperty(Array.prototype, 1, {
                            configurable: true,
                            set() { throw new Error('TAMPERED_ARRAY_1'); }
                        });
                    }"
                }),
            )
            .await;
        let zero_root_collect = program
            .call(
                "locator.scroll_collect",
                &json!({
                    "locator": { "page_id": page, "selector": ".zero-item" },
                    "function": "(el) => ({ key: el.id, value: el.id })",
                    "world": "main",
                    "step_wait": 50,
                    "idle_steps": 1,
                    "timeout": 2000
                }),
            )
            .await;
        assert_eq!(
            zero_root_collect["result"]["rows"],
            json!(["z1", "z2"]),
            "0-closed-root locator.scroll_collect(main) broke under prototype tampering: {zero_root_collect}"
        );
    });
}

/// Real-Chromium regression proof for R3 B1 & B2 (`#3286`, ADR 0121):
/// 1. B1: `locator.wait_for(visible)` while waiting on a hidden light element
///    must not drop `dom_mutated` when a detached closed shadow duplicate is
///    appended during Poll 1 and the light element unhides on Poll 2 ->
///    `target_not_unique` and subsequent `locator.count == 2` (both with and
///    without a pre-existing closed root).
/// 2. B2: A closed shadow root attached while disconnected and appended into
///    an existing open OR closed `ShadowRoot` must fire `GUARD_BUNDLE`'s
///    `MutationObserver`, trigger resync, raise `target_not_unique`, dispatch
///    zero clicks, and keep subsequent `locator.count == 2`.
#[test]
fn closed_shadow_wait_mutated_during_waiting_and_nested_shadow_append() {
    let gate = RecordingGate::new();
    let settings = serde_json::from_value::<Map<String, serde_json::Value>>(json!({
        "timeout": { "action": 1200 }
    }))
    .expect("settings map");
    with_handler_page(&gate, settings, async |program| {
        let page = program.page.clone();

        // 1. B1 (both with and without a pre-existing closed root).
        let mut run_b1 = async |seed_closed: bool, label: &str| {
            program.goto(CLEAN_UP_HOST, "/").await;
            let setup = if seed_closed {
                "() => { document.body.innerHTML = '<div id=\"w-seed\"></div><button id=\"w-light\" class=\"w-dup\" style=\"display:none\">Light</button>'; document.getElementById('w-seed').attachShadow({ mode: 'closed' }); }"
            } else {
                "() => { document.body.innerHTML = '<button id=\"w-light\" class=\"w-dup\" style=\"display:none\">Light</button>'; }"
            };
            let _ = program
                .on_page("page.evaluate", json!({ "function": setup }))
                .await;
            assert_eq!(
                program
                    .call(
                        "locator.count",
                        &json!({ "locator": { "page_id": page, "selector": ".w-dup" } }),
                    )
                    .await["result"]["count"],
                json!(1)
            );
            let _ = program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "() => {
                            setTimeout(() => {
                                const host = document.createElement('div');
                                const root = host.attachShadow({ mode: 'closed' });
                                const btn = document.createElement('button');
                                btn.className = 'w-dup';
                                btn.textContent = 'Closed Visible';
                                root.appendChild(btn);
                                document.body.appendChild(host);
                            }, 50);
                            setTimeout(() => {
                                document.getElementById('w-light').style.display = '';
                            }, 380);
                        }"
                    }),
                )
                .await;
            let waited = program
                .call(
                    "locator.wait_for",
                    &json!({
                        "locator": { "page_id": page, "selector": ".w-dup" },
                        "state": "visible",
                        "timeout": 1500
                    }),
                )
                .await;
            assert_eq!(
                waited["error"]["data"]["code"].as_str(),
                Some("target_not_unique"),
                "B1 ({label}) must raise target_not_unique: {waited}"
            );
            assert_eq!(
                program
                    .call(
                        "locator.count",
                        &json!({ "locator": { "page_id": page, "selector": ".w-dup" } }),
                    )
                    .await["result"]["count"],
                json!(2),
                "B1 ({label}) must leave ClosedShadowCache fresh (count == 2)"
            );
        };
        run_b1(true, "with_seed_closed").await;
        run_b1(false, "no_seed_closed").await;

        // 2. B2 (detached closed shadow host appended inside existing OPEN or CLOSED shadow root).
        let mut run_b2 = async |outer_mode: &str| {
            program.goto(CLEAN_UP_HOST, "/").await;
            let _ = program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": format!(
                            "() => {{
                                document.body.innerHTML = '<div id=\"outer-host\"></div><button id=\"n-light\" class=\"n-dup\" disabled style=\"position:fixed;left:80px;top:80px;width:140px;height:40px;\">Light</button>';
                                window.__b2 = {{ light: 0, nested: 0 }};
                                window.__outerRoot = document.getElementById('outer-host').attachShadow({{ mode: '{outer_mode}' }});
                                document.getElementById('n-light').addEventListener('click', () => {{ window.__b2.light += 1; }});
                            }}"
                        )
                    }),
                )
                .await;
            assert_eq!(
                program
                    .call(
                        "locator.count",
                        &json!({ "locator": { "page_id": page, "selector": ".n-dup" } }),
                    )
                    .await["result"]["count"],
                json!(1)
            );
            let _ = program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "() => {
                            setTimeout(() => {
                                const inner = document.createElement('div');
                                const r = inner.attachShadow({ mode: 'closed' });
                                const btn = document.createElement('button');
                                btn.className = 'n-dup';
                                btn.textContent = 'Nested';
                                btn.addEventListener('click', () => { window.__b2.nested += 1; });
                                r.appendChild(btn);
                                window.__outerRoot.appendChild(inner);
                                document.getElementById('n-light').disabled = false;
                            }, 40);
                        }"
                    }),
                )
                .await;
            let clicked = program
                .call(
                    "locator.click",
                    &json!({ "locator": { "page_id": page, "selector": ".n-dup" } }),
                )
                .await;
            let counts = program
                .on_page("page.evaluate", json!({ "function": "() => window.__b2" }))
                .await;
            assert_eq!(
                clicked["error"]["data"]["code"].as_str(),
                Some("target_not_unique"),
                "B2 ({outer_mode} outer shadow) must raise target_not_unique: {clicked}; counts={counts}"
            );
            assert_eq!(
                counts["result"]["value"],
                json!({ "light": 0, "nested": 0 }),
                "B2 ({outer_mode} outer shadow) must dispatch zero clicks: {counts}"
            );
            assert_eq!(
                program
                    .call(
                        "locator.count",
                        &json!({ "locator": { "page_id": page, "selector": ".n-dup" } }),
                    )
                    .await["result"]["count"],
                json!(2),
                "B2 ({outer_mode} outer shadow) post_count must be 2"
            );
        };
        run_b2("open").await;
        run_b2("closed").await;
    });
}

/// Real-Chromium regression proof for R4 B3, B4 & N1 (`#3286`, ADR 0121):
/// 1. B3a: `World::Isolated` `evaluate_all`, `wait_for_function`, and
///    `scroll_collect` observe detached closed shadow roots appended inside
///    existing `open` and `closed` outer shadow roots (via `SHADOW_OBSERVER_JS`
///    in `page_functions::walker_installer`), resyncing before user callback
///    execution with zero extra `World::Main` calls after warming.
/// 2. B3b: Fresh-page lazy `attachShadow({ mode: 'open' })` (with a detached
///    closed duplicate appended inside it while `locator.click` waits on a
///    disabled light button, zero prior `page.evaluate` / `DOM.getDocument`)
///    flags `dom_mutated` via `onRoot`, triggers resync, dispatches zero
///    clicks, and raises `target_not_unique`.
/// 3. B4a: Mutating-in-check `locator.select_option` receiving `Waiting(Enabled)`
///    with `dom_mutated: true` runs `mutated_recheck`, discovers the detached
///    closed duplicate `<select>`, leaves the light `<select>` unchanged, and
///    raises `target_not_unique`.
/// 4. B4b: Pure XPath `locator.count("xpath=//body")` preserves the guard's
///    `dom_mutated` flag and invalidates `ClosedShadowCache` so a subsequent
///    CSS `locator.click` still discovers the detached closed duplicate,
///    dispatches zero clicks, and raises `target_not_unique`.
/// 5. N1: `locator.aria_snapshot` after a detached closed shadow append (with
///    zero `World::Main` calls after warming) observes `dom_mutated`, resyncs
///    closed roots, and discovers both duplicates (`target_not_unique`) and
///    newly appended closed targets.
#[test]
fn closed_shadow_isolated_walker_mutating_check_xpath_and_aria_regressions() {
    let gate = RecordingGate::new();
    let settings = serde_json::from_value::<Map<String, serde_json::Value>>(json!({
        "timeout": { "action": 1200, "wait": 1500 }
    }))
    .expect("settings map");
    with_handler_page(&gate, settings, async |program| {
        let page = program.page.clone();

        // 1. B3a: World::Isolated evaluate_all / wait_for_function / scroll_collect
        //    across open and closed outer shadow roots.
        let mut run_b3a = async |outer_mode: &str| {
            // 1a. evaluate_all(isolated)
            program.goto(CLEAN_UP_HOST, "/").await;
            let _ = program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": format!(
                            "() => {{
                                document.body.innerHTML = '<div id=\"b3-outer\"></div><div id=\"b3-ea-light\" class=\"b3-ea\">Light</div>';
                                const outer = document.getElementById('b3-outer').attachShadow({{ mode: '{outer_mode}' }});
                                setTimeout(() => {{
                                    const inner = document.createElement('div');
                                    const r = inner.attachShadow({{ mode: 'closed' }});
                                    const el = document.createElement('div');
                                    el.id = 'b3-ea-nested';
                                    el.className = 'b3-ea';
                                    el.textContent = 'Nested';
                                    r.appendChild(el);
                                    outer.appendChild(inner);
                                    document.documentElement.dataset.b3EaReady = '1';
                                }}, 120);
                            }}"
                        )
                    }),
                )
                .await;
            let warm_ea = program
                .call(
                    "locator.evaluate_all",
                    &json!({
                        "locator": { "page_id": page, "selector": ".b3-ea" },
                        "function": "(els) => els.map((e) => e.id)",
                        "world": "isolated"
                    }),
                )
                .await;
            assert_eq!(
                warm_ea["result"]["value"],
                json!(["b3-ea-light"]),
                "B3a ({outer_mode}) warm evaluate_all(isolated) failed: {warm_ea}"
            );
            wait_for_dataset_flag(program, "b3EaReady").await;
            let after_ea = program
                .call(
                    "locator.evaluate_all",
                    &json!({
                        "locator": { "page_id": page, "selector": ".b3-ea" },
                        "function": "(els) => { globalThis.__b3EaCalls = (globalThis.__b3EaCalls || 0) + 1; return { calls: globalThis.__b3EaCalls, ids: els.map((e) => e.id) }; }",
                        "world": "isolated"
                    }),
                )
                .await;
            assert_eq!(
                after_ea["result"]["value"],
                json!({ "calls": 1, "ids": ["b3-ea-nested", "b3-ea-light"] }),
                "B3a ({outer_mode}) evaluate_all(isolated) missed nested closed append or double-ran: {after_ea}"
            );

            // 1b. wait_for_function(isolated)
            program.goto(CLEAN_UP_HOST, "/").await;
            let _ = program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": format!(
                            "() => {{
                                document.body.innerHTML = '<div id=\"b3-outer\"></div><button id=\"b3-wf-light\" class=\"b3-wf\">Light</button>';
                                const outer = document.getElementById('b3-outer').attachShadow({{ mode: '{outer_mode}' }});
                                setTimeout(() => {{
                                    const inner = document.createElement('div');
                                    const r = inner.attachShadow({{ mode: 'closed' }});
                                    const el = document.createElement('button');
                                    el.id = 'b3-wf-nested';
                                    el.className = 'b3-wf';
                                    el.textContent = 'Nested';
                                    r.appendChild(el);
                                    outer.appendChild(inner);
                                    document.documentElement.dataset.b3WfReady = '1';
                                }}, 120);
                            }}"
                        )
                    }),
                )
                .await;
            let warm_wf = program
                .call(
                    "locator.wait_for_function",
                    &json!({
                        "locator": { "page_id": page, "selector": ".b3-wf" },
                        "function": "(el) => el.id",
                        "world": "isolated",
                        "timeout": 700
                    }),
                )
                .await;
            assert_eq!(
                warm_wf["result"]["value"],
                json!("b3-wf-light"),
                "B3a ({outer_mode}) warm wait_for_function(isolated) failed: {warm_wf}"
            );
            wait_for_dataset_flag(program, "b3WfReady").await;
            // `locator.wait_for_function` (`Matches::One`) treats 0 or >1 matches as
            // falsy (`missing: n`) and polls until timeout rather than invoking the
            // callback on a non-unique light element.
            let after_wf = program
                .call(
                    "locator.wait_for_function",
                    &json!({
                        "locator": { "page_id": page, "selector": ".b3-wf" },
                        "function": "(el) => el.id",
                        "world": "isolated",
                        "timeout": 350
                    }),
                )
                .await;
            assert_eq!(
                after_wf["error"]["data"]["code"].as_str(),
                Some("deadline_exceeded"),
                "B3a ({outer_mode}) wait_for_function(isolated) must not resolve light element when nested closed duplicate exists: {after_wf}"
            );
            let nested_wf = program
                .call(
                    "locator.wait_for_function",
                    &json!({
                        "locator": { "page_id": page, "selector": "#b3-wf-nested" },
                        "function": "(el) => el.id",
                        "world": "isolated",
                        "timeout": 700
                    }),
                )
                .await;
            assert_eq!(
                nested_wf["result"]["value"],
                json!("b3-wf-nested"),
                "B3a ({outer_mode}) wait_for_function(isolated) must resolve newly appended nested closed target: {nested_wf}"
            );

            // 1c. scroll_collect(isolated)
            program.goto(CLEAN_UP_HOST, "/").await;
            let _ = program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": format!(
                            "() => {{
                                document.body.innerHTML = '<div id=\"b3-outer\"></div><div id=\"b3-sc-light\" class=\"b3-sc\">Light</div>';
                                const outer = document.getElementById('b3-outer').attachShadow({{ mode: '{outer_mode}' }});
                                setTimeout(() => {{
                                    const inner = document.createElement('div');
                                    const r = inner.attachShadow({{ mode: 'closed' }});
                                    const el = document.createElement('div');
                                    el.id = 'b3-sc-nested';
                                    el.className = 'b3-sc';
                                    el.textContent = 'Nested';
                                    r.appendChild(el);
                                    outer.appendChild(inner);
                                    document.documentElement.dataset.b3ScReady = '1';
                                }}, 120);
                            }}"
                        )
                    }),
                )
                .await;
            let warm_sc = program
                .call(
                    "locator.scroll_collect",
                    &json!({
                        "locator": { "page_id": page, "selector": ".b3-sc" },
                        "function": "(el) => ({ key: el.id, value: el.id })",
                        "world": "isolated",
                        "step_wait": 40,
                        "idle_steps": 1,
                        "timeout": 1500
                    }),
                )
                .await;
            assert_eq!(
                warm_sc["result"]["rows"],
                json!(["b3-sc-light"]),
                "B3a ({outer_mode}) warm scroll_collect(isolated) failed: {warm_sc}"
            );
            wait_for_dataset_flag(program, "b3ScReady").await;
            let after_sc = program
                .call(
                    "locator.scroll_collect",
                    &json!({
                        "locator": { "page_id": page, "selector": ".b3-sc" },
                        "function": "(el) => ({ key: el.id, value: el.id })",
                        "world": "isolated",
                        "step_wait": 40,
                        "idle_steps": 1,
                        "timeout": 1500
                    }),
                )
                .await;
            assert_eq!(
                after_sc["result"]["rows"],
                json!(["b3-sc-nested", "b3-sc-light"]),
                "B3a ({outer_mode}) scroll_collect(isolated) missed nested closed append: {after_sc}"
            );
        };
        run_b3a("open").await;
        run_b3a("closed").await;

        // 2. B3b: fresh-page lazy `attachShadow({ mode: 'open' })` click (zero
        //    prior `page.evaluate` or `DOM.getDocument`).
        let init_id = program
            .request(
                "page.add_init_script",
                &json!({
                    "page_id": page,
                    "function": "() => {
                        window.addEventListener('DOMContentLoaded', () => {
                            document.body.innerHTML =
                                '<div id=\"lazy-open-host\"></div>' +
                                '<button id=\"lazy-light\" class=\"lazy-dup\" disabled style=\"position:fixed;left:80px;top:80px;width:140px;height:40px;\">Light</button>';
                            window.__lazyB3 = { light: 0, closed: 0 };
                            document.getElementById('lazy-light').addEventListener('click', () => {
                                window.__lazyB3.light += 1;
                            });
                            setTimeout(() => {
                                const openRoot = document.getElementById('lazy-open-host').attachShadow({ mode: 'open' });
                                const inner = document.createElement('div');
                                const closedRoot = inner.attachShadow({ mode: 'closed' });
                                const btn = document.createElement('button');
                                btn.className = 'lazy-dup';
                                btn.textContent = 'Lazy Closed';
                                btn.style.cssText = 'position:fixed;left:80px;top:140px;width:140px;height:40px;';
                                btn.addEventListener('click', () => { window.__lazyB3.closed += 1; });
                                closedRoot.appendChild(btn);
                                openRoot.appendChild(inner);
                                document.getElementById('lazy-light').disabled = false;
                            }, 80);
                        });
                    }"
                }),
            )
            .await;
        program.goto(CLEAN_UP_HOST, "/").await;
        let lazy_click = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": ".lazy-dup" } }),
            )
            .await;
        program.notify("$/cancel", &json!({ "id": init_id })).await;
        let _ = program.answer(init_id).await;
        let lazy_counts = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__lazyB3" }),
            )
            .await;
        assert_eq!(
            lazy_click["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "B3b fresh-page lazy attachShadow(open) click must raise target_not_unique: {lazy_click}; counts={lazy_counts}"
        );
        assert_eq!(
            lazy_counts["result"]["value"],
            json!({ "light": 0, "closed": 0 }),
            "B3b fresh-page lazy attachShadow(open) click must dispatch zero clicks: {lazy_counts}"
        );
        assert_eq!(
            program
                .call(
                    "locator.count",
                    &json!({ "locator": { "page_id": page, "selector": ".lazy-dup" } }),
                )
                .await["result"]["count"],
            json!(2),
            "B3b post-click count must be 2"
        );

        // 3. B4a: `select_option` receiving `Waiting(Enabled)` with `dom_mutated: true`
        //    must run `mutated_recheck` and raise `target_not_unique` without mutating light `<select>`.
        program.goto(CLEAN_UP_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML =
                            '<select id=\"b4-light-sel\" class=\"b4-dup-sel\" disabled><option value=\"a\">A</option><option value=\"b\">B</option></select>';
                        setTimeout(() => {
                            const host = document.createElement('div');
                            const root = host.attachShadow({ mode: 'closed' });
                            const sel = document.createElement('select');
                            sel.className = 'b4-dup-sel';
                            sel.innerHTML = '<option value=\"a\">A</option><option value=\"b\">B</option>';
                            root.appendChild(sel);
                            document.body.appendChild(host);
                        }, 120);
                        setTimeout(() => {
                            document.getElementById('b4-light-sel').disabled = false;
                        }, 650);
                    }"
                }),
            )
            .await;
        assert_eq!(
            program
                .call(
                    "locator.count",
                    &json!({ "locator": { "page_id": page, "selector": ".b4-dup-sel" } }),
                )
                .await["result"]["count"],
            json!(1)
        );
        let selected = program
            .call(
                "locator.select_option",
                &json!({
                    "locator": { "page_id": page, "selector": ".b4-dup-sel" },
                    "values": [{ "value": "b" }]
                }),
            )
            .await;
        assert_eq!(
            selected["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "B4a select_option Waiting(Enabled) must raise target_not_unique: {selected}"
        );
        let light_sel_val = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => document.getElementById('b4-light-sel').value" }),
            )
            .await;
        assert_eq!(
            light_sel_val["result"]["value"],
            json!("a"),
            "B4a select_option must not mutate the light <select>: {light_sel_val}"
        );
        assert_eq!(
            program
                .call(
                    "locator.count",
                    &json!({ "locator": { "page_id": page, "selector": ".b4-dup-sel" } }),
                )
                .await["result"]["count"],
            json!(2)
        );

        // 4. B4b: pure XPath `locator.count("xpath=//body")` before click must
        //    preserve `dom_mutated` and invalidate `ClosedShadowCache` so the
        //    subsequent CSS click still discovers the detached closed duplicate.
        program.goto(CLEAN_UP_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML =
                            '<button id=\"b4-xp-light\" class=\"b4-xp-dup\" style=\"position:fixed;left:80px;top:80px;width:140px;height:40px;\">Light</button>';
                        window.__b4Xp = { light: 0, closed: 0 };
                        document.getElementById('b4-xp-light').addEventListener('click', () => {
                            window.__b4Xp.light += 1;
                        });
                        setTimeout(() => {
                            const host = document.createElement('div');
                            const root = host.attachShadow({ mode: 'closed' });
                            const btn = document.createElement('button');
                            btn.className = 'b4-xp-dup';
                            btn.textContent = 'Closed';
                            btn.style.cssText = 'position:fixed;left:80px;top:140px;width:140px;height:40px;';
                            btn.addEventListener('click', () => { window.__b4Xp.closed += 1; });
                            root.appendChild(btn);
                            document.body.appendChild(host);
                            document.documentElement.dataset.b4bReady = '1';
                        }, 120);
                    }"
                }),
            )
            .await;
        assert_eq!(
            program
                .call(
                    "locator.count",
                    &json!({ "locator": { "page_id": page, "selector": ".b4-xp-dup" } }),
                )
                .await["result"]["count"],
            json!(1)
        );
        wait_for_dataset_flag(program, "b4bReady").await;
        let xpath_body = program
            .call(
                "locator.count",
                &json!({ "locator": { "page_id": page, "selector": "xpath=//body" } }),
            )
            .await;
        assert_eq!(
            xpath_body["result"]["count"],
            json!(1),
            "B4b pure XPath count(\"xpath=//body\") failed: {xpath_body}"
        );
        let after_xpath_click = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": ".b4-xp-dup" } }),
            )
            .await;
        let xp_counts = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__b4Xp" }),
            )
            .await;
        assert_eq!(
            after_xpath_click["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "B4b click after pure XPath count must raise target_not_unique: {after_xpath_click}; counts={xp_counts}"
        );
        assert_eq!(
            xp_counts["result"]["value"],
            json!({ "light": 0, "closed": 0 }),
            "B4b click after pure XPath count must dispatch zero clicks: {xp_counts}"
        );
        assert_eq!(
            program
                .call(
                    "locator.count",
                    &json!({ "locator": { "page_id": page, "selector": ".b4-xp-dup" } }),
                )
                .await["result"]["count"],
            json!(2)
        );

        // 5. N1: `locator.aria_snapshot` after a detached closed append (with
        //    zero `World::Main` calls after warming) observes `dom_mutated`,
        //    resyncs closed roots, and raises `target_not_unique` / finds closed targets.
        program.goto(CLEAN_UP_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<button id=\"n1-aria-light\" class=\"n1-aria-dup\">Aria Light</button>';
                        setTimeout(() => {
                            const host = document.createElement('div');
                            const root = host.attachShadow({ mode: 'closed' });
                            const btn = document.createElement('button');
                            btn.id = 'n1-aria-closed';
                            btn.className = 'n1-aria-dup';
                            btn.textContent = 'Aria Closed';
                            root.appendChild(btn);
                            document.body.appendChild(host);
                            document.documentElement.dataset.n1Ready = '1';
                        }, 120);
                    }"
                }),
            )
            .await;
        // Warm GUARD_BUNDLE (which installs the guard world's shadow MutationObserver)
        // and ClosedShadowCache before the timer appends the detached closed duplicate.
        assert_eq!(
            program
                .call(
                    "locator.count",
                    &json!({ "locator": { "page_id": page, "selector": ".n1-aria-dup" } }),
                )
                .await["result"]["count"],
            json!(1),
            "N1 warm locator.count failed"
        );
        let warm_aria = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": ".n1-aria-dup" } }),
            )
            .await;
        assert!(
            warm_aria["result"]["snapshot"]
                .as_str()
                .is_some_and(|s| s.contains("Aria Light")),
            "N1 warm locator.aria_snapshot failed: {warm_aria}"
        );
        wait_for_dataset_flag(program, "n1Ready").await;
        let dup_aria = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": ".n1-aria-dup" } }),
            )
            .await;
        assert_eq!(
            dup_aria["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "N1 locator.aria_snapshot after detached closed append must raise target_not_unique: {dup_aria}"
        );
        let closed_aria = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": "#n1-aria-closed" } }),
            )
            .await;
        assert!(
            closed_aria["result"]["snapshot"]
                .as_str()
                .is_some_and(|s| s.contains("Aria Closed")),
            "N1 locator.aria_snapshot must capture newly synced closed target: {closed_aria}"
        );
    });
}

/// Real-Chromium R6 Blocker 3 & Blocker 5 (Note P4) regression proof:
/// 1. `locator.aria_snapshot` installs the per-world singleton `SHADOW_OBSERVER_JS`
///    WITHOUT prior `GUARD_BUNDLE` warmup on the main frame (detecting a detached
///    closed append and handing off pending mutations cleanly to `locator.click`),
///    inside a fresh child iframe across light/open/closed outer containers, and
///    after a fresh-page lazy `attachShadow({ mode: 'open' })`.
/// 2. Invalid CSS calls (`wait_for`, `click`, `aria_snapshot`, `evaluate`) and a
///    missing pure-XPath `click` between a detached closed append and the next CSS
///    `locator.click` never swallow `dom_mutated` or leave `ClosedShadowCache` stale.
///
/// Covers: story:5-17
#[test]
fn closed_shadow_r6_aria_snapshot_without_guard_bundle_and_p4_invalidation() {
    let gate = RecordingGate::new();
    let settings = serde_json::from_value::<Map<String, serde_json::Value>>(json!({
        "timeout": { "action": 700, "wait": 700 }
    }))
    .expect("settings map");
    with_handler_page(&gate, settings, async |program| {
        let page = program.page.clone();
        let page_id = PageId(page.clone());

        // 1a. Blocker 3 (main frame, fresh page, ZERO prior GUARD_BUNDLE calls):
        //     `locator.aria_snapshot` installs the singleton shadow observer,
        //     detects a detached closed append, raises `target_not_unique`, and
        //     `locator.click` adopts the same singleton with zero clicks dispatched.
        program.goto(CLEAN_UP_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML =
                            '<button id=\"r6-aria-light\" class=\"r6-aria-dup\">Light Fresh</button>';
                        window.__r6AriaClicks = { light: 0, closed: 0 };
                        document.getElementById('r6-aria-light').addEventListener('click', () => {
                            window.__r6AriaClicks.light += 1;
                        });
                        setTimeout(() => {
                            const host = document.createElement('div');
                            const root = host.attachShadow({ mode: 'closed' });
                            const btn = document.createElement('button');
                            btn.id = 'r6-aria-closed';
                            btn.className = 'r6-aria-dup';
                            btn.textContent = 'Closed Fresh';
                            btn.addEventListener('click', () => { window.__r6AriaClicks.closed += 1; });
                            root.appendChild(btn);
                            document.body.appendChild(host);
                            document.documentElement.dataset.r6AriaMain = '1';
                        }, 120);
                    }"
                }),
            )
            .await;
        let first_snap = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": ".r6-aria-dup" } }),
            )
            .await;
        assert!(
            first_snap["result"]["snapshot"]
                .as_str()
                .is_some_and(|s| s.contains("Light Fresh")),
            "fresh-page locator.aria_snapshot failed: {first_snap}"
        );
        wait_for_dataset_flag(program, "r6AriaMain").await;
        let dup_snap = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": ".r6-aria-dup" } }),
            )
            .await;
        assert_eq!(
            dup_snap["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "fresh-page aria_snapshot without GUARD_BUNDLE must raise target_not_unique: {dup_snap}"
        );
        let follow_click = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": ".r6-aria-dup" } }),
            )
            .await;
        let click_counts = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__r6AriaClicks" }),
            )
            .await;
        assert_eq!(
            follow_click["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "follow-up click must raise target_not_unique: {follow_click}"
        );
        assert_eq!(
            click_counts["result"]["value"],
            json!({ "light": 0, "closed": 0 })
        );

        // 1a-handoff: fresh page -> `locator.aria_snapshot` installs singleton `obs`
        // (zero `GUARD_BUNDLE`), timer appends detached closed duplicate (`d = 1`),
        // then `locator.click` installs `GUARD_BUNDLE` for the first time and MUST
        // adopt the same singleton without losing pending `d = 1`!
        program.goto(CLEAN_UP_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML =
                            '<button id=\"r6-ho-light\" class=\"r6-ho-dup\" style=\"position:fixed;left:40px;top:40px;width:120px;height:36px;\">Handoff Light</button>';
                        window.__r6HoClicks = { light: 0, closed: 0 };
                        document.getElementById('r6-ho-light').addEventListener('click', () => {
                            window.__r6HoClicks.light += 1;
                        });
                        setTimeout(() => {
                            const host = document.createElement('div');
                            const root = host.attachShadow({ mode: 'closed' });
                            const btn = document.createElement('button');
                            btn.className = 'r6-ho-dup';
                            btn.textContent = 'Handoff Closed';
                            btn.addEventListener('click', () => { window.__r6HoClicks.closed += 1; });
                            root.appendChild(btn);
                            document.body.appendChild(host);
                            document.documentElement.dataset.r6AriaHandoff = '1';
                        }, 120);
                    }"
                }),
            )
            .await;
        let ho_snap = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": ".r6-ho-dup" } }),
            )
            .await;
        assert!(
            ho_snap["result"]["snapshot"]
                .as_str()
                .is_some_and(|s| s.contains("Handoff Light")),
            "handoff fresh aria_snapshot failed: {ho_snap}"
        );
        wait_for_dataset_flag(program, "r6AriaHandoff").await;
        let ho_click = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": ".r6-ho-dup" } }),
            )
            .await;
        let ho_counts = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__r6HoClicks" }),
            )
            .await;
        assert_eq!(
            ho_click["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "GUARD_BUNDLE must adopt aria_snapshot singleton without losing pending d=1: {ho_click}"
        );
        assert_eq!(
            ho_counts["result"]["value"],
            json!({ "light": 0, "closed": 0 }),
            "singleton handoff click must dispatch zero clicks: {ho_counts}"
        );

        // 1b. Blocker 3 (child iframe, fresh page, ZERO prior GUARD_BUNDLE in iframe)
        //     across light body, open outer shadow, and closed outer shadow containers.
        let mut check_iframe_aria_container = async |container_kind: &str, flag: &str| {
            program.goto(CLEAN_UP_HOST, "/").await;
            let setup_js = format!(
                "() => {{
                    document.body.innerHTML = '<iframe id=\"same\" style=\"width:300px;height:200px;\"></iframe>';
                    const f = document.getElementById('same');
                    const doc = f.contentDocument;
                    doc.open();
                    doc.write('<!doctype html><body><button id=\"f-light\" class=\"r6-f-dup\">Frame Light</button><div id=\"outer\"></div></body>');
                    doc.close();
                    let targetContainer = doc.body;
                    if ('{container_kind}' === 'open') {{
                        targetContainer = doc.getElementById('outer').attachShadow({{ mode: 'open' }});
                    }} else if ('{container_kind}' === 'closed') {{
                        targetContainer = doc.getElementById('outer').attachShadow({{ mode: 'closed' }});
                    }}
                    setTimeout(() => {{
                        const host = doc.createElement('div');
                        const root = host.attachShadow({{ mode: 'closed' }});
                        const btn = doc.createElement('button');
                        btn.id = 'r6-aria-closed-child';
                        btn.className = 'r6-f-dup';
                        btn.textContent = 'Aria Closed Child';
                        root.appendChild(btn);
                        targetContainer.appendChild(host);
                        document.documentElement.dataset.{flag} = '1';
                    }}, 120);
                }}"
            );
            let _ = program
                .on_page("page.evaluate", json!({ "function": setup_js }))
                .await;
            let same_frame = FrameLocator::new(page_id.clone(), Some("#same"));
            let warm_snap = program
                .call(
                    "locator.aria_snapshot",
                    &json!({ "locator": same_frame.locator(".r6-f-dup") }),
                )
                .await;
            assert!(
                warm_snap["result"]["snapshot"]
                    .as_str()
                    .is_some_and(|s| s.contains("Frame Light")),
                "fresh child iframe ({container_kind}) warm aria_snapshot failed: {warm_snap}"
            );
            wait_for_dataset_flag(program, flag).await;
            let dup_child = program
                .call(
                    "locator.aria_snapshot",
                    &json!({ "locator": same_frame.locator(".r6-f-dup") }),
                )
                .await;
            assert_eq!(
                dup_child["error"]["data"]["code"].as_str(),
                Some("target_not_unique"),
                "child iframe ({container_kind}) fresh aria_snapshot must raise target_not_unique: {dup_child}"
            );
            let closed_child = program
                .call(
                    "locator.aria_snapshot",
                    &json!({ "locator": same_frame.locator("#r6-aria-closed-child") }),
                )
                .await;
            assert!(
                closed_child["result"]["snapshot"]
                    .as_str()
                    .is_some_and(|s| s.contains("Aria Closed Child")),
                "child iframe ({container_kind}) direct closed aria_snapshot failed: {closed_child}"
            );
        };
        check_iframe_aria_container("body", "r6IframeBody").await;
        check_iframe_aria_container("open", "r6IframeOpen").await;
        check_iframe_aria_container("closed", "r6IframeClosed").await;

        // 1c. Blocker 3 (fresh-page lazy `attachShadow({ mode: 'open' })` + `aria_snapshot`,
        //     ZERO prior `GUARD_BUNDLE`).
        program.goto(CLEAN_UP_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML =
                            '<div id=\"lazy-outer\"></div><button class=\"r6-lazy-dup\">Lazy Light</button>';
                        setTimeout(() => {
                            const outerRoot = document.getElementById('lazy-outer').attachShadow({ mode: 'open' });
                            const innerHost = document.createElement('div');
                            const closedRoot = innerHost.attachShadow({ mode: 'closed' });
                            const btn = document.createElement('button');
                            btn.className = 'r6-lazy-dup';
                            btn.textContent = 'Lazy Closed';
                            closedRoot.appendChild(btn);
                            outerRoot.appendChild(innerHost);
                            document.documentElement.dataset.r6LazyOpen = '1';
                        }, 120);
                    }"
                }),
            )
            .await;
        let warm_lazy = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": ".r6-lazy-dup" } }),
            )
            .await;
        assert!(
            warm_lazy["result"]["snapshot"]
                .as_str()
                .is_some_and(|s| s.contains("Lazy Light")),
            "lazy open shadow warm aria_snapshot failed: {warm_lazy}"
        );
        wait_for_dataset_flag(program, "r6LazyOpen").await;
        let dup_lazy = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": ".r6-lazy-dup" } }),
            )
            .await;
        assert_eq!(
            dup_lazy["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "fresh-page lazy open shadow aria_snapshot must raise target_not_unique: {dup_lazy}"
        );

        // 1d. R6-B2: `locator.aria_snapshot` Poll 1 sees 2 light matches (`Ambiguous`),
        //     leaving `do_sync == false` on Poll 2+. A timer then removes one light
        //     match via attribute mutation (`className`, so `d === 0`) and attaches
        //     a closed shadow match (`DOM.shadowRootPushed` -> `main_closed_roots_dirty()`).
        //     Poll 2+ must sync closed roots and expire with `target_not_unique`.
        program.goto(CLEAN_UP_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML =
                            '<button id=\"b1\" class=\"b2-dup\">Light 1</button><button id=\"b2\" class=\"b2-dup\">Light 2</button><div id=\"b2-host\"></div>';
                        setTimeout(() => {
                            document.getElementById('b2').className = 'other';
                            const root = document.getElementById('b2-host').attachShadow({ mode: 'closed' });
                            root.innerHTML = '<button class=\"b2-dup\">Closed 2</button>';
                        }, 180);
                    }"
                }),
            )
            .await;
        let poll2_ambiguous = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": { "page_id": page, "selector": ".b2-dup" } }),
            )
            .await;
        assert_eq!(
            poll2_ambiguous["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "Poll 2+ after Ambiguous with main_closed_roots_dirty() must raise target_not_unique: {poll2_ambiguous}"
        );
        assert_eq!(
            program
                .call(
                    "locator.count",
                    &json!({ "locator": { "page_id": page, "selector": ".b2-dup" } }),
                )
                .await["result"]["count"],
            json!(2)
        );

        // 2. Blocker 5 (Note P4): invalid CSS calls AND missing pure XPath between
        //    detached closed append and subsequent CSS click must never lose `dom_mutated`.
        let mut check_p4_interloper = async |flag: &str, kind: &str| {
            program.goto(CLEAN_UP_HOST, "/").await;
            let setup = format!(
                "() => {{
                    document.body.innerHTML =
                        '<button id=\"p4-light\" class=\"p4-dup\" style=\"position:fixed;left:40px;top:40px;width:120px;height:36px;\">P4 Light</button>';
                    window.__p4Clicks = {{ light: 0, closed: 0 }};
                    document.getElementById('p4-light').addEventListener('click', () => {{
                        window.__p4Clicks.light += 1;
                    }});
                    setTimeout(() => {{
                        const host = document.createElement('div');
                        const root = host.attachShadow({{ mode: 'closed' }});
                        const btn = document.createElement('button');
                        btn.className = 'p4-dup';
                        btn.textContent = 'P4 Closed';
                        btn.style.cssText = 'position:fixed;left:40px;top:100px;width:120px;height:36px;';
                        btn.addEventListener('click', () => {{ window.__p4Clicks.closed += 1; }});
                        root.appendChild(btn);
                        document.body.appendChild(host);
                        document.documentElement.dataset.{flag} = '1';
                    }}, 100);
                }}"
            );
            let _ = program
                .on_page("page.evaluate", json!({ "function": setup }))
                .await;
            assert_eq!(
                program
                    .call(
                        "locator.count",
                        &json!({ "locator": { "page_id": page, "selector": ".p4-dup" } }),
                    )
                    .await["result"]["count"],
                json!(1)
            );
            wait_for_dataset_flag(program, flag).await;

            match kind {
                "wait_for_invalid" => {
                    let r = program
                        .call(
                            "locator.wait_for",
                            &json!({
                                "locator": { "page_id": page, "selector": ":not(" },
                                "state": "visible"
                            }),
                        )
                        .await;
                    assert_eq!(r["error"]["data"]["code"].as_str(), Some("invalid_params"));
                }
                "click_invalid" => {
                    let r = program
                        .call(
                            "locator.click",
                            &json!({ "locator": { "page_id": page, "selector": ":not(" } }),
                        )
                        .await;
                    assert_eq!(r["error"]["data"]["code"].as_str(), Some("invalid_params"));
                }
                "aria_invalid" => {
                    let r = program
                        .call(
                            "locator.aria_snapshot",
                            &json!({ "locator": { "page_id": page, "selector": ":not(" } }),
                        )
                        .await;
                    assert_eq!(r["error"]["data"]["code"].as_str(), Some("invalid_params"));
                }
                "evaluate_invalid" => {
                    let r = program
                        .call(
                            "locator.evaluate",
                            &json!({
                                "locator": { "page_id": page, "selector": ":not(" },
                                "function": "(e) => e.id"
                            }),
                        )
                        .await;
                    assert_eq!(r["error"]["data"]["code"].as_str(), Some("invalid_params"));
                }
                "xpath_missing" => {
                    let r = program
                        .call(
                            "locator.click",
                            &json!({ "locator": { "page_id": page, "selector": "xpath=//no-such-node" } }),
                        )
                        .await;
                    assert_eq!(
                        r["error"]["data"]["code"].as_str(),
                        Some("deadline_exceeded")
                    );
                }
                _ => unreachable!(),
            }

            let clicked = program
                .call(
                    "locator.click",
                    &json!({ "locator": { "page_id": page, "selector": ".p4-dup" } }),
                )
                .await;
            let counts = program
                .on_page(
                    "page.evaluate",
                    json!({ "function": "() => window.__p4Clicks" }),
                )
                .await;
            assert_eq!(
                clicked["error"]["data"]["code"].as_str(),
                Some("target_not_unique"),
                "P4 ({kind}) click must raise target_not_unique: {clicked}; counts={counts}"
            );
            assert_eq!(
                counts["result"]["value"],
                json!({ "light": 0, "closed": 0 }),
                "P4 ({kind}) must dispatch zero clicks: {counts}"
            );
            assert_eq!(
                program
                    .call(
                        "locator.count",
                        &json!({ "locator": { "page_id": page, "selector": ".p4-dup" } }),
                    )
                    .await["result"]["count"],
                json!(2)
            );
        };
        check_p4_interloper("p4Wait", "wait_for_invalid").await;
        check_p4_interloper("p4Click", "click_invalid").await;
        check_p4_interloper("p4Aria", "aria_invalid").await;
        check_p4_interloper("p4Eval", "evaluate_invalid").await;
        check_p4_interloper("p4Xpath", "xpath_missing").await;
    });
}

/// Real-Chromium R6 Blocker 4 regression proof: ALL 7 `mutates_in_check` actions
/// (`select_option`, `set_input_files`, `select_text`, `focus`, `blur`,
/// `scroll_into_view_if_needed`, and `scroll_collect` / `Action::Scroll`) must
/// bail BEFORE mutating an immediately-ready light-DOM element when a detached
/// closed duplicate was appended (`d === 1`), when a lazy `attachShadow({ mode: 'open' })`
/// triggers `onRoot` inside `check.js`, or when a disabled element enables mid-slice
/// after a closed duplicate appends; plus same-origin child-iframe parity.
///
/// Covers: story:5-17
#[test]
fn closed_shadow_r6_mutates_in_check_pre_mutation_bail() {
    let gate = RecordingGate::new();
    let settings = serde_json::from_value::<Map<String, serde_json::Value>>(json!({
        "timeout": { "action": 800 }
    }))
    .expect("settings map");
    with_handler_page(&gate, settings, async |program| {
        let page = program.page.clone();
        let page_id = PageId(page.clone());

        // 1a. `select_option` — Case A (`d === 1`, immediately ready light <select>)
        program.goto(CLEAN_UP_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML =
                            '<select id=\"sel-light\" class=\"r6-sel\"><option value=\"a\" selected>A</option><option value=\"b\">B</option></select>';
                        window.__selChanges = 0;
                        document.getElementById('sel-light').addEventListener('change', () => { window.__selChanges += 1; });
                        setTimeout(() => {
                            const host = document.createElement('div');
                            const root = host.attachShadow({ mode: 'closed' });
                            root.innerHTML = '<select class=\"r6-sel\"><option value=\"a\" selected>A</option><option value=\"b\">B</option></select>';
                            document.body.appendChild(host);
                            document.documentElement.dataset.r6SelA = '1';
                        }, 100);
                    }"
                }),
            )
            .await;
        assert_eq!(
            program
                .call(
                    "locator.count",
                    &json!({ "locator": { "page_id": page, "selector": ".r6-sel" } }),
                )
                .await["result"]["count"],
            json!(1)
        );
        wait_for_dataset_flag(program, "r6SelA").await;
        let sel_a = program
            .call(
                "locator.select_option",
                &json!({
                    "locator": { "page_id": page, "selector": ".r6-sel" },
                    "values": [{ "value": "b" }]
                }),
            )
            .await;
        let ready_sel_state = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => ({ val: document.getElementById('sel-light').value, changes: window.__selChanges })" }),
            )
            .await;
        assert_eq!(
            sel_a["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "{sel_a}"
        );
        assert_eq!(
            ready_sel_state["result"]["value"],
            json!({ "val": "a", "changes": 0 })
        );

        // 1b. `select_option` — Case B (lazy `attachShadow({ mode: 'open' })` -> `onRoot` bail in check.js)
        program.goto(CLEAN_UP_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML =
                            '<div id=\"sel-lazy-outer\"></div><select id=\"sel-light-b\" class=\"r6-sel-b\"><option value=\"a\" selected>A</option><option value=\"b\">B</option></select>';
                        window.__selChangesB = 0;
                        document.getElementById('sel-light-b').addEventListener('change', () => { window.__selChangesB += 1; });
                        setTimeout(() => {
                            const openRoot = document.getElementById('sel-lazy-outer').attachShadow({ mode: 'open' });
                            const inner = document.createElement('div');
                            const closedRoot = inner.attachShadow({ mode: 'closed' });
                            closedRoot.innerHTML = '<select class=\"r6-sel-b\"><option value=\"a\" selected>A</option><option value=\"b\">B</option></select>';
                            openRoot.appendChild(inner);
                            document.documentElement.dataset.r6SelB = '1';
                        }, 100);
                    }"
                }),
            )
            .await;
        assert_eq!(
            program
                .call(
                    "locator.count",
                    &json!({ "locator": { "page_id": page, "selector": ".r6-sel-b" } }),
                )
                .await["result"]["count"],
            json!(1)
        );
        wait_for_dataset_flag(program, "r6SelB").await;
        let sel_b = program
            .call(
                "locator.select_option",
                &json!({
                    "locator": { "page_id": page, "selector": ".r6-sel-b" },
                    "values": [{ "value": "b" }]
                }),
            )
            .await;
        let lazy_sel_state = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => ({ val: document.getElementById('sel-light-b').value, changes: window.__selChangesB })" }),
            )
            .await;
        assert_eq!(
            sel_b["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "{sel_b}"
        );
        assert_eq!(
            lazy_sel_state["result"]["value"],
            json!({ "val": "a", "changes": 0 })
        );

        // 1c. `select_option` — Case C (mid-slice enable: disabled -> append at 100ms + enable at 150ms)
        program.goto(CLEAN_UP_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML =
                            '<select id=\"sel-light-c\" class=\"r6-sel-c\" disabled><option value=\"a\" selected>A</option><option value=\"b\">B</option></select>';
                        window.__selChangesC = 0;
                        document.getElementById('sel-light-c').addEventListener('change', () => { window.__selChangesC += 1; });
                    }"
                }),
            )
            .await;
        assert_eq!(
            program
                .call(
                    "locator.count",
                    &json!({ "locator": { "page_id": page, "selector": ".r6-sel-c" } }),
                )
                .await["result"]["count"],
            json!(1)
        );
        // Arm the timers inside isolated world so ClosedShadowCache stays warm (no invalidation!).
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "world": "isolated",
                    "function": "() => {
                        setTimeout(() => {
                            const host = document.createElement('div');
                            const root = host.attachShadow({ mode: 'closed' });
                            root.innerHTML = '<select class=\"r6-sel-c\"><option value=\"a\" selected>A</option><option value=\"b\">B</option></select>';
                            document.body.appendChild(host);
                        }, 100);
                        setTimeout(() => {
                            document.getElementById('sel-light-c').disabled = false;
                        }, 150);
                    }"
                }),
            )
            .await;
        let sel_c = program
            .call(
                "locator.select_option",
                &json!({
                    "locator": { "page_id": page, "selector": ".r6-sel-c" },
                    "values": [{ "value": "b" }]
                }),
            )
            .await;
        let mid_slice_sel_state = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => ({ val: document.getElementById('sel-light-c').value, changes: window.__selChangesC })" }),
            )
            .await;
        assert_eq!(
            sel_c["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "{sel_c}"
        );
        assert_eq!(
            mid_slice_sel_state["result"]["value"],
            json!({ "val": "a", "changes": 0 })
        );

        // 2. `set_input_files` (immediately ready `<input type="file">`)
        program.goto(CLEAN_UP_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<input id=\"file-light\" class=\"r6-file\" type=\"file\">';
                        window.__fileChanges = 0;
                        document.getElementById('file-light').addEventListener('change', () => { window.__fileChanges += 1; });
                        setTimeout(() => {
                            const host = document.createElement('div');
                            const root = host.attachShadow({ mode: 'closed' });
                            root.innerHTML = '<input class=\"r6-file\" type=\"file\">';
                            document.body.appendChild(host);
                            document.documentElement.dataset.r6File = '1';
                        }, 100);
                    }"
                }),
            )
            .await;
        assert_eq!(
            program
                .call(
                    "locator.count",
                    &json!({ "locator": { "page_id": page, "selector": ".r6-file" } }),
                )
                .await["result"]["count"],
            json!(1)
        );
        wait_for_dataset_flag(program, "r6File").await;
        let file_res = program
            .call(
                "locator.set_input_files",
                &json!({
                    "locator": { "page_id": page, "selector": ".r6-file" },
                    "files": [{ "name": "a.txt", "mime_type": "text/plain", "content_base64": "aGk=" }]
                }),
            )
            .await;
        let file_state = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => ({ len: document.getElementById('file-light').files.length, changes: window.__fileChanges })" }),
            )
            .await;
        assert_eq!(
            file_res["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "{file_res}"
        );
        assert_eq!(
            file_state["result"]["value"],
            json!({ "len": 0, "changes": 0 })
        );

        // 3. `select_text` (immediately ready `<input type="text">`)
        program.goto(CLEAN_UP_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<input id=\"txt-light\" class=\"r6-txt\" type=\"text\" value=\"hello world\">';
                        setTimeout(() => {
                            const host = document.createElement('div');
                            const root = host.attachShadow({ mode: 'closed' });
                            root.innerHTML = '<input class=\"r6-txt\" type=\"text\" value=\"closed world\">';
                            document.body.appendChild(host);
                            document.documentElement.dataset.r6Txt = '1';
                        }, 100);
                    }"
                }),
            )
            .await;
        assert_eq!(
            program
                .call(
                    "locator.count",
                    &json!({ "locator": { "page_id": page, "selector": ".r6-txt" } }),
                )
                .await["result"]["count"],
            json!(1)
        );
        wait_for_dataset_flag(program, "r6Txt").await;
        let txt_res = program
            .call(
                "locator.select_text",
                &json!({ "locator": { "page_id": page, "selector": ".r6-txt" } }),
            )
            .await;
        let txt_state = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        const el = document.getElementById('txt-light');
                        return { active: document.activeElement?.id ?? '', selected: el.selectionStart !== el.selectionEnd };
                    }"
                }),
            )
            .await;
        assert_eq!(
            txt_res["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "{txt_res}"
        );
        assert_eq!(
            txt_state["result"]["value"],
            json!({ "active": "", "selected": false })
        );

        // 4. `focus` (immediately ready button)
        program.goto(CLEAN_UP_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<button id=\"foc-light\" class=\"r6-foc\">Light</button>';
                        window.__focCount = 0;
                        document.getElementById('foc-light').addEventListener('focus', () => { window.__focCount += 1; });
                        setTimeout(() => {
                            const host = document.createElement('div');
                            const root = host.attachShadow({ mode: 'closed' });
                            root.innerHTML = '<button class=\"r6-foc\">Closed</button>';
                            document.body.appendChild(host);
                            document.documentElement.dataset.r6Foc = '1';
                        }, 100);
                    }"
                }),
            )
            .await;
        assert_eq!(
            program
                .call(
                    "locator.count",
                    &json!({ "locator": { "page_id": page, "selector": ".r6-foc" } }),
                )
                .await["result"]["count"],
            json!(1)
        );
        wait_for_dataset_flag(program, "r6Foc").await;
        let foc_res = program
            .call(
                "locator.focus",
                &json!({ "locator": { "page_id": page, "selector": ".r6-foc" } }),
            )
            .await;
        let foc_count = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__focCount" }),
            )
            .await;
        assert_eq!(
            foc_res["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "{foc_res}"
        );
        assert_eq!(foc_count["result"]["value"], json!(0));

        // 5. `blur` (already-focused light element)
        program.goto(CLEAN_UP_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<button id=\"blur-light\" class=\"r6-blur\">Light</button>';
                        window.__blurCount = 0;
                        const btn = document.getElementById('blur-light');
                        btn.focus();
                        btn.addEventListener('blur', () => { window.__blurCount += 1; });
                        setTimeout(() => {
                            const host = document.createElement('div');
                            const root = host.attachShadow({ mode: 'closed' });
                            root.innerHTML = '<button class=\"r6-blur\">Closed</button>';
                            document.body.appendChild(host);
                            document.documentElement.dataset.r6Blur = '1';
                        }, 100);
                    }"
                }),
            )
            .await;
        assert_eq!(
            program
                .call(
                    "locator.count",
                    &json!({ "locator": { "page_id": page, "selector": ".r6-blur" } }),
                )
                .await["result"]["count"],
            json!(1)
        );
        wait_for_dataset_flag(program, "r6Blur").await;
        let blur_res = program
            .call(
                "locator.blur",
                &json!({ "locator": { "page_id": page, "selector": ".r6-blur" } }),
            )
            .await;
        let blur_count = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__blurCount" }),
            )
            .await;
        assert_eq!(
            blur_res["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "{blur_res}"
        );
        assert_eq!(blur_count["result"]["value"], json!(0));

        // 6. `scroll_into_view_if_needed` (offscreen ready element, `window.scrollY` stays 0)
        program.goto(CLEAN_UP_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML =
                            '<div style=\"height:2400px;\"></div><button id=\"siv-light\" class=\"r6-siv\">Far Light</button>';
                        window.scrollTo(0, 0);
                        setTimeout(() => {
                            const host = document.createElement('div');
                            const root = host.attachShadow({ mode: 'closed' });
                            root.innerHTML = '<button class=\"r6-siv\">Far Closed</button>';
                            document.body.appendChild(host);
                            document.documentElement.dataset.r6Siv = '1';
                        }, 100);
                    }"
                }),
            )
            .await;
        assert_eq!(
            program
                .call(
                    "locator.count",
                    &json!({ "locator": { "page_id": page, "selector": ".r6-siv" } }),
                )
                .await["result"]["count"],
            json!(1)
        );
        wait_for_dataset_flag(program, "r6Siv").await;
        let siv_res = program
            .call(
                "locator.scroll_into_view_if_needed",
                &json!({ "locator": { "page_id": page, "selector": ".r6-siv" } }),
            )
            .await;
        let scroll_y = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.scrollY" }),
            )
            .await;
        assert_eq!(
            siv_res["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "{siv_res}"
        );
        assert_eq!(scroll_y["result"]["value"], json!(0));

        // 7. `scroll_collect` (`Action::Scroll`): discovers detached closed row appended before scroll step
        program.goto(CLEAN_UP_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML =
                            '<div id=\"row-light\" class=\"r6-row\" style=\"height:40px;\">Light Row</div>';
                        setTimeout(() => {
                            const host = document.createElement('div');
                            const root = host.attachShadow({ mode: 'closed' });
                            root.innerHTML = '<div id=\"row-closed\" class=\"r6-row\" style=\"height:40px;\">Closed Row</div>';
                            document.body.appendChild(host);
                            document.documentElement.dataset.r6Row = '1';
                        }, 100);
                    }"
                }),
            )
            .await;
        assert_eq!(
            program
                .call(
                    "locator.count",
                    &json!({ "locator": { "page_id": page, "selector": ".r6-row" } }),
                )
                .await["result"]["count"],
            json!(1)
        );
        wait_for_dataset_flag(program, "r6Row").await;
        let collected = program
            .call(
                "locator.scroll_collect",
                &json!({
                    "locator": { "page_id": page, "selector": ".r6-row" },
                    "function": "(el) => ({ key: el.id, value: el.textContent.trim() })",
                    "world": "isolated",
                    "step_wait": 50,
                    "idle_steps": 1
                }),
            )
            .await;
        let rows = collected["result"]["rows"]
            .as_array()
            .expect("scroll_collect rows array");
        assert!(
            rows.iter().any(|it| it == &json!("Closed Row")),
            "scroll_collect must discover detached closed row appended before scroll: {collected}"
        );

        // 8. Child-iframe parity (`frames::check_action`): `select_option` + `focus` inside `#same`
        program.goto(CLEAN_UP_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<iframe id=\"same\" style=\"width:300px;height:200px;\"></iframe>';
                        const doc = document.getElementById('same').contentDocument;
                        doc.open();
                        doc.write('<!doctype html><body><select id=\"fsel\" class=\"f-sel\"><option value=\"a\" selected>A</option><option value=\"b\">B</option></select><button id=\"ffoc\" class=\"f-foc\">F</button></body>');
                        doc.close();
                        window.__frameMut = { selChanges: 0, focCount: 0 };
                        doc.getElementById('fsel').addEventListener('change', () => { window.__frameMut.selChanges += 1; });
                        doc.getElementById('ffoc').addEventListener('focus', () => { window.__frameMut.focCount += 1; });
                        setTimeout(() => {
                            const host = doc.createElement('div');
                            const root = host.attachShadow({ mode: 'closed' });
                            root.innerHTML = '<select class=\"f-sel\"><option value=\"a\" selected>A</option><option value=\"b\">B</option></select><button class=\"f-foc\">CF</button>';
                            doc.body.appendChild(host);
                            document.documentElement.dataset.r6FrameMut = '1';
                        }, 100);
                    }"
                }),
            )
            .await;
        let same_frame = FrameLocator::new(page_id, Some("#same"));
        assert_eq!(
            program
                .call(
                    "locator.count",
                    &json!({ "locator": same_frame.locator(".f-sel") }),
                )
                .await["result"]["count"],
            json!(1)
        );
        wait_for_dataset_flag(program, "r6FrameMut").await;
        let f_sel = program
            .call(
                "locator.select_option",
                &json!({
                    "locator": same_frame.locator(".f-sel"),
                    "values": [{ "value": "b" }]
                }),
            )
            .await;
        let f_foc = program
            .call(
                "locator.focus",
                &json!({ "locator": same_frame.locator(".f-foc") }),
            )
            .await;
        let f_state = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({ selVal: document.getElementById('same').contentDocument.getElementById('fsel').value, ...window.__frameMut })"
                }),
            )
            .await;
        assert_eq!(
            f_sel["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "{f_sel}"
        );
        assert_eq!(
            f_foc["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "{f_foc}"
        );
        assert_eq!(
            f_state["result"]["value"],
            json!({ "selVal": "a", "selChanges": 0, "focCount": 0 }),
            "child-iframe mutates_in_check must bail before mutating: {f_state}"
        );
    });
}

/// Real-Chromium R6-B3 regression proof: after `page.aria_snapshot` resyncs on
/// `dom_mutated` (both when `GUARD_BUNDLE` was warmed by `locator.count` and
/// when only `SHADOW_OBSERVER_JS` was installed by `locator.aria_snapshot`),
/// the guard world's observer flag `d` is drained right before `AfterMiss`
/// `DOM.getDocument(pierce: true)` so subsequent static `page.aria_snapshot`
/// calls send exactly 1 `Runtime.callFunctionOn` and 0 `DOM.getDocument`
/// commands while still catching later detached closed appends.
///
/// Covers: story:5-17
#[test]
fn closed_shadow_r6_page_aria_snapshot_drains_mutation_and_stops_thrashing() {
    let gate = RecordingGate::new();
    let settings = serde_json::from_value::<Map<String, serde_json::Value>>(json!({
        "browser": { "cdp_command_log": true },
        "timeout": { "action": 700 }
    }))
    .expect("settings map");
    with_handler_page(&gate, settings, async |program| {
        let page = program.page.clone();

        let mut check_drain = async |warm_with_guard: bool| {
            program.goto(CLEAN_UP_HOST, "/").await;
            let _ = program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "() => {
                            document.body.innerHTML = '<div id=\"h1\"></div>';
                            const r1 = document.getElementById('h1').attachShadow({ mode: 'closed' });
                            r1.innerHTML = '<button>Closed One</button>';
                        }"
                    }),
                )
                .await;

            if warm_with_guard {
                assert_eq!(
                    program
                        .call(
                            "locator.count",
                            &json!({ "locator": { "page_id": page, "selector": "button" } }),
                        )
                        .await["result"]["count"],
                    json!(1)
                );
            } else {
                let warm_snap = program
                    .call(
                        "locator.aria_snapshot",
                        &json!({ "locator": { "page_id": page, "selector": "button" } }),
                    )
                    .await;
                assert!(
                    warm_snap["result"]["snapshot"]
                        .as_str()
                        .is_some_and(|s| s.contains("Closed One")),
                    "warm locator.aria_snapshot failed: {warm_snap}"
                );
            }

            // Append detached closed root h2 from the isolated world so
            // ClosedShadowCache stays warm (dirty == false) and only the guard
            // world's MutationObserver flag (`d = 1`) records the mutation.
            let _ = program
                .on_page(
                    "page.evaluate",
                    json!({
                        "world": "isolated",
                        "function": "() => {
                            const h2 = document.createElement('div');
                            const r2 = h2.attachShadow({ mode: 'closed' });
                            r2.innerHTML = '<button>Closed Two</button>';
                            document.body.appendChild(h2);
                        }"
                    }),
                )
                .await;

            let snap1 = program
                .call("page.aria_snapshot", &json!({ "page_id": page }))
                .await;
            let text1 = snap1["result"]["snapshot"].as_str().unwrap_or_default();
            assert!(
                text1.contains("Closed One") && text1.contains("Closed Two"),
                "page.aria_snapshot #1 (guard={warm_with_guard}) must see both closed roots: {snap1}"
            );

            // Call #2 on the static page must send exactly 1 Runtime.callFunctionOn
            // and 0 DOM.getDocument commands.
            let before2 = program.cdp_commands().len();
            let snap2 = program
                .call("page.aria_snapshot", &json!({ "page_id": page }))
                .await;
            let cmds2 = program.cdp_commands()[before2..].to_vec();
            let text2 = snap2["result"]["snapshot"].as_str().unwrap_or_default();
            assert!(
                text2.contains("Closed One") && text2.contains("Closed Two"),
                "page.aria_snapshot #2 (guard={warm_with_guard}) must still see both closed roots: {snap2}"
            );
            assert_eq!(
                cmds2,
                vec!["Runtime.callFunctionOn"],
                "page.aria_snapshot #2 (guard={warm_with_guard}) must not thrash DOM.getDocument or double PAGE_SCRIPT: {cmds2:?}"
            );

            // Call #3 confirms steady state stays at 1 Runtime.callFunctionOn, 0 DOM.getDocument.
            let before3 = program.cdp_commands().len();
            let _ = program
                .call("page.aria_snapshot", &json!({ "page_id": page }))
                .await;
            let cmds3 = program.cdp_commands()[before3..].to_vec();
            assert_eq!(
                cmds3,
                vec!["Runtime.callFunctionOn"],
                "page.aria_snapshot #3 (guard={warm_with_guard}) must remain 1 command: {cmds3:?}"
            );

            // Observer stays armed after draining: a later detached closed append
            // in the isolated world is caught on #4 and drains again so #5 returns
            // to 1 command.
            let _ = program
                .on_page(
                    "page.evaluate",
                    json!({
                        "world": "isolated",
                        "function": "() => {
                            const h3 = document.createElement('div');
                            const r3 = h3.attachShadow({ mode: 'closed' });
                            r3.innerHTML = '<button>Closed Three</button>';
                            document.body.appendChild(h3);
                        }"
                    }),
                )
                .await;

            let snap4 = program
                .call("page.aria_snapshot", &json!({ "page_id": page }))
                .await;
            let text4 = snap4["result"]["snapshot"].as_str().unwrap_or_default();
            assert!(
                text4.contains("Closed Three"),
                "page.aria_snapshot #4 (guard={warm_with_guard}) must catch post-drain detached append: {snap4}"
            );

            let before5 = program.cdp_commands().len();
            let _ = program
                .call("page.aria_snapshot", &json!({ "page_id": page }))
                .await;
            let cmds5 = program.cdp_commands()[before5..].to_vec();
            assert_eq!(
                cmds5,
                vec!["Runtime.callFunctionOn"],
                "page.aria_snapshot #5 (guard={warm_with_guard}) must return to 1 command after second drain: {cmds5:?}"
            );
        };
        check_drain(true).await;
        check_drain(false).await;
    });
}
