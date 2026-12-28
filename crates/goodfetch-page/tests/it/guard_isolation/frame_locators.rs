//! Real-Chromium integration tests for frame locators across same-origin and
//! cross-origin out-of-process frames (OOPIFs), nested iframes, selector-less
//! `frameLocator()`, `contentFrame()`/`owner()` round-tripping, and frame
//! isolation (ADR 0085; ticket #3285).
//!
//! Covers: story:5-15

use goodfetch_protocol::page::{FrameLocator, Locator, PageId};
use goodfetch_recording_gate::RecordingGate;
use serde_json::{Map, json};

use crate::handler_page::with_handler_page;

const CLEAN_UP_HOST: &str = "clean-up.test";

/// Covers: story:5-15
///
/// Frame locators reach same-origin, cross-origin OOPIF, and nested child
/// frames with strict frame isolation (never clicking main-frame elements that
/// share the same selector), support `click`, `fill`, `count`, `is_visible`,
/// `wait_for`, `wait_for_function`, and `evaluate_all` in both isolated and
/// main worlds, and round-trip `contentFrame()` and `owner()`.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end real-Chromium scenario exercising same-origin, nested, and cross-origin OOPIF frame locators on one loaded page"
)]
fn frame_locators_reach_same_origin_cross_origin_and_nested_frames() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(CLEAN_UP_HOST, "/frame-locators").await;
        let page_id = PageId(program.page.clone());

        let same_owner = Locator::new(page_id.clone(), "#same-origin");
        let same_frame = same_owner.content_frame();
        assert_eq!(same_frame.owner(), same_owner);

        let cross_frame = FrameLocator::new(page_id.clone(), Some("#cross-origin"));
        let cross_owner = cross_frame.owner();
        assert_eq!(cross_owner.content_frame(), cross_frame);

        // Wait for both iframes and their nested children to be ready.
        for locator in [
            same_frame.locator("#shared-btn"),
            same_frame
                .frame_locator(Some("#nested"))
                .locator("#nested-btn"),
            cross_frame.locator("#shared-btn"),
            cross_frame
                .frame_locator(Some("#oopif-nested"))
                .locator("#oopif-nested-btn"),
        ] {
            let waited = program
                .call(
                    "locator.wait_for",
                    &json!({ "locator": locator, "state": "visible" }),
                )
                .await;
            assert!(
                waited.get("result").is_some(),
                "wait_for failed for frame locator: {waited}"
            );
        }

        // Round-trip nested `owner()` -> points to `#nested` inside `#same-origin`.
        let nested_frame = same_frame.frame_locator(Some("#nested"));
        let nested_owner = nested_frame.owner();
        assert_eq!(nested_owner.content_frame(), nested_frame);
        let nested_owner_attr = program
            .call(
                "locator.evaluate_all",
                &json!({
                    "locator": nested_owner,
                    "function": "(els) => els.map((el) => el.getAttribute('data-frame'))",
                    "world": "isolated"
                }),
            )
            .await;
        assert_eq!(
            nested_owner_attr["result"]["value"],
            json!(["nested"]),
            "nested owner() should read #nested inside #same-origin: {nested_owner_attr}"
        );

        // Click and fill inside same-origin, nested same-origin, cross-origin OOPIF, and nested OOPIF.
        for locator in [
            same_frame.locator("#shared-btn"),
            nested_frame.locator("#nested-btn"),
            cross_frame.locator("#shared-btn"),
            cross_frame
                .frame_locator(Some("#oopif-nested"))
                .locator("#oopif-nested-btn"),
        ] {
            let clicked = program
                .call("locator.click", &json!({ "locator": locator }))
                .await;
            assert!(
                clicked.get("result").is_some(),
                "click failed for frame locator: {clicked}"
            );
        }

        let same_filled = program
            .call(
                "locator.fill",
                &json!({
                    "locator": same_frame.locator("#same-input"),
                    "value": "same-val"
                }),
            )
            .await;
        assert!(
            same_filled.get("result").is_some(),
            "fill inside same-origin frame failed: {same_filled}"
        );

        let cross_filled = program
            .call(
                "locator.fill",
                &json!({
                    "locator": cross_frame.locator("#cross-input"),
                    "value": "cross-val"
                }),
            )
            .await;
        assert!(
            cross_filled.get("result").is_some(),
            "fill inside cross-origin OOPIF failed: {cross_filled}"
        );

        // Evaluate in BOTH isolated and main worlds inside same-origin and cross-origin OOPIF frames.
        for (label, locator, expected_marker) in [
            (
                "same-origin",
                same_frame.locator("#shared-btn"),
                "same-origin-main-world",
            ),
            (
                "nested-same",
                nested_frame.locator("#nested-btn"),
                "nested-same-main-world",
            ),
            (
                "cross-origin",
                cross_frame.locator("#shared-btn"),
                "oopif-main-world",
            ),
            (
                "nested-oopif",
                cross_frame
                    .frame_locator(Some("#oopif-nested"))
                    .locator("#oopif-nested-btn"),
                "oopif-nested-main-world",
            ),
        ] {
            let main_world = program
                .call(
                    "locator.evaluate_all",
                    &json!({
                        "locator": locator,
                        "function": "(els) => ({ count: els.length, marker: window.__frameMarker })",
                        "world": "main"
                    }),
                )
                .await;
            assert_eq!(
                main_world["result"]["value"],
                json!({ "count": 1, "marker": expected_marker }),
                "main-world evaluate_all in {label} returned unexpected result: {main_world}"
            );

            let isolated_world = program
                .call(
                    "locator.evaluate_all",
                    &json!({
                        "locator": locator,
                        "function": "(els) => ({ count: els.length, marker: window.__frameMarker ?? null })",
                        "world": "isolated"
                    }),
                )
                .await;
            assert_eq!(
                isolated_world["result"]["value"],
                json!({ "count": 1, "marker": null }),
                "isolated-world evaluate_all in {label} leaked main-world global or missed target: {isolated_world}"
            );
        }

        // `locator.wait_for_function` inside cross-origin OOPIF.
        let waited_fn = program
            .call(
                "locator.wait_for_function",
                &json!({
                    "locator": cross_frame.locator("#cross-input"),
                    "function": "(el) => el.value === 'cross-val'",
                    "world": "isolated"
                }),
            )
            .await;
        assert_eq!(
            waited_fn["result"]["value"],
            json!(true),
            "wait_for_function inside cross-origin OOPIF failed: {waited_fn}"
        );

        // Verify all frame events landed and main-frame #shared-btn was NEVER clicked.
        let events = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__frameEvents" }),
            )
            .await;
        let list = events["result"]["value"]
            .as_array()
            .expect("__frameEvents array");
        assert!(
            !list.contains(&json!({ "source": "main", "kind": "click" })),
            "frame locator leaked click to main frame: {events}"
        );
        for expected in [
            json!({ "source": "same", "kind": "click" }),
            json!({ "source": "nested-same", "kind": "click" }),
            json!({ "source": "cross", "kind": "click" }),
            json!({ "source": "oopif-nested", "kind": "click" }),
            json!({ "source": "same", "kind": "fill", "value": "same-val" }),
            json!({ "source": "cross", "kind": "fill", "value": "cross-val" }),
        ] {
            assert!(
                list.contains(&expected),
                "missing expected frame event {expected} in {events}"
            );
        }
    });
}

