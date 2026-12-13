//! The guard's interception listener, armed between a pointer target's
//! check and its input (ADR 0019), judges only the browser's own input
//! events: a page's synthetic event elsewhere in that window goes on as
//! the page sent it, as Playwright's listener lets it, against real Chrome
//! for Testing and the Proving ground.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use goodfetch_recording_gate::RecordingGate;
use serde_json::{Map, json};

use crate::handler_page::with_handler_page;

/// The navigation test, whose page the test replaces with its own.
const HISTORY: &str = "2.navigation.test";

/// A click on a button while the page dispatches synthetic clicks on its
/// body without a pause lands once, and none of the page's own events is
/// cancelled.
/// Covers: operation:locator.click
#[test]
fn a_click_cancels_none_of_the_pages_own_synthetic_events() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(HISTORY, "/").await;
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<button id=\"target\">Go</button>';
                        globalThis.landed = 0;
                        globalThis.cancelled = 0;
                        document.getElementById('target')
                            .addEventListener('click', (event) => { if (event.isTrusted) landed += 1; });
                        globalThis.synthetic = setInterval(() => {
                            const kept = document.body.dispatchEvent(
                                new MouseEvent('click', { bubbles: true, cancelable: true }));
                            if (!kept) cancelled += 1;
                        }, 0);
                    }",
                }),
            )
            .await;
        let page = program.page.clone();

        let clicked = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#target" } }),
            )
            .await;
        let counted = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => { clearInterval(synthetic); return [landed, cancelled]; }",
                }),
            )
            .await;

        assert_eq!(
            (clicked.get("result").is_some(), &counted["result"]["value"]),
            (true, &json!([1, 0])),
            "{clicked}"
        );
    });
}

/// A protected click waits out scripted motion without CSS animations or
/// transitions, ignores unrelated background CSS animation on a sibling, and
/// refuses a permanently moving target before dispatch with `target_stable`
/// (#4782).
/// Covers: operation:locator.click, error:deadline_exceeded
#[test]
fn scripted_motion_without_animation_metadata_waits_or_refuses_while_unrelated_animation_passes() {
    let gate = RecordingGate::new();
    let mut settings = Map::new();
    settings.insert("timeout".to_owned(), json!({ "action": 800 }));
    with_handler_page(&gate, settings, async |program| {
        program.goto(HISTORY, "/").await;
        let page = program.page.clone();

        // 1. Temporary scripted motion (no CSS animation metadata) + unrelated
        //    background CSS animation on a sibling.
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.head.innerHTML = '<style>@keyframes spin { from { transform: rotate(0deg); } to { transform: rotate(360deg); } } #spinner { width: 20px; height: 20px; animation: spin 0.2s linear infinite; }</style>';
                        document.body.innerHTML = '<div id=\"spinner\"></div><button id=\"target\" style=\"position:relative;left:0\">Save</button>';
                        globalThis.ready = false;
                        globalThis.clicks = [];
                        const target = document.getElementById('target');
                        target.addEventListener('click', (event) => {
                            globalThis.clicks.push({ trusted: event.isTrusted, ready: globalThis.ready });
                        });
                        let x = 0;
                        const motion = setInterval(() => {
                            x = (x + 30) % 240;
                            target.style.left = x + 'px';
                        }, 16);
                        setTimeout(() => {
                            clearInterval(motion);
                            target.style.left = '0px';
                            globalThis.ready = true;
                        }, 160);
                    }",
                }),
            )
            .await;

        let clicked = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#target" } }),
            )
            .await;
        let clicks = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => globalThis.clicks" }),
            )
            .await;
        assert_eq!(
            (clicked.get("result").is_some(), &clicks["result"]["value"]),
            (true, &json!([{ "trusted": true, "ready": true }])),
            "temporary scripted move should succeed after stopping despite background CSS animation: {clicked} {clicks}"
        );

        // 2. Permanent scripted motion (never stops): must refuse with
        //    `deadline_exceeded` waiting for `target_stable` and send zero clicks.
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<button id=\"runner\" style=\"position:relative;left:0\">Save</button>';
                        globalThis.runnerClicks = 0;
                        const runner = document.getElementById('runner');
                        runner.addEventListener('click', () => { globalThis.runnerClicks += 1; });
                        let x = 0;
                        globalThis.runnerTimer = setInterval(() => {
                            x = (x + 40) % 280;
                            runner.style.left = x + 'px';
                        }, 16);
                    }",
                }),
            )
            .await;

        let refused = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#runner" } }),
            )
            .await;
        let runner_clicks = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => { clearInterval(globalThis.runnerTimer); return globalThis.runnerClicks; }",
                }),
            )
            .await;
        assert_eq!(
            (
                refused["error"]["data"]["code"].as_str(),
                refused["error"]["data"]["waited_for"].as_str(),
                refused["error"]["data"]["retryable"].as_bool(),
                &runner_clicks["result"]["value"],
            ),
            (
                Some("deadline_exceeded"),
                Some("target_stable"),
                Some(true),
                &json!(0),
            ),
            "permanent scripted move must refuse without clicking: {refused} {runner_clicks}"
        );
    });
}

