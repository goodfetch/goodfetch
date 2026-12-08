//! `locator.fill` on an input whose value a person picks rather than
//! types, a date, a time, a month, a week, a local date and time, a colour
//! or a range, sets its value and fires `input` and `change`, as
//! Playwright's does; a value the input does not take raises, against real
//! Chrome for Testing and the Proving ground.
#![expect(
    clippy::doc_markdown,
    reason = "Covers: lines carry underscored feature IDs read by xtask features"
)]

use goodfetch_recording_gate::RecordingGate;
use rstest::rstest;
use serde_json::{Map, json};

use crate::handler_page::with_handler_page;

/// The navigation test, whose page the test replaces with its own.
const HISTORY: &str = "2.navigation.test";

/// Replaces the page's body with one input of `kind` that counts its
/// `input` and `change` events.
const FIELD: &str = "(kind) => {
    document.body.innerHTML = `<input id=\"field\" type=\"${kind}\">`;
    globalThis.fired = [];
    const field = document.getElementById('field');
    for (const type of ['input', 'change']) field.addEventListener(type, () => fired.push(type));
}";

/// Covers: operation:locator.fill
#[rstest]
#[case::date("date", "2026-10-24")]
#[case::time("time", "13:45")]
#[case::local_date_and_time("datetime-local", "2026-10-24T13:45")]
#[case::month("month", "2026-10")]
#[case::week("week", "2026-W43")]
#[case::colour("color", "#336699")]
#[case::range("range", "30")]
fn fill_sets_the_value_of_an_input_a_person_picks(#[case] kind: &str, #[case] value: &str) {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(HISTORY, "/").await;
        program
            .on_page("page.evaluate", json!({ "function": FIELD, "arg": kind }))
            .await;
        let page = program.page.clone();

        let filled = program
            .call(
                "locator.fill",
                &json!({ "locator": { "page_id": page, "selector": "#field" }, "value": value }),
            )
            .await;
        let read = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => [document.getElementById('field').value, fired]" }),
            )
            .await;

        assert_eq!(
            (filled.get("result").is_some(), &read["result"]["value"]),
            (true, &json!([value, ["input", "change"]])),
            "{filled}"
        );
    });
}

/// A value a date input does not take raises `invalid_params`, and the
/// input keeps its value.
/// Covers: operation:locator.fill
#[test]
fn fill_raises_for_a_value_a_date_input_does_not_take() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(HISTORY, "/").await;
        program
            .on_page("page.evaluate", json!({ "function": FIELD, "arg": "date" }))
            .await;
        let page = program.page.clone();

        let filled = program
            .call(
                "locator.fill",
                &json!({ "locator": { "page_id": page, "selector": "#field" }, "value": "next Tuesday" }),
            )
            .await;
        let read = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => document.getElementById('field').value" }),
            )
            .await;

        assert_eq!(
            (&filled["error"]["code"], &read["result"]["value"]),
            (&json!(-32602), &json!("")),
            "{filled}"
        );
    });
}

/// Page setup for hit-tested click offset and split keystroke verification:
/// - `#wide`: a 200x80 button recording exact click coordinates relative to its box
/// - `#aperture`: a 200x80 button whose outer ring is covered by four fixed
///   overlays leaving only a 6x6 center window so off-center candidates fail
///   `hitsTarget` and `check.js` falls back deterministically to the center
/// - `#field`: an `<input type="text">` recording `keydown`/`keyup` pairs
const STEALTH_INPUT_PAGE: &str = "() => {
    document.body.innerHTML = `
      <div style=\"position:relative;width:240px;height:100px;margin:20px;\">
        <button id=\"wide\" style=\"width:200px;height:80px;border:0;padding:0;display:block;\">Wide</button>
      </div>
      <div style=\"position:relative;width:200px;height:80px;margin:20px;\">
        <button id=\"aperture\" style=\"width:200px;height:80px;border:0;padding:0;display:block;\">CenterOnly</button>
        <div style=\"position:absolute;top:0;left:0;width:200px;height:37px;\"></div>
        <div style=\"position:absolute;bottom:0;left:0;width:200px;height:37px;\"></div>
        <div style=\"position:absolute;top:0;left:0;width:97px;height:80px;\"></div>
        <div style=\"position:absolute;top:0;right:0;width:97px;height:80px;\"></div>
      </div>
      <input id=\"field\" type=\"text\">
    `;
    globalThis.clicks = {};
    for (const id of ['wide', 'aperture']) {
      const el = document.getElementById(id);
      el.addEventListener('click', (e) => {
        const r = el.getBoundingClientRect();
        globalThis.clicks[id] = {
          dx: e.clientX - (r.left + r.width / 2),
          dy: e.clientY - (r.top + r.height / 2),
          width: r.width,
          height: r.height,
        };
      });
    }
    globalThis.keyEvents = [];
    const field = document.getElementById('field');
    for (const type of ['keydown', 'keyup']) {
      field.addEventListener(type, (e) => globalThis.keyEvents.push({ type, key: e.key }));
    }
}";