/// Covers: story:5-15
///
/// Selector-less `frameLocator()` (`LocatorFrame::Any`) searches across all
/// same-origin, cross-origin OOPIF, and nested frames, succeeds when a target
/// is unique across frames, raises `target_not_unique` when multiple frames
/// match, and returns 0 / times out for non-frame owners without falling back
/// to the main frame.
#[test]
fn selectorless_frame_locator_and_isolation_boundaries() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(CLEAN_UP_HOST, "/frame-locators").await;
        let page_id = PageId(program.page.clone());
        let any_frame = FrameLocator::new(page_id.clone(), None);

        // Wait until both same-origin and cross-origin frames are attached.
        let wait_cross =
            FrameLocator::new(page_id.clone(), Some("#cross-origin")).locator("#cross-only");
        let waited = program
            .call(
                "locator.wait_for",
                &json!({ "locator": wait_cross, "state": "visible" }),
            )
            .await;
        assert!(waited.get("result").is_some(), "wait_for failed: {waited}");

        // Unique targets in same-origin, cross-origin OOPIF, and nested OOPIF frames.
        for locator in [
            any_frame.locator("#same-only"),
            any_frame.locator("#cross-only"),
            any_frame.locator("#oopif-nested-btn"),
        ] {
            let clicked = program
                .call("locator.click", &json!({ "locator": locator }))
                .await;
            assert!(
                clicked.get("result").is_some(),
                "selector-less frameLocator click failed: {clicked}"
            );
        }

        // `count` across all frames sums matches across same-origin and cross-origin frames (2, excluding main frame).
        let shared_count = program
            .call(
                "locator.count",
                &json!({ "locator": any_frame.locator("#shared-btn") }),
            )
            .await;
        assert_eq!(
            shared_count["result"]["count"],
            json!(2),
            "selector-less frameLocator count should sum both child frames without main frame: {shared_count}"
        );

        // Strict `is_visible` across multiple matching frames raises `target_not_unique`.
        let ambiguous = program
            .call(
                "locator.is_visible",
                &json!({ "locator": any_frame.locator("#shared-btn") }),
            )
            .await;
        assert_eq!(
            ambiguous["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "selector-less frameLocator matching 2 frames must raise target_not_unique: {ambiguous}"
        );

        // Non-frame owner (`#not-a-frame`) has count 0 and `evaluate_all` sees `[]`.
        let non_frame = FrameLocator::new(page_id.clone(), Some("#not-a-frame"));
        let non_frame_count = program
            .call(
                "locator.count",
                &json!({ "locator": non_frame.locator("#shared-btn") }),
            )
            .await;
        assert_eq!(
            non_frame_count["result"]["count"],
            json!(0),
            "non-frame owner must not match any element: {non_frame_count}"
        );
        let non_frame_eval = program
            .call(
                "locator.evaluate_all",
                &json!({
                    "locator": non_frame.locator("#shared-btn"),
                    "function": "(els) => els.length",
                    "world": "isolated"
                }),
            )
            .await;
        assert_eq!(
            non_frame_eval["result"]["value"],
            json!(0),
            "evaluate_all on non-frame owner must pass empty array: {non_frame_eval}"
        );

        // Verify the selector-less clicks landed in the child frames.
        let events = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__frameEvents" }),
            )
            .await;
        let list = events["result"]["value"]
            .as_array()
            .expect("__frameEvents array");
        assert!(list.contains(&json!({ "source": "same", "kind": "same_only" })));
        assert!(list.contains(&json!({ "source": "cross", "kind": "cross_only" })));
        assert!(list.contains(&json!({ "source": "oopif-nested", "kind": "click" })));
    });
}