/// Mutating the same verified DOM node from Save to Delete after verification
/// (on `pointerover`) never activates Delete and refuses at the deadline,
/// whereas a replacement before verification establishes fresh stability and
/// succeeds (#4782).
/// Covers: operation:locator.click, error:deadline_exceeded
#[test]
fn same_node_save_to_delete_after_verification_refuses_while_pre_verification_replacement_succeeds()
{
    let gate = RecordingGate::new();
    let mut settings = Map::new();
    settings.insert("timeout".to_owned(), json!({ "action": 700 }));
    with_handler_page(&gate, settings, async |program| {
        program.goto(HISTORY, "/").await;
        let page = program.page.clone();

        // 1. Same-node Save -> Delete mutation on pointerover after verification:
        //    must intercept and never activate Delete.
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<button id=\"action-btn\" style=\"position:absolute;left:80px;top:80px;width:140px;height:40px\">Save</button>';
                        globalThis.activated = [];
                        const btn = document.getElementById('action-btn');
                        btn.addEventListener('pointerover', () => {
                            btn.textContent = 'Delete';
                        }, { once: true });
                        btn.addEventListener('click', (event) => {
                            globalThis.activated.push({ text: btn.textContent, trusted: event.isTrusted });
                        });
                    }",
                }),
            )
            .await;

        let refused = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#action-btn" } }),
            )
            .await;
        let activated = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => globalThis.activated" }),
            )
            .await;
        assert_eq!(
            (
                refused["error"]["data"]["code"].as_str(),
                &activated["result"]["value"],
            ),
            (Some("deadline_exceeded"), &json!([])),
            "same-node Save->Delete must never activate Delete: {refused} {activated}"
        );

        // 2. Replacement before verification (while initially disabled):
        //    replacement establishes fresh stability and succeeds once.
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<button id=\"pre-btn\" disabled>Loading</button>';
                        globalThis.preClicks = [];
                        setTimeout(() => {
                            const oldBtn = document.getElementById('pre-btn');
                            const nextBtn = document.createElement('button');
                            nextBtn.id = 'pre-btn';
                            nextBtn.textContent = 'Save';
                            nextBtn.addEventListener('click', (event) => {
                                globalThis.preClicks.push({ text: nextBtn.textContent, trusted: event.isTrusted });
                            });
                            oldBtn.replaceWith(nextBtn);
                        }, 100);
                    }",
                }),
            )
            .await;

        let clicked = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#pre-btn" } }),
            )
            .await;
        let pre_clicks = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => globalThis.preClicks" }),
            )
            .await;
        assert_eq!(
            (
                clicked.get("result").is_some(),
                &pre_clicks["result"]["value"]
            ),
            (true, &json!([{ "text": "Save", "trusted": true }])),
            "pre-verification replacement should stabilize and succeed: {clicked} {pre_clicks}"
        );
    });
}

async fn assert_label_kind_checks(program: &mut crate::handler_page::Program, page: &str) {
    program
        .on_page(
            "page.evaluate",
            json!({
                "function": "() => {
                    document.body.innerHTML =
                        '<label id=\"bad-lbl\" for=\"bad-btn\">Bad</label><button id=\"bad-btn\">Go</button>'
                        + '<label id=\"good-lbl\" for=\"good-in\">Name</label><input id=\"good-in\" type=\"text\">';
                }",
            }),
        )
        .await;

    for force in [false, true] {
        let wrong = program
            .call(
                "locator.fill",
                &json!({
                    "locator": { "page_id": page, "selector": "#bad-lbl" },
                    "value": "hello",
                    "force": force,
                }),
            )
            .await;
        assert_eq!(
            wrong["error"]["data"]["code"].as_str(),
            Some("target_unsupported"),
            "expected immediate target_unsupported for label->button (force={force}): {wrong}"
        );

        let ok = program
            .call(
                "locator.fill",
                &json!({
                    "locator": { "page_id": page, "selector": "#good-lbl" },
                    "value": if force { "forced" } else { "protected" },
                    "force": force,
                }),
            )
            .await;
        assert!(
            ok.get("result").is_some(),
            "expected label->input fill to succeed (force={force}): {ok}"
        );
    }
}