fn stealth_settings(human_input: bool) -> Map<String, serde_json::Value> {
    Map::from_iter([
        (
            "browser".to_owned(),
            json!({ "access_mode": "stealth", "headless": true }),
        ),
        (
            "stealth".to_owned(),
            json!({ "human_input": human_input, "generated_identity": false }),
        ),
        ("egress".to_owned(), json!({ "offline": true })),
    ])
}

/// In a `stealth` Session with `human_input` on, clicks land inside the inner
/// safe band (not dead-center) on open targets and fall back cleanly to the
/// hit-tested geometric center when off-center candidates are occluded;
/// human-like `fill` and `press_sequentially` emit paired `keydown`/`keyup`
/// events and leave the requested value verbatim.
///
/// Covers: setting:stealth.human_input, operation:locator.click, operation:locator.fill, operation:locator.press_sequentially
#[test]
fn stealth_human_input_offsets_clicks_falls_back_to_center_and_splits_typing() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, stealth_settings(true), async |program| {
        program.goto(HISTORY, "/").await;
        program
            .on_page("page.evaluate", json!({ "function": STEALTH_INPUT_PAGE }))
            .await;
        let page = program.page.clone();

        for (op, params) in [
            (
                "locator.click",
                json!({ "locator": { "page_id": page, "selector": "#wide" } }),
            ),
            (
                "locator.click",
                json!({ "locator": { "page_id": page, "selector": "#aperture" } }),
            ),
            (
                "locator.fill",
                json!({ "locator": { "page_id": page, "selector": "#field" }, "value": "ab" }),
            ),
            (
                "locator.press_sequentially",
                json!({ "locator": { "page_id": page, "selector": "#field" }, "text": "cd" }),
            ),
        ] {
            let reply = program.call(op, &params).await;
            assert!(reply.get("result").is_some(), "{op}: {reply}");
        }

        let observed = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({ clicks: globalThis.clicks, value: document.getElementById('field').value, keys: globalThis.keyEvents })"
                }),
            )
            .await;
        let state = &observed["result"]["value"];

        let wide = &state["clicks"]["wide"];
        let dx = wide["dx"].as_f64().expect("wide dx");
        let dy = wide["dy"].as_f64().expect("wide dy");
        let width = wide["width"].as_f64().expect("wide width");
        let height = wide["height"].as_f64().expect("wide height");
        assert!(
            dx.abs() <= 0.325 * width + 1.0 && dy.abs() <= 0.325 * height + 1.0,
            "click landed outside inner safe band: {wide}"
        );
        assert!(
            dx.abs() >= 1.0 || dy.abs() >= 1.0,
            "human-like click should not land on exact geometric center: {wide}"
        );

        let aperture = &state["clicks"]["aperture"];
        let center_x = aperture["dx"].as_f64().expect("aperture dx");
        let center_y = aperture["dy"].as_f64().expect("aperture dy");
        assert!(
            center_x.abs() <= 3.0 && center_y.abs() <= 3.0,
            "occluded target should fall back to hit-tested center: {aperture}"
        );

        assert_eq!(state["value"], json!("abcd"), "{state}");
        let keys = state["keys"].as_array().expect("key events array");
        let downs = keys.iter().filter(|e| e["type"] == "keydown").count();
        let ups = keys.iter().filter(|e| e["type"] == "keyup").count();
        assert!(
            downs >= 4 && downs == ups,
            "unbalanced key events: {keys:?}"
        );
    });
}

/// With `stealth.human_input` off, direct clicks still land on the exact
/// geometric center without human-like offset jitter.
///
/// Covers: setting:stealth.human_input, operation:locator.click
#[test]
fn stealth_human_input_off_clicks_exact_center() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, stealth_settings(false), async |program| {
        program.goto(HISTORY, "/").await;
        program
            .on_page("page.evaluate", json!({ "function": STEALTH_INPUT_PAGE }))
            .await;
        let page = program.page.clone();

        let wide_click = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#wide" } }),
            )
            .await;
        assert!(wide_click.get("result").is_some(), "{wide_click}");

        let observed = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => globalThis.clicks.wide" }),
            )
            .await;
        let wide = &observed["result"]["value"];
        let dx = wide["dx"].as_f64().expect("wide dx");
        let dy = wide["dy"].as_f64().expect("wide dy");
        assert!(
            dx.abs() <= 1.0 && dy.abs() <= 1.0,
            "direct click with human_input off should land at center: {wide}"
        );
    });
}