/// Covers: story:5-15
///
/// Proves nested OOPIF discovery inside a same-origin subframe
/// (`[Owner("#same-origin"), Any]` and `[Owner("#same-origin"), Owner("#same-to-oopif")]`),
/// selector-less `frameLocator()` `scroll_collect` over a multi-row list in one
/// frame, `wait_for(Hidden)` cross-frame uniqueness, concurrent non-strict
/// multi-frame reads, and mid-call OOPIF detach resilience without
/// `page_crashed`.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end real-Chromium regression suite exercising nested OOPIF Any, scroll_collect, hidden uniqueness, concurrency, and detach"
)]
fn frame_locators_nested_oopif_any_scroll_collect_hidden_uniqueness_and_detach() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(CLEAN_UP_HOST, "/frame-locators").await;
        let page_id = PageId(program.page.clone());
        let same_frame = FrameLocator::new(page_id.clone(), Some("#same-origin"));
        let any_frame = FrameLocator::new(page_id.clone(), None);

        // 1. Wait for both the OOPIF nested inside `#same-origin` and sibling `#cross-origin`.
        for locator in [
            same_frame
                .frame_locator(Some("#same-to-oopif"))
                .locator("#same-oopif-btn"),
            FrameLocator::new(page_id.clone(), Some("#cross-origin")).locator("#cross-only"),
        ] {
            let waited = program
                .call(
                    "locator.wait_for",
                    &json!({ "locator": locator, "state": "visible" }),
                )
                .await;
            assert!(
                waited.get("result").is_some(),
                "wait_for failed for nested OOPIF setup: {waited}"
            );
        }

        // `[Owner("#same-origin"), Owner("#same-to-oopif")]` and `[Owner("#same-origin"), Any]`
        // both reach `#same-oopif-btn` inside the nested OOPIF.
        for locator in [
            same_frame
                .frame_locator(Some("#same-to-oopif"))
                .locator("#same-oopif-btn"),
            same_frame.frame_locator(None).locator("#same-oopif-btn"),
        ] {
            let clicked = program
                .call("locator.click", &json!({ "locator": locator }))
                .await;
            assert!(
                clicked.get("result").is_some(),
                "clicking nested OOPIF inside same-origin frame failed: {clicked}"
            );
        }

        // Subtree isolation: `[Owner("#same-origin"), Any]` must NOT reach sibling `#cross-origin`.
        let leaked_count = program
            .call(
                "locator.count",
                &json!({ "locator": same_frame.frame_locator(None).locator("#cross-only") }),
            )
            .await;
        assert_eq!(
            leaked_count["result"]["count"],
            json!(0),
            "[Owner(#same-origin), Any] must not match sibling #cross-origin OOPIF: {leaked_count}"
        );

        let events = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__frameEvents" }),
            )
            .await;
        let same_oopif_clicks = events["result"]["value"]
            .as_array()
            .expect("__frameEvents array")
            .iter()
            .filter(|ev| **ev == json!({ "source": "same-to-oopif", "kind": "click" }))
            .count();
        assert_eq!(
            same_oopif_clicks, 2,
            "both explicit Owner and Any hops must deliver trusted clicks to #same-oopif-btn: {events}"
        );

        // 2. `locator.scroll_collect` with selector-less `frameLocator()` (`Any`) succeeds when
        // multiple rows match inside a single child frame alongside other attached frames.
        let collected = program
            .call(
                "locator.scroll_collect",
                &json!({
                    "locator": any_frame.locator(".frame-row"),
                    "function": "(el) => ({ key: el.dataset.k, value: el.textContent.trim() })",
                    "idle_steps": 1,
                    "step_wait": 100
                }),
            )
            .await;
        assert!(
            collected.get("result").is_some(),
            "scroll_collect with Any frameLocator must succeed on multi-row single frame: {collected}"
        );
        assert_eq!(
            collected["result"]["rows"],
            json!(["Row 1", "Row 2", "Row 3"]),
            "scroll_collect rows mismatch: {collected}"
        );

        // 3. `locator.wait_for(Hidden)` with selector-less `frameLocator()` enforces cross-frame
        // uniqueness when two hidden elements match across two frames.
        let hidden_ambiguous = program
            .call(
                "locator.wait_for",
                &json!({
                    "locator": any_frame.locator("#hidden-shared"),
                    "state": "hidden",
                    "timeout": 300
                }),
            )
            .await;
        assert_eq!(
            hidden_ambiguous["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "wait_for(hidden) matching 2 hidden elements across 2 frames must raise target_not_unique: {hidden_ambiguous}"
        );
        assert_eq!(
            hidden_ambiguous["error"]["data"]["matches"]
                .as_array()
                .map(Vec::len),
            Some(2),
            "wait_for(hidden) ambiguity must report both cross-frame matches: {hidden_ambiguous}"
        );

        // 4. Concurrent non-strict multi-frame reads on `Owner("iframe")` must not clobber each other.
        let all_iframes = FrameLocator::new(page_id.clone(), Some("iframe"));
        let id_a = program
            .request(
                "locator.count",
                &json!({ "locator": all_iframes.locator("#shared-btn") }),
            )
            .await;
        let id_b = program
            .request(
                "locator.count",
                &json!({ "locator": all_iframes.locator("#same-only") }),
            )
            .await;
        let id_c = program
            .request(
                "locator.count",
                &json!({ "locator": all_iframes.locator("#cross-only") }),
            )
            .await;
        let count_a = program.answer(id_a).await;
        let count_b = program.answer(id_b).await;
        let count_c = program.answer(id_c).await;
        assert_eq!(count_a["result"]["count"], json!(2), "count_a: {count_a}");
        assert_eq!(count_b["result"]["count"], json!(1), "count_b: {count_b}");
        assert_eq!(count_c["result"]["count"], json!(1), "count_c: {count_c}");

        // 5. Detaching an OOPIF while querying `any_frame` must never raise `page_crashed`
        // on the live main page.
        let removed = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => { document.getElementById('cross-origin')?.remove(); return true; }"
                }),
            )
            .await;
        assert_eq!(removed["result"]["value"], json!(true));
        let post_detach = program
            .call(
                "locator.count",
                &json!({ "locator": any_frame.locator("#shared-btn") }),
            )
            .await;
        assert_eq!(
            post_detach["result"]["count"],
            json!(1),
            "post-OOPIF-detach count on live page must succeed without page_crashed: {post_detach}"
        );
    });
}