/// Resolving a `<label>` to its control happens before kind checks in both
/// protected and forced modes (`target_unsupported` immediately on wrong kind),
/// while persistent ambiguity raises `target_not_unique` at the deadline and
/// transient duplicates resolve under both modes (#4782).
/// Covers: operation:locator.fill, operation:locator.click, error:target_unsupported, error:target_not_unique
#[test]
fn label_kind_check_and_ambiguity_hold_under_both_protected_and_forced_modes() {
    let gate = RecordingGate::new();
    let mut settings = Map::new();
    settings.insert("timeout".to_owned(), json!({ "action": 600 }));
    with_handler_page(&gate, settings, async |program| {
        program.goto(HISTORY, "/").await;
        let page = program.page.clone();
        assert_label_kind_checks(program, &page).await;

        // Persistent ambiguity -> `target_not_unique` at deadline under both modes.
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<button class=\"dup\">A</button><button class=\"dup\">B</button>';
                    }",
                }),
            )
            .await;
        for force in [false, true] {
            let ambig = program
                .call(
                    "locator.click",
                    &json!({
                        "locator": { "page_id": page, "selector": ".dup" },
                        "force": force,
                    }),
                )
                .await;
            assert_eq!(
                ambig["error"]["data"]["code"].as_str(),
                Some("target_not_unique"),
                "expected target_not_unique under force={force}: {ambig}"
            );
        }

        // 3. Transient duplicate resolving before deadline succeeds under both modes.
        for force in [false, true] {
            program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "() => {
                            document.body.innerHTML = '<button class=\"tdup\">Temp</button><button class=\"tdup\" id=\"keeper\">Keep</button>';
                            globalThis.keeperClicks = 0;
                            document.getElementById('keeper').addEventListener('click', () => { globalThis.keeperClicks += 1; });
                            setTimeout(() => { document.querySelector('.tdup')?.remove(); }, 80);
                        }",
                    }),
                )
                .await;
            let resolved = program
                .call(
                    "locator.click",
                    &json!({
                        "locator": { "page_id": page, "selector": ".tdup" },
                        "force": force,
                    }),
                )
                .await;
            let count = program
                .on_page(
                    "page.evaluate",
                    json!({ "function": "() => globalThis.keeperClicks" }),
                )
                .await;
            assert_eq!(
                (resolved.get("result").is_some(), &count["result"]["value"]),
                (true, &json!(1)),
                "transient duplicate should resolve cleanly under force={force}: {resolved} {count}"
            );
        }
    });
}

/// Scrolling an off-screen target into view reobserves stability within the
/// original deadline, and a late-attaching iframe target stabilizes cleanly
/// within the same deadline (#4782).
/// Covers: operation:locator.click
#[test]
fn scroll_reobservation_and_late_iframe_stabilize_within_original_deadline() {
    let gate = RecordingGate::new();
    let mut settings = Map::new();
    settings.insert("timeout".to_owned(), json!({ "action": 2_000 }));
    with_handler_page(&gate, settings, async |program| {
        program.goto(HISTORY, "/").await;
        let page = program.page.clone();

        // 1. Off-screen target that shifts briefly on scroll before settling.
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<div style=\"height:2200px\"></div><button id=\"below\" style=\"position:relative;left:0\">Below</button>';
                        globalThis.scrollReady = false;
                        globalThis.belowClicks = [];
                        const below = document.getElementById('below');
                        below.addEventListener('click', (event) => {
                            globalThis.belowClicks.push({ trusted: event.isTrusted, ready: globalThis.scrollReady });
                        });
                        window.addEventListener('scroll', () => {
                            let x = 0;
                            const shift = setInterval(() => {
                                x = (x + 25) % 150;
                                below.style.left = x + 'px';
                            }, 16);
                            setTimeout(() => {
                                clearInterval(shift);
                                below.style.left = '0px';
                                globalThis.scrollReady = true;
                            }, 120);
                        }, { once: true });
                    }",
                }),
            )
            .await;

        let scrolled_click = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#below" } }),
            )
            .await;
        let below_clicks = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => globalThis.belowClicks" }),
            )
            .await;
        assert_eq!(
            (
                scrolled_click.get("result").is_some(),
                &below_clicks["result"]["value"]
            ),
            (true, &json!([{ "trusted": true, "ready": true }])),
            "post-scroll motion should reobserve before clicking: {scrolled_click} {below_clicks}"
        );

        // 2. Late-attaching same-origin iframe containing the target button.
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<div id=\"host\"></div>';
                        globalThis.frameClicks = 0;
                        setTimeout(() => {
                            const frame = document.createElement('iframe');
                            frame.style = 'width:300px;height:120px;border:0';
                            frame.srcdoc = '<!doctype html><body><button id=\"in-frame\">FrameBtn</button><script>document.getElementById(\"in-frame\").addEventListener(\"click\", () => { parent.frameClicks += 1; });</script></body>';
                            document.getElementById('host').appendChild(frame);
                        }, 100);
                    }",
                }),
            )
            .await;

        let frame_click = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#in-frame" } }),
            )
            .await;
        let frame_clicks = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => globalThis.frameClicks" }),
            )
            .await;
        assert_eq!(
            (
                frame_click.get("result").is_some(),
                &frame_clicks["result"]["value"]
            ),
            (true, &json!(1)),
            "late iframe target should stabilize and click cleanly: {frame_click} {frame_clicks}"
        );
    });
}