/// Covers: story:5-15
///
/// `locator.aria_snapshot` honors frame locators across same-origin,
/// cross-origin OOPIF, and selector-less `frameLocator()` without falling back
/// to the main frame, enforces strict uniqueness across frames, and expires
/// with `deadline_exceeded` when the target frame is absent or replaced.
#[test]
fn frame_locators_aria_snapshot_and_missing_frame_deadline() {
    let gate = RecordingGate::new();
    let mut settings = Map::new();
    settings.insert("timeout".to_owned(), json!({ "action": 400 }));
    with_handler_page(&gate, settings, async |program| {
        program.goto(CLEAN_UP_HOST, "/frame-locators").await;
        let page_id = PageId(program.page.clone());
        let same_frame = FrameLocator::new(page_id.clone(), Some("#same-origin"));
        let cross_frame = FrameLocator::new(page_id.clone(), Some("#cross-origin"));
        let any_frame = FrameLocator::new(page_id.clone(), None);

        // Wait until cross-origin OOPIF is attached.
        let ready = program
            .call(
                "locator.wait_for",
                &json!({ "locator": cross_frame.locator("#shared-btn"), "state": "visible" }),
            )
            .await;
        assert!(ready.get("result").is_some(), "wait_for failed: {ready}");

        // Same-origin frame snapshot returns the iframe's `#shared-btn`, NOT main frame's.
        let same_snap = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": same_frame.locator("#shared-btn") }),
            )
            .await;
        let same_yaml = same_snap["result"]["snapshot"]
            .as_str()
            .expect("same-origin aria_snapshot string");
        assert!(
            same_yaml.contains("Same-origin button") && !same_yaml.contains("Main button"),
            "same-origin aria_snapshot fell back to main frame: {same_snap}"
        );

        // Cross-origin OOPIF snapshot returns the OOPIF's `#shared-btn`, NOT main frame's.
        let cross_snap = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": cross_frame.locator("#shared-btn") }),
            )
            .await;
        let cross_yaml = cross_snap["result"]["snapshot"]
            .as_str()
            .expect("cross-origin aria_snapshot string");
        assert!(
            cross_yaml.contains("Cross-origin button") && !cross_yaml.contains("Main button"),
            "cross-origin aria_snapshot fell back to main frame: {cross_snap}"
        );

        // Selector-less `frameLocator()` reaches unique `#same-only` and raises
        // `target_not_unique` when `#shared-btn` matches across both child frames.
        let unique_any = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": any_frame.locator("#same-only") }),
            )
            .await;
        assert!(
            unique_any["result"]["snapshot"]
                .as_str()
                .is_some_and(|s| s.contains("Same only")),
            "selector-less aria_snapshot missed unique child target: {unique_any}"
        );

        let ambiguous_any = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": any_frame.locator("#shared-btn") }),
            )
            .await;
        assert_eq!(
            ambiguous_any["error"]["data"]["code"].as_str(),
            Some("target_not_unique"),
            "selector-less aria_snapshot on 2 frames must raise target_not_unique: {ambiguous_any}"
        );

        // Non-frame owner (`#not-a-frame`) expires with `deadline_exceeded` rather than
        // snapshotting or clicking main frame's `#shared-btn`.
        let non_frame = FrameLocator::new(page_id.clone(), Some("#not-a-frame"));
        let non_frame_snap = program
            .call(
                "locator.aria_snapshot",
                &json!({ "locator": non_frame.locator("#shared-btn") }),
            )
            .await;
        assert_eq!(
            non_frame_snap["error"]["data"]["code"].as_str(),
            Some("deadline_exceeded"),
            "non-frame aria_snapshot must expire with deadline_exceeded: {non_frame_snap}"
        );

        // Missing frame click expires with `deadline_exceeded` without leaking a click to main frame.
        let missing_frame = FrameLocator::new(page_id, Some("#missing-frame"));
        let missing_click = program
            .call(
                "locator.click",
                &json!({ "locator": missing_frame.locator("#shared-btn") }),
            )
            .await;
        assert_eq!(
            missing_click["error"]["data"]["code"].as_str(),
            Some("deadline_exceeded"),
            "missing frame click must expire with deadline_exceeded: {missing_click}"
        );

        let events = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => window.__frameEvents" }),
            )
            .await;
        assert_eq!(
            events["result"]["value"],
            json!([]),
            "no click may leak to main frame or any child frame: {events}"
        );
    });
}
