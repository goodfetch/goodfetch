//! `locator.fill` on an input whose value a person picks rather than
//! types, a date, a time, a month, a week, a local date and time, a colour
//! or a range, sets its value and fires `input` and `change`, as
//! Playwright's does; a value the input does not take raises, against real
//! Chrome for Testing and the Proving ground.

use goodfetch_recording_gate::RecordingGate;
use rstest::rstest;
use serde_json::{Map, json};

use crate::handler_page::with_handler_page;

const GUARD_MARKER: &str = include_str!("../../src/cdp/guard_marker.js");
const SLIP_GUARD: &str = include_str!("../../src/guard/slip_guard.js");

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

/// Covers: `operation:locator.fill`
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
/// Covers: `operation:locator.fill`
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
/// Covers: `setting:stealth.human_input`, `operation:locator.click`, `operation:locator.fill`, `operation:locator.press_sequentially`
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
/// Covers: `setting:stealth.human_input`, `operation:locator.click`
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

/// Probe form containing every editable field type (`text`, `email`,
/// `password`, `search`, `tel`, `url`, `number`, `textarea`,
/// `contenteditable`), a `press_sequentially` target, and all seven picked
/// input types (`date`, `time`, `datetime-local`, `month`, `week`, `color`,
/// `range`), recording trusted `keydown`/`keyup` and picked `input`/`change`
/// events on each field (#1022).
const PROBE_FORM_PAGE: &str = "() => {
    document.body.innerHTML = `
      <form id=\"probe\">
        <input id=\"f-text\" type=\"text\" value=\"stale\">
        <input id=\"f-email\" type=\"email\" value=\"old@example.test\">
        <input id=\"f-password\" type=\"password\" value=\"oldpw\">
        <input id=\"f-search\" type=\"search\" value=\"old\">
        <input id=\"f-tel\" type=\"tel\" value=\"000\">
        <input id=\"f-url\" type=\"url\" value=\"https://old.test\">
        <input id=\"f-number\" type=\"number\" value=\"999\">
        <textarea id=\"f-textarea\">stale text</textarea>
        <div id=\"f-contenteditable\" contenteditable=\"true\" style=\"min-height:24px;border:1px solid #000\">stale editable</div>
        <input id=\"f-seq\" type=\"text\">
        <input id=\"f-date\" type=\"date\">
        <input id=\"f-time\" type=\"time\">
        <input id=\"f-datetime-local\" type=\"datetime-local\">
        <input id=\"f-month\" type=\"month\">
        <input id=\"f-week\" type=\"week\">
        <input id=\"f-color\" type=\"color\">
        <input id=\"f-range\" type=\"range\" min=\"0\" max=\"100\">
      </form>
    `;
    globalThis.fieldKeys = {};
    for (const id of [
      'f-text', 'f-email', 'f-password', 'f-search', 'f-tel', 'f-url',
      'f-number', 'f-textarea', 'f-contenteditable', 'f-seq',
    ]) {
      globalThis.fieldKeys[id] = [];
      const el = document.getElementById(id);
      for (const type of ['keydown', 'keyup']) {
        el.addEventListener(type, (e) => {
          globalThis.fieldKeys[id].push({ type, key: e.key, trusted: e.isTrusted });
        });
      }
    }
    globalThis.pickedEvents = {};
    for (const id of [
      'f-date', 'f-time', 'f-datetime-local', 'f-month', 'f-week', 'f-color', 'f-range',
    ]) {
      globalThis.pickedEvents[id] = [];
      const el = document.getElementById(id);
      for (const type of ['input', 'change']) {
        el.addEventListener(type, () => globalThis.pickedEvents[id].push(type));
      }
    }
}";

/// In a `stealth` Session with `stealth.human_input` on, a short
/// `timeout.action` configured via settings, and the deterministic slip seed
/// (`Entropy::seeded(720)`), `locator.fill` and `locator.press_sequentially`
/// emit neighbouring-key slips corrected by trusted `Backspace` `keydown`
/// events and leave the exact requested value verbatim on every probe form
/// field type (all typable inputs, `<textarea>`, `[contenteditable]`, and all
/// picked inputs) (ADR 0035, #1022).
///
/// Covers: `story:8-44`, `operation:locator.fill`, `operation:locator.press_sequentially`, `setting:stealth.human_input`
#[test]
fn stealth_human_typing_corrects_slips_across_all_probe_form_field_types() {
    let gate = RecordingGate::new();
    let mut settings = stealth_settings(true);
    settings.insert("timeout".to_owned(), json!({ "action": 500 }));
    with_handler_page(&gate, settings, async |program| {
        program.goto(HISTORY, "/").await;
        program
            .on_page("page.evaluate", json!({ "function": PROBE_FORM_PAGE }))
            .await;
        let page = program.page.clone();

        let typable_fills: &[(&str, &str)] = &[
            ("f-text", "the quick brown fox jumps over the lazy dog 42"),
            ("f-email", "alice.smith.example.42@sub.domain.example.test"),
            ("f-password", "AlphaAlphaAlphaAlphaAlphaAlpha1111122222aaa"),
            (
                "f-search",
                "search query with human typing slips 1234567890",
            ),
            ("f-tel", "+1-555-019-2837-4650-9182-7364-5012-3456"),
            (
                "f-url",
                "https://example.test/probe/form/typing/slips/1234567890",
            ),
            ("f-number", "123456789098765432101234567890"),
            (
                "f-textarea",
                "line one with human typing slips 1234567890\nline two with more typing slips 0987654321",
            ),
            (
                "f-contenteditable",
                "editable content with human typing slips 1234567890",
            ),
        ];

        for &(id, value) in typable_fills {
            let reply = program
                .call(
                    "locator.fill",
                    &json!({
                        "locator": { "page_id": page, "selector": format!("#{id}") },
                        "value": value,
                    }),
                )
                .await;
            assert!(reply.get("result").is_some(), "fill #{id}: {reply}");
        }

        let seq_text = "sequential typing with human slips 1234567890abcdefgh";
        let seq_reply = program
            .call(
                "locator.press_sequentially",
                &json!({
                    "locator": { "page_id": page, "selector": "#f-seq" },
                    "text": seq_text,
                }),
            )
            .await;
        assert!(
            seq_reply.get("result").is_some(),
            "press_sequentially #f-seq: {seq_reply}"
        );

        let picked_fills: &[(&str, &str)] = &[
            ("f-date", "2026-10-24"),
            ("f-time", "13:45"),
            ("f-datetime-local", "2026-10-24T13:45"),
            ("f-month", "2026-10"),
            ("f-week", "2026-W43"),
            ("f-color", "#336699"),
            ("f-range", "30"),
        ];

        for &(id, value) in picked_fills {
            let reply = program
                .call(
                    "locator.fill",
                    &json!({
                        "locator": { "page_id": page, "selector": format!("#{id}") },
                        "value": value,
                    }),
                )
                .await;
            assert!(reply.get("result").is_some(), "fill #{id}: {reply}");
        }

        let observed = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        const values = {};
                        for (const el of document.querySelectorAll('#probe input, #probe textarea, #probe [contenteditable]')) {
                            values[el.id] = el.isContentEditable ? el.textContent : el.value;
                        }
                        return { values, keys: globalThis.fieldKeys, pickedEvents: globalThis.pickedEvents };
                    }"
                }),
            )
            .await;
        let state = &observed["result"]["value"];

        let mut total_fill_backspaces = 0usize;
        for &(id, expected) in typable_fills {
            assert_eq!(
                state["values"][id],
                json!(expected),
                "verbatim value mismatch on #{id}: {state}"
            );
            let keys = state["keys"][id].as_array().expect("field key events");
            let downs = keys.iter().filter(|e| e["type"] == "keydown").count();
            let ups = keys.iter().filter(|e| e["type"] == "keyup").count();
            assert!(
                downs > 0 && downs == ups,
                "unbalanced key events on #{id}: {keys:?}"
            );
            assert!(
                keys.iter().all(|e| e["trusted"] == json!(true)),
                "every key event on #{id} must be trusted: {keys:?}"
            );
            total_fill_backspaces += keys
                .iter()
                .filter(|e| e["type"] == "keydown" && e["key"] == "Backspace")
                .count();
        }
        assert!(
            total_fill_backspaces >= 1,
            "expected at least one corrected Backspace slip across typable fill fields"
        );

        assert_eq!(state["values"]["f-seq"], json!(seq_text));
        let seq_keys = state["keys"]["f-seq"].as_array().expect("f-seq key events");
        let seq_downs = seq_keys.iter().filter(|e| e["type"] == "keydown").count();
        let seq_ups = seq_keys.iter().filter(|e| e["type"] == "keyup").count();
        assert!(
            seq_downs >= seq_text.len() && seq_downs == seq_ups,
            "unbalanced key events on #f-seq: {seq_keys:?}"
        );
        assert!(
            seq_keys.iter().all(|e| e["trusted"] == json!(true)),
            "every key event on #f-seq must be trusted: {seq_keys:?}"
        );
        let seq_backspaces = seq_keys
            .iter()
            .filter(|e| e["type"] == "keydown" && e["key"] == "Backspace")
            .count();
        assert!(
            seq_backspaces >= 1,
            "expected at least one corrected Backspace slip on #f-seq: {seq_keys:?}"
        );

        for &(id, expected) in picked_fills {
            assert_eq!(
                state["values"][id],
                json!(expected),
                "picked value mismatch on #{id}: {state}"
            );
            assert_eq!(
                state["pickedEvents"][id],
                json!(["input", "change"]),
                "picked events mismatch on #{id}: {state}"
            );
        }
    });
}

/// Page setup for `locator.press_sequentially` slip-guard regression checks
/// under `stealth.human_input`:
/// - `#max-over`: `<input maxlength="6">` typed past its capacity
/// - `#max-full`: `<input maxlength="4" value="abcd">` already full
/// - `#hex-keydown`: `<input>` rejecting non-hex keys in `keydown` (`preventDefault`)
/// - `#masked-digits`: `<input>` stripping non-digits and formatting `XXXX-XXXX-XXXX-XXXX` in `input`
/// - `#num-sci`: `<input type="number">` for scientific-notation (`"8e1"`, `"4e2"`)
const SLIP_GUARD_CONSTRAINED_PAGE: &str = "() => {
    document.body.innerHTML = `
      <form id=\"constrained\">
        <input id=\"max-over\" type=\"text\" maxlength=\"6\">
        <input id=\"max-full\" type=\"text\" maxlength=\"4\" value=\"abcd\">
        <input id=\"hex-keydown\" type=\"text\">
        <input id=\"masked-digits\" type=\"text\">
        <input id=\"num-sci\" type=\"number\">
      </form>
    `;
    globalThis.constrainedLog = {
      'max-over': { keydowns: [] },
      'max-full': { keydowns: [] },
      'hex-keydown': { keydowns: [], prevented: [] },
      'masked-digits': { keydowns: [] },
      'num-sci': { keydowns: [] },
    };
    const hexEl = document.getElementById('hex-keydown');
    hexEl.addEventListener('keydown', (e) => {
      if (e.key.length === 1 && !/^[0-9a-f]$/i.test(e.key)) {
        globalThis.constrainedLog['hex-keydown'].prevented.push(e.key);
        e.preventDefault();
      }
    });
    const maskedEl = document.getElementById('masked-digits');
    maskedEl.addEventListener('input', () => {
      const digits = maskedEl.value.replace(/\\D/g, '').slice(0, 16);
      const groups = digits.match(/.{1,4}/g);
      maskedEl.value = groups ? groups.join('-') : '';
    });
    for (const id of Object.keys(globalThis.constrainedLog)) {
      const el = document.getElementById(id);
      el.addEventListener('keydown', (e) => {
        globalThis.constrainedLog[id].keydowns.push(e.key);
      });
    }
}";

/// Under `stealth.human_input`, `locator.press_sequentially` never sends a
/// blind `Backspace` that deletes valid prior text when a slipped character is
/// rejected or stripped by `maxlength`, a `keydown` filter, or a formatted and
/// length-capped `input` mask, and self-disarms so an immediate raw
/// `page.keyboard.press("Backspace")` works normally (ADR 0035, #1022).
///
/// Covers: `story:8-44`, `operation:locator.press_sequentially`, `setting:stealth.human_input`
#[test]
fn stealth_press_sequentially_slip_guard_preserves_maxlength_and_filtered_masked_inputs() {
    let gate = RecordingGate::new();
    let mut settings = stealth_settings(true);
    settings.insert("timeout".to_owned(), json!({ "action": 1500 }));
    with_handler_page(&gate, settings, async |program| {
        program.goto(HISTORY, "/").await;
        program
            .on_page(
                "page.evaluate",
                json!({ "function": SLIP_GUARD_CONSTRAINED_PAGE }),
            )
            .await;
        let page = program.page.clone();

        // 1. `maxlength="6"` typed past capacity: slips after char 6 are
        //    rejected by `maxlength` and must never delete valid prefix chars.
        let max_over_text =
            "abcdef1234567890ghijklmnopqrstuvwxyz1234567890abcdefghijklmnopqrstuvwxyz0987654321";
        let reply = program
            .call(
                "locator.press_sequentially",
                &json!({
                    "locator": { "page_id": page, "selector": "#max-over" },
                    "text": max_over_text,
                }),
            )
            .await;
        assert!(reply.get("result").is_some(), "#max-over: {reply}");

        // 2. Already-full `maxlength="4"` input with caret at the end (`"abcd|"`):
        //    rejected slips must leave `"abcd"` completely untouched with zero
        //    `Backspace`s, AND an immediate raw `page.keyboard.press("Backspace")`
        //    right afterwards must delete `'d'` (`"abc"`), proving the slip guard
        //    self-disarmed.
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => { const el = document.getElementById('max-full'); el.focus(); el.setSelectionRange(4, 4); }"
                }),
            )
            .await;
        let max_full_text = "thequickbrownfoxjumpsoverthelazydog42thequickbrownfoxjumpsoverthelazydog42abcdefghij1234567890";
        let reply = program
            .call(
                "locator.press_sequentially",
                &json!({
                    "locator": { "page_id": page, "selector": "#max-full" },
                    "text": max_full_text,
                }),
            )
            .await;
        assert!(reply.get("result").is_some(), "#max-full: {reply}");
        let max_full_before_kb = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({ value: document.getElementById('max-full').value, keydowns: [...globalThis.constrainedLog['max-full'].keydowns] })"
                }),
            )
            .await;
        assert_eq!(
            max_full_before_kb["result"]["value"]["value"],
            json!("abcd"),
            "#max-full before keyboard.press: {max_full_before_kb}"
        );
        let kb_bs = program
            .call(
                "page.keyboard.press",
                &json!({ "page_id": page, "key": "Backspace" }),
            )
            .await;
        assert!(kb_bs.get("result").is_some(), "keyboard Backspace: {kb_bs}");
        let max_full_after_kb = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => document.getElementById('max-full').value" }),
            )
            .await;
        assert_eq!(
            max_full_after_kb["result"]["value"],
            json!("abc"),
            "explicit page.keyboard.press('Backspace') after press_sequentially must not be swallowed"
        );

        // 3. `keydown`-filtered hex-only input: slips onto non-hex neighbours
        //    are prevented by `keydown` and must never trigger `Backspace`.
        let hex_text = "cafebabeabcdefdeadbeefcafebabeabcdefdeadbeefcafebabeabcdefdeadbeef0123456789abcdefdeadbeefcafebabe";
        let reply = program
            .call(
                "locator.press_sequentially",
                &json!({
                    "locator": { "page_id": page, "selector": "#hex-keydown" },
                    "text": hex_text,
                }),
            )
            .await;
        assert!(reply.get("result").is_some(), "#hex-keydown: {reply}");

        // 4. `input`-filtered + formatted + 16-digit-capped mask: extra digits
        //    and letters stripped by `input` must never corrupt the 16 digits.
        let masked_text = "1234567890123456abcdefghijklmnopqrstuvwxyz78901234";
        let reply = program
            .call(
                "locator.press_sequentially",
                &json!({
                    "locator": { "page_id": page, "selector": "#masked-digits" },
                    "text": masked_text,
                }),
            )
            .await;
        assert!(reply.get("result").is_some(), "#masked-digits: {reply}");

        let observed = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({
                        maxOver: document.getElementById('max-over').value,
                        hex: document.getElementById('hex-keydown').value,
                        masked: document.getElementById('masked-digits').value,
                        log: globalThis.constrainedLog,
                    })"
                }),
            )
            .await;
        let state = &observed["result"]["value"];
        assert_eq!(state["maxOver"], json!("abcdef"), "{state}");
        let max_full_downs = max_full_before_kb["result"]["value"]["keydowns"]
            .as_array()
            .expect("max-full keydowns");
        assert!(
            max_full_downs.len() > max_full_text.len(),
            "expected slip keydown(s) on #max-full: {max_full_downs:?}"
        );
        assert!(
            !max_full_downs.iter().any(|k| k == "Backspace"),
            "rejected slips on full maxlength must emit zero Backspaces: {max_full_downs:?}"
        );

        assert_eq!(state["hex"], json!(hex_text), "{state}");
        let hex_prevented = state["log"]["hex-keydown"]["prevented"]
            .as_array()
            .expect("hex prevented keydowns");
        assert!(
            !hex_prevented.is_empty(),
            "expected at least one non-hex slip prevented by keydown filter: {state}"
        );

        assert_eq!(state["masked"], json!("1234-5678-9012-3456"), "{state}");
    });
}

/// Under `stealth.human_input`, `locator.press_sequentially` on
/// `<input type="number">` scientific notation (`"8e1"` / `"4e2"`) suppresses
/// blind `Backspace` when `'e'` slips to a rejected neighbouring letter
/// (`w`/`s`/`d`/`r`/`z`) so the leading digit is never deleted (ADR 0035,
/// #1022).
///
/// Covers: `story:8-44`, `operation:locator.press_sequentially`, `setting:stealth.human_input`
#[test]
fn stealth_press_sequentially_slip_guard_preserves_number_scientific_notation() {
    let gate = RecordingGate::new();
    let mut settings = stealth_settings(true);
    settings.insert("timeout".to_owned(), json!({ "action": 500 }));
    with_handler_page(&gate, settings, async |program| {
        program.goto(HISTORY, "/").await;
        program
            .on_page(
                "page.evaluate",
                json!({ "function": SLIP_GUARD_CONSTRAINED_PAGE }),
            )
            .await;
        let page = program.page.clone();

        let mut saw_e_slip = false;
        let mut slip_traces: Vec<serde_json::Value> = Vec::new();
        for attempt in 0..160usize {
            let expected = if attempt % 2 == 0 { "8e1" } else { "4e2" };
            program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "() => {
                            const el = document.getElementById('num-sci');
                            el.value = '';
                            globalThis.constrainedLog['num-sci'].keydowns = [];
                        }"
                    }),
                )
                .await;
            let reply = program
                .call(
                    "locator.press_sequentially",
                    &json!({
                        "locator": { "page_id": page, "selector": "#num-sci" },
                        "text": expected,
                    }),
                )
                .await;
            assert!(
                reply.get("result").is_some(),
                "#num-sci attempt {attempt} ({expected}): {reply}"
            );
            let check = program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "() => ({
                            value: document.getElementById('num-sci').value,
                            keydowns: globalThis.constrainedLog['num-sci'].keydowns,
                        })"
                    }),
                )
                .await;
            let val = &check["result"]["value"];
            assert_eq!(
                val["value"],
                json!(expected),
                "#num-sci corrupted on attempt {attempt}: {val}"
            );
            let kds = val["keydowns"].as_array().expect("num-sci keydowns");
            if kds.len() > 3 {
                slip_traces
                    .push(json!({ "attempt": attempt, "expected": expected, "keydowns": kds }));
            }
            if kds.iter().any(|k| {
                k.as_str().is_some_and(|s| {
                    s.len() == 1
                        && s.chars().all(|c| c.is_ascii_alphabetic())
                        && !s.eq_ignore_ascii_case("e")
                })
            }) {
                saw_e_slip = true;
                if attempt >= 1 {
                    break;
                }
            }
        }
        assert!(
            saw_e_slip,
            "expected at least one deterministic 'e' slip on <input type=\"number\"> across trials; slip_traces={slip_traces:?}"
        );
    });
}

/// Under `stealth.human_input`, suppressed slip `Backspace` `keydown` and
/// `keyup` events are intercepted via `GUARD_MARKER`'s early `window` capture
/// hook before any page `window` capture listener can observe them, and the
/// hook disarms cleanly afterwards so raw `page.keyboard.press("Backspace")`
/// reaches page `window` capture listeners normally (ADR 0035, #1022).
///
/// Covers: `story:8-44`, `operation:locator.press_sequentially`, `setting:stealth.human_input`
#[test]
fn stealth_press_sequentially_slip_guard_blocks_suppressed_backspace_before_window_capture() {
    let gate = RecordingGate::new();
    let mut settings = stealth_settings(true);
    settings.insert("timeout".to_owned(), json!({ "action": 1500 }));
    with_handler_page(&gate, settings, async |program| {
        program.goto(HISTORY, "/").await;
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = `
                          <form id=\"cap-form\">
                            <input id=\"cap-full\" type=\"text\" maxlength=\"4\" value=\"abcd\">
                            <input id=\"cap-only-a\" type=\"text\">
                          </form>
                        `;
                        globalThis.winCap = { downs: [], ups: [], prevented: [] };
                        window.addEventListener('keydown', (e) => {
                          globalThis.winCap.downs.push(e.key);
                        }, true);
                        window.addEventListener('keyup', (e) => {
                          globalThis.winCap.ups.push(e.key);
                        }, true);
                        const onlyA = document.getElementById('cap-only-a');
                        onlyA.addEventListener('keydown', (e) => {
                          if (e.key.length === 1 && e.key !== 'a') {
                            globalThis.winCap.prevented.push(e.key);
                            e.preventDefault();
                          }
                        });
                    }"
                }),
            )
            .await;
        let page = program.page.clone();

        // 1. Full maxlength input: rejected slips must never leak Backspace
        //    keydown or keyup to page `window` capture listeners.
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => { const el = document.getElementById('cap-full'); el.focus(); el.setSelectionRange(4, 4); }"
                }),
            )
            .await;
        let text = "thequickbrownfoxjumpsoverthelazydog42thequickbrownfoxjumpsoverthelazydog42abcdefghij1234567890";
        let reply = program
            .call(
                "locator.press_sequentially",
                &json!({
                    "locator": { "page_id": page, "selector": "#cap-full" },
                    "text": text,
                }),
            )
            .await;
        assert!(reply.get("result").is_some(), "#cap-full: {reply}");

        let during_full = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({
                        value: document.getElementById('cap-full').value,
                        downs: [...globalThis.winCap.downs],
                        ups: [...globalThis.winCap.ups],
                    })"
                }),
            )
            .await;
        let full_state = &during_full["result"]["value"];
        assert_eq!(full_state["value"], json!("abcd"), "{full_state}");
        let full_downs = full_state["downs"]
            .as_array()
            .expect("window capture downs");
        let full_ups = full_state["ups"].as_array().expect("window capture ups");
        assert!(
            full_downs.len() > text.len(),
            "expected slip keydowns on #cap-full: {full_downs:?}"
        );
        assert!(
            !full_downs.iter().any(|k| k == "Backspace"),
            "suppressed Backspace keydown leaked to page window capture listener: {full_downs:?}"
        );
        assert!(
            !full_ups.iter().any(|k| k == "Backspace"),
            "suppressed Backspace keyup leaked to page window capture listener: {full_ups:?}"
        );

        // Immediately after press_sequentially, explicit raw Backspace must
        // reach window capture listeners and delete 'd' (hook disarmed).
        program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => { globalThis.winCap.downs = []; globalThis.winCap.ups = []; }" }),
            )
            .await;
        let kb = program
            .call(
                "page.keyboard.press",
                &json!({ "page_id": page, "key": "Backspace" }),
            )
            .await;
        assert!(kb.get("result").is_some(), "keyboard Backspace: {kb}");
        let after_kb = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({
                        value: document.getElementById('cap-full').value,
                        downs: [...globalThis.winCap.downs],
                        ups: [...globalThis.winCap.ups],
                    })"
                }),
            )
            .await;
        assert_eq!(
            after_kb["result"]["value"],
            json!({
                "value": "abc",
                "downs": ["Backspace"],
                "ups": ["Backspace"],
            }),
            "post-typing raw Backspace must reach window capture listeners normally"
        );

        // 2. keydown-filtered input accepting only 'a': every slip ('q','w','s','z')
        //    is prevented by the page listener and its Backspace must never
        //    leak to page window capture listeners.
        program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => { globalThis.winCap = { downs: [], ups: [], prevented: [] }; }" }),
            )
            .await;
        let only_a_text = "a".repeat(90);
        let reply = program
            .call(
                "locator.press_sequentially",
                &json!({
                    "locator": { "page_id": page, "selector": "#cap-only-a" },
                    "text": only_a_text,
                }),
            )
            .await;
        assert!(reply.get("result").is_some(), "#cap-only-a: {reply}");
        let only_a_state = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({
                        value: document.getElementById('cap-only-a').value,
                        downs: [...globalThis.winCap.downs],
                        ups: [...globalThis.winCap.ups],
                        prevented: [...globalThis.winCap.prevented],
                    })"
                }),
            )
            .await;
        let only_a = &only_a_state["result"]["value"];
        assert_eq!(only_a["value"], json!(only_a_text), "{only_a}");
        assert!(
            !only_a["prevented"]
                .as_array()
                .expect("prevented")
                .is_empty(),
            "expected at least one prevented non-'a' slip: {only_a}"
        );
        assert!(
            !only_a["downs"]
                .as_array()
                .expect("downs")
                .iter()
                .any(|k| k == "Backspace"),
            "suppressed Backspace keydown leaked to window capture on filtered input: {only_a}"
        );
        assert!(
            !only_a["ups"]
                .as_array()
                .expect("ups")
                .iter()
                .any(|k| k == "Backspace"),
            "suppressed Backspace keyup leaked to window capture on filtered input: {only_a}"
        );
    });
}

/// Under `stealth.human_input`, `locator.press_sequentially` still allows the
/// corrective `Backspace` when a slip mutates selected text on
/// `<input type="number">` or `<input type="email">` (where
/// `selectionStart`/`selectionEnd` are unsupported) even when the slipped
/// character equals the previously selected value, and when a slip advances the
/// caret on a fixed-width overwrite mask (`"00:00"`) while keeping the
/// displayed value identical (`!hasSel` with `selStart` change), while still
/// suppressing rejected trailing slips once the mask is full (ADR 0035, #1022).
///
/// Covers: `story:8-44`, `operation:locator.press_sequentially`, `setting:stealth.human_input`
#[test]
fn stealth_press_sequentially_slip_guard_handles_selected_number_email_and_overwrite_mask() {
    let gate = RecordingGate::new();
    let mut settings = stealth_settings(true);
    settings.insert("timeout".to_owned(), json!({ "action": 500 }));
    with_handler_page(&gate, settings, async |program| {
        program.goto(HISTORY, "/").await;
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = `
                          <form id=\"r2b2\">
                            <input id=\"sel-num\" type=\"number\" value=\"2\">
                            <input id=\"sel-email\" type=\"email\" value=\"2\">
                            <input id=\"mask-time\" type=\"text\" value=\"00:00\">
                          </form>
                        `;
                        globalThis.r2b2Log = {
                          'sel-num': [],
                          'sel-email': [],
                          'mask-time': [],
                        };
                        for (const id of Object.keys(globalThis.r2b2Log)) {
                          document.getElementById(id).addEventListener('keydown', (e) => {
                            globalThis.r2b2Log[id].push(e.key);
                          });
                        }
                        const maskTime = document.getElementById('mask-time');
                        const slots = [0, 1, 3, 4];
                        let prevVal = '00:00';
                        let prevPos = 0;
                        maskTime.addEventListener('keydown', (e) => {
                          if (e.key === 'Backspace') {
                            e.preventDefault();
                            const pos = maskTime.selectionStart ?? 0;
                            let prevSlot = -1;
                            for (const s of slots) if (s < pos) prevSlot = s;
                            if (prevSlot >= 0) {
                              const chars = maskTime.value.split('');
                              chars[prevSlot] = '0';
                              maskTime.value = chars.join('');
                              maskTime.setSelectionRange(prevSlot, prevSlot);
                            }
                          } else if (e.key.length === 1) {
                            prevVal = maskTime.value;
                            prevPos = maskTime.selectionStart ?? 0;
                          }
                        });
                        maskTime.addEventListener('input', () => {
                          const raw = maskTime.value;
                          const curPos = maskTime.selectionStart ?? raw.length;
                          if (raw.length > 5 && curPos > 0) {
                            const ch = raw[curPos - 1];
                            const targetSlot = slots.find((s) => s >= prevPos);
                            if (/^[0-9]$/.test(ch) && targetSlot !== undefined) {
                              const chars = prevVal.split('');
                              chars[targetSlot] = ch;
                              maskTime.value = chars.join('');
                              const nextPos = targetSlot === 1 ? 3 : targetSlot + 1;
                              maskTime.setSelectionRange(nextPos, nextPos);
                              return;
                            }
                          }
                          maskTime.value = prevVal;
                          maskTime.setSelectionRange(prevPos, prevPos);
                        });
                    }"
                }),
            )
            .await;
        let page = program.page.clone();

        // 1. Selected `<input type="number" value="2">` typed with `"1"`
        //    ('1' only slips to '2' on QWERTY): slip replaces selected "2"
        //    with "2" (unchanged value, unsupported selectionStart) and MUST
        //    allow Backspace so the result is "1", never "21".
        let mut saw_num_slip = false;
        for attempt in 0..160usize {
            program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "() => {
                            const el = document.getElementById('sel-num');
                            el.value = '2';
                            el.focus();
                            el.select();
                            globalThis.r2b2Log['sel-num'] = [];
                        }"
                    }),
                )
                .await;
            let reply = program
                .call(
                    "locator.press_sequentially",
                    &json!({
                        "locator": { "page_id": page, "selector": "#sel-num" },
                        "text": "1",
                    }),
                )
                .await;
            assert!(reply.get("result").is_some(), "#sel-num {attempt}: {reply}");
            let check = program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "() => ({
                            value: document.getElementById('sel-num').value,
                            keydowns: globalThis.r2b2Log['sel-num'],
                        })"
                    }),
                )
                .await;
            let val = &check["result"]["value"];
            assert_eq!(
                val["value"],
                json!("1"),
                "selected <input type=\"number\"> corrupted on attempt {attempt}: {val}"
            );
            if val["keydowns"]
                .as_array()
                .is_some_and(|kds| kds.first() == Some(&json!("2")))
            {
                saw_num_slip = true;
                break;
            }
        }
        assert!(
            saw_num_slip,
            "expected at least one '1'->'2' slip on selected <input type=\"number\">"
        );

        // 2. Selected `<input type="email" value="2">` typed with `"1@a"`:
        //    when '1' slips to '2', value stays "2" while selection collapses
        //    (selectionStart unsupported) -> Backspace must run so final value
        //    is "1@a", never "21@a".
        let mut saw_email_slip = false;
        for attempt in 0..160usize {
            program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "() => {
                            const el = document.getElementById('sel-email');
                            el.value = '2';
                            el.focus();
                            el.select();
                            globalThis.r2b2Log['sel-email'] = [];
                        }"
                    }),
                )
                .await;
            let reply = program
                .call(
                    "locator.press_sequentially",
                    &json!({
                        "locator": { "page_id": page, "selector": "#sel-email" },
                        "text": "1@a",
                    }),
                )
                .await;
            assert!(
                reply.get("result").is_some(),
                "#sel-email {attempt}: {reply}"
            );
            let check = program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "() => ({
                            value: document.getElementById('sel-email').value,
                            keydowns: globalThis.r2b2Log['sel-email'],
                        })"
                    }),
                )
                .await;
            let val = &check["result"]["value"];
            assert_eq!(
                val["value"],
                json!("1@a"),
                "selected <input type=\"email\"> corrupted on attempt {attempt}: {val}"
            );
            if val["keydowns"]
                .as_array()
                .is_some_and(|kds| kds.first() == Some(&json!("2")))
            {
                saw_email_slip = true;
                break;
            }
        }
        assert!(
            saw_email_slip,
            "expected at least one '1'->'2' slip on selected <input type=\"email\">"
        );

        // 3. Fixed-width overwrite mask `"00:00"` with collapsed caret at 0:
        //    typing `"9999"` causes `'9'` to slip to `'0'`, leaving value
        //    `"00:00"` identical while advancing `selectionStart` by 1.
        //    `Backspace` must run so the mask resolves to `"99:99"`.
        let mut saw_zero_slip = false;
        for attempt in 0..160usize {
            program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "() => {
                            const el = document.getElementById('mask-time');
                            el.value = '00:00';
                            el.focus();
                            el.setSelectionRange(0, 0);
                            globalThis.r2b2Log['mask-time'] = [];
                        }"
                    }),
                )
                .await;
            let reply = program
                .call(
                    "locator.press_sequentially",
                    &json!({
                        "locator": { "page_id": page, "selector": "#mask-time" },
                        "text": "9999",
                    }),
                )
                .await;
            assert!(
                reply.get("result").is_some(),
                "#mask-time {attempt}: {reply}"
            );
            let check = program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "() => ({
                            value: document.getElementById('mask-time').value,
                            keydowns: globalThis.r2b2Log['mask-time'],
                        })"
                    }),
                )
                .await;
            let val = &check["result"]["value"];
            assert_eq!(
                val["value"],
                json!("99:99"),
                "overwrite mask \"00:00\" corrupted on attempt {attempt}: {val}"
            );
            if val["keydowns"]
                .as_array()
                .is_some_and(|kds| kds.iter().any(|k| k == "0"))
            {
                saw_zero_slip = true;
                break;
            }
        }
        assert!(
            saw_zero_slip,
            "expected at least one '9'->'0' slip on overwrite mask \"00:00\""
        );

        // Trailing rejected input on full overwrite mask (`"99:99|"`): neither
        // value nor selectionStart changes, so Backspace stays suppressed.
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        const el = document.getElementById('mask-time');
                        el.value = '99:99';
                        el.focus();
                        el.setSelectionRange(5, 5);
                        globalThis.r2b2Log['mask-time'] = [];
                    }"
                }),
            )
            .await;
        let overflow_text = "999999999999999999999999999999999999999999999999999999999999";
        let reply = program
            .call(
                "locator.press_sequentially",
                &json!({
                    "locator": { "page_id": page, "selector": "#mask-time" },
                    "text": overflow_text,
                }),
            )
            .await;
        assert!(
            reply.get("result").is_some(),
            "#mask-time overflow: {reply}"
        );
        let overflow = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({
                        value: document.getElementById('mask-time').value,
                        keydowns: globalThis.r2b2Log['mask-time'],
                    })"
                }),
            )
            .await;
        let ov = &overflow["result"]["value"];
        assert_eq!(ov["value"], json!("99:99"), "{ov}");
        let ov_kds = ov["keydowns"].as_array().expect("overflow keydowns");
        assert!(
            ov_kds.len() > overflow_text.len(),
            "expected slip keydowns on full overwrite mask: {ov}"
        );
        assert!(
            !ov_kds.iter().any(|k| k == "Backspace"),
            "rejected slips on full overwrite mask must suppress Backspace: {ov}"
        );
    });
}

/// Drives one E2 `beforeinput`-only sliding-expiry check against `id` using
/// virtual timers + real Chromium trusted `page.keyboard.insert_text` and
/// `page.keyboard.press` calls (zero wall sleeps, zero `performance.now()`
/// checks; Spec #1022 AC #3).
async fn assert_beforeinput_keeps_slip_guard_armed_past_10s(
    program: &mut crate::handler_page::Program,
    page: &str,
    id: &str,
    expected_value: &str,
) {
    program
        .on_page(
            "page.evaluate",
            json!({
                "function": "(id) => {
                    const el = document.getElementById(id);
                    el.focus();
                    if (el.type === 'text') el.setSelectionRange(el.value.length, el.value.length);
                    globalThis.__log = { downs: [], ups: [], beforeinputs: 0, inputs: 0 };
                    globalThis.__vt.reset();
                    globalThis.armSlipGuard({ slip_indices: [0] }, { state: 'focused' });
                }",
                "arg": id,
            }),
        )
        .await;

    // 18 s of virtual time with only rejected trusted `beforeinput` events
    // (zero `keydown`, zero `input`).
    for _ in 0..3 {
        program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => globalThis.__vt.advance(6000)" }),
            )
            .await;
        let ins = program
            .call(
                "page.keyboard.insert_text",
                &json!({ "page_id": page, "text": "é" }),
            )
            .await;
        assert!(ins.get("result").is_some(), "{id} insert_text: {ins}");
    }

    let pre_slip = program
        .on_page(
            "page.evaluate",
            json!({
                "function": "() => ({
                    armed: Boolean(globalThis[Symbol.for('goodfetch.guard.arm')]),
                    beforeinputs: globalThis.__log.beforeinputs,
                    inputs: globalThis.__log.inputs,
                    downs: globalThis.__log.downs.length,
                })"
            }),
        )
        .await;
    let pre = &pre_slip["result"]["value"];
    assert_eq!(
        pre["armed"],
        json!(true),
        "{id} disarmed before slip: {pre}"
    );
    assert!(
        pre["beforeinputs"].as_u64().unwrap_or(0) >= 3,
        "{id} expected trusted beforeinput events: {pre}"
    );
    assert_eq!(
        pre["inputs"],
        json!(0),
        "{id} must fire zero input events so beforeinput alone resets expiry: {pre}"
    );
    assert_eq!(
        pre["downs"],
        json!(0),
        "{id} must fire zero keydowns during insert_text prefix: {pre}"
    );

    // Slip + Backspace after 18 s virtual time: Backspace must stay suppressed
    // and guard must self-disarm cleanly after keyup.
    let slip = program
        .call(
            "page.keyboard.press",
            &json!({ "page_id": page, "key": "w" }),
        )
        .await;
    assert!(slip.get("result").is_some(), "{id} slip w: {slip}");
    let bs = program
        .call(
            "page.keyboard.press",
            &json!({ "page_id": page, "key": "Backspace" }),
        )
        .await;
    assert!(bs.get("result").is_some(), "{id} Backspace: {bs}");

    let post = program
        .on_page(
            "page.evaluate",
            json!({
                "function": "(id) => ({
                    value: document.getElementById(id).value,
                    downs: globalThis.__log.downs,
                    ups: globalThis.__log.ups,
                    armed: Boolean(globalThis[Symbol.for('goodfetch.guard.arm')]),
                    hookActive: Boolean(globalThis[Symbol.for('goodfetch.guard.hook')]?.active),
                })",
                "arg": id,
            }),
        )
        .await;
    let state = &post["result"]["value"];
    assert_eq!(state["value"], json!(expected_value), "{id}: {state}");
    assert!(
        !state["downs"]
            .as_array()
            .expect("downs")
            .iter()
            .any(|k| k == "Backspace"),
        "{id} leaked Backspace keydown after 18 s beforeinput activity: {state}"
    );
    assert!(
        !state["ups"]
            .as_array()
            .expect("ups")
            .iter()
            .any(|k| k == "Backspace"),
        "{id} leaked Backspace keyup after 18 s beforeinput activity: {state}"
    );
    assert_eq!(state["armed"], json!(false), "{id} must disarm: {state}");
    assert_eq!(
        state["hookActive"],
        json!(false),
        "{id} hook.active must clear: {state}"
    );
}

/// Deterministic zero-sleep proof of verbatim production `GUARD_MARKER` +
/// `SLIP_GUARD` against real Chromium trusted CDP keyboard/`insert_text` events
/// and a page-local virtual timer queue (zero production seams, zero real
/// sleeps, zero `performance.now()` checks; Spec #1022 AC #3):
/// - E1: `keydown`-only activity keeps the 10 s sliding timer alive past 18 s.
/// - E2: `beforeinput`-only activity (`maxlength`, `type="number"`,
///   `beforeinput.preventDefault()`) keeps the timer alive past 18 s (B2).
/// - E3: `input`-only activity (`Input.insertText`) keeps the timer alive past 18 s.
/// - E4: Exact 10,000 ms inactivity expiry (`9999` armed -> `10000` disarmed).
/// - E5: Untrusted synthetic `keydown`/`keyup`/`beforeinput`/`input`/
///   `composition*`/`blur` never reset expiry or disarm (S17).
/// - E6: `cur > lastBs` while `swallowUp === true` never disarms prematurely
///   or leaks `Backspace` `keyup` (S19).
/// - E7: Silent `target.remove()` without `blur` suppresses dangling
///   `Backspace` and disarms cleanly (S20).
/// - E8: Early `window` capture `blur` beats page `window` capture
///   `stopPropagation()`, disarms on `<body contenteditable>`, ignores
///   `window` blur, and the no-hook `window` capture fallback beats `document`
///   capture revert listeners and tears down cleanly (S3, S4, S21).
///
/// Covers: `story:8-44`, `operation:page.keyboard.press`, `operation:page.keyboard.down`, `operation:page.keyboard.up`, `operation:page.keyboard.insert_text`
#[test]
fn stealth_slip_guard_sliding_expiry_and_lifecycle_deterministic() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(HISTORY, "/").await;
        let page = program.page.clone();

        // Install a deterministic page-local virtual timer queue, then evaluate
        // verbatim production `GUARD_MARKER` and `SLIP_GUARD`, then register
        // page listeners AFTER `GUARD_MARKER` (mirroring real document startup).
        let setup_script = format!(
            "() => {{
                let now = 0;
                let nextId = 1;
                const timers = new Map();
                window.setTimeout = (fn, ms = 0) => {{
                    const id = nextId++;
                    timers.set(id, {{ at: now + Math.max(0, Number(ms) || 0), fn }});
                    return id;
                }};
                window.clearTimeout = (id) => {{
                    timers.delete(id);
                }};
                globalThis.__vt = {{
                    reset() {{
                        timers.clear();
                        now = 0;
                    }},
                    advance(ms) {{
                        const target = now + ms;
                        while (true) {{
                            let bestId = null;
                            let best = null;
                            for (const [id, entry] of timers.entries()) {{
                                if (entry.at <= target && (best === null || entry.at < best.at)) {{
                                    bestId = id;
                                    best = entry;
                                }}
                            }}
                            if (best === null) break;
                            timers.delete(bestId);
                            now = best.at;
                            best.fn();
                        }}
                        now = target;
                    }},
                    pending() {{ return timers.size; }},
                }};
                {GUARD_MARKER}
                {SLIP_GUARD}
                globalThis.armSlipGuard = armSlipGuard;
                document.body.innerHTML = `
                  <input id=\"e-max\" type=\"text\" maxlength=\"4\" value=\"abcd\">
                  <input id=\"e-num\" type=\"number\" value=\"12\">
                  <input id=\"e-bi\" type=\"text\" value=\"ab\">
                  <input id=\"e-in\" type=\"text\" value=\"\">
                  <input id=\"e-det\" type=\"text\" value=\"ab\">
                  <input id=\"e-blur\" type=\"text\" value=\"xy\">
                  <input id=\"e-fb\" type=\"email\" value=\"ab\">
                `;
                globalThis.__log = {{ downs: [], ups: [], beforeinputs: 0, inputs: 0 }};
                window.addEventListener('keydown', (e) => {{
                    globalThis.__log.downs.push(e.key);
                }}, true);
                window.addEventListener('keyup', (e) => {{
                    globalThis.__log.ups.push(e.key);
                }}, true);
                window.addEventListener('beforeinput', (e) => {{
                    if (e.isTrusted) globalThis.__log.beforeinputs += 1;
                }}, true);
                window.addEventListener('input', (e) => {{
                    if (e.isTrusted) globalThis.__log.inputs += 1;
                }}, true);
                document.getElementById('e-bi').addEventListener('beforeinput', (e) => {{
                    e.preventDefault();
                }});
                document.getElementById('e-in').addEventListener('keydown', (e) => {{
                    if (e.key === 'w') e.preventDefault();
                }});
                return true;
            }}"
        );
        let installed = program
            .on_page("page.evaluate", json!({ "function": setup_script }))
            .await;
        assert_eq!(installed["result"]["value"], json!(true), "{installed}");

        // E1: keydown-only activity keeps guard armed past 18 s with zero input events.
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        const el = document.getElementById('e-max');
                        el.value = 'abcd';
                        el.focus();
                        el.setSelectionRange(4, 4);
                        globalThis.__log = { downs: [], ups: [], beforeinputs: 0, inputs: 0 };
                        globalThis.__vt.reset();
                        globalThis.armSlipGuard({ slip_indices: [2] }, { state: 'focused' });
                    }"
                }),
            )
            .await;
        let e1_keys = ["a", "a", "q", "Backspace"];
        for key in e1_keys {
            if key != "Backspace" {
                program
                    .on_page(
                        "page.evaluate",
                        json!({ "function": "() => globalThis.__vt.advance(6000)" }),
                    )
                    .await;
            }
            let r = program
                .call(
                    "page.keyboard.press",
                    &json!({ "page_id": page, "key": key }),
                )
                .await;
            assert!(r.get("result").is_some(), "E1 {key}: {r}");
        }
        let e1 = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({
                        value: document.getElementById('e-max').value,
                        inputs: globalThis.__log.inputs,
                        downs: globalThis.__log.downs,
                        ups: globalThis.__log.ups,
                        armed: Boolean(globalThis[Symbol.for('goodfetch.guard.arm')]),
                        hookActive: Boolean(globalThis[Symbol.for('goodfetch.guard.hook')]?.active),
                    })"
                }),
            )
            .await;
        let e1_val = &e1["result"]["value"];
        assert_eq!(e1_val["value"], json!("abcd"), "E1: {e1_val}");
        assert_eq!(e1_val["inputs"], json!(0), "E1: {e1_val}");
        assert!(
            !e1_val["downs"]
                .as_array()
                .expect("E1 downs")
                .iter()
                .any(|k| k == "Backspace"),
            "E1 leaked Backspace keydown: {e1_val}"
        );
        assert!(
            !e1_val["ups"]
                .as_array()
                .expect("E1 ups")
                .iter()
                .any(|k| k == "Backspace"),
            "E1 leaked Backspace keyup: {e1_val}"
        );
        assert_eq!(e1_val["armed"], json!(false), "E1 must disarm: {e1_val}");
        assert_eq!(e1_val["hookActive"], json!(false), "E1 hook: {e1_val}");

        // E2: beforeinput-only past 18 s on full maxlength, type="number", and beforeinput.preventDefault().
        assert_beforeinput_keeps_slip_guard_armed_past_10s(program, &page, "e-max", "abcd").await;
        assert_beforeinput_keeps_slip_guard_armed_past_10s(program, &page, "e-num", "12").await;
        assert_beforeinput_keeps_slip_guard_armed_past_10s(program, &page, "e-bi", "ab").await;

        // E3: input-only past 18 s via Input.insertText (zero keydowns), then rejected slip.
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        const el = document.getElementById('e-in');
                        el.value = '';
                        el.focus();
                        globalThis.__log = { downs: [], ups: [], beforeinputs: 0, inputs: 0 };
                        globalThis.__vt.reset();
                        globalThis.armSlipGuard({ slip_indices: [0] }, { state: 'focused' });
                    }"
                }),
            )
            .await;
        for _ in 0..3 {
            program
                .on_page(
                    "page.evaluate",
                    json!({ "function": "() => globalThis.__vt.advance(6000)" }),
                )
                .await;
            let r = program
                .call(
                    "page.keyboard.insert_text",
                    &json!({ "page_id": page, "text": "é" }),
                )
                .await;
            assert!(r.get("result").is_some(), "E3 insert_text: {r}");
        }
        let e3_keys = ["w", "Backspace"];
        for key in e3_keys {
            let r = program
                .call(
                    "page.keyboard.press",
                    &json!({ "page_id": page, "key": key }),
                )
                .await;
            assert!(r.get("result").is_some(), "E3 {key}: {r}");
        }
        let e3 = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({
                        value: document.getElementById('e-in').value,
                        inputs: globalThis.__log.inputs,
                        downs: globalThis.__log.downs,
                        ups: globalThis.__log.ups,
                        armed: Boolean(globalThis[Symbol.for('goodfetch.guard.arm')]),
                    })"
                }),
            )
            .await;
        let e3_val = &e3["result"]["value"];
        assert_eq!(e3_val["value"], json!("ééé"), "E3: {e3_val}");
        assert!(
            e3_val["inputs"].as_u64().unwrap_or(0) >= 3,
            "E3 expected input events: {e3_val}"
        );
        assert!(
            !e3_val["downs"]
                .as_array()
                .expect("E3 downs")
                .iter()
                .any(|k| k == "Backspace"),
            "E3 leaked Backspace: {e3_val}"
        );
        assert_eq!(e3_val["armed"], json!(false), "E3 must disarm: {e3_val}");

        // E4: Exact 10,000 ms inactivity expiry (9999 armed -> +1 ms disarmed).
        let e4 = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        const el = document.getElementById('e-max');
                        el.value = 'abcd';
                        el.focus();
                        el.setSelectionRange(4, 4);
                        globalThis.__vt.reset();
                        globalThis.armSlipGuard({ slip_indices: [0] }, { state: 'focused' });
                        globalThis.__vt.advance(9999);
                        const at9999 = Boolean(globalThis[Symbol.for('goodfetch.guard.arm')]);
                        globalThis.__vt.advance(1);
                        const at10000 = Boolean(globalThis[Symbol.for('goodfetch.guard.arm')]);
                        const hookActive = Boolean(globalThis[Symbol.for('goodfetch.guard.hook')]?.active);
                        return { at9999, at10000, hookActive };
                    }"
                }),
            )
            .await;
        assert_eq!(
            e4["result"]["value"],
            json!({ "at9999": true, "at10000": false, "hookActive": false }),
            "E4 exact 10,000 ms expiry"
        );
        let raw_bs = program
            .call(
                "page.keyboard.press",
                &json!({ "page_id": page, "key": "Backspace" }),
            )
            .await;
        assert!(raw_bs.get("result").is_some(), "E4 raw Backspace: {raw_bs}");
        let e4_after = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => document.getElementById('e-max').value" }),
            )
            .await;
        assert_eq!(e4_after["result"]["value"], json!("abc"));

        // E5: Untrusted synthetic events never reset expiry or disarm (S17).
        let e5 = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        const el = document.getElementById('e-max');
                        el.value = 'abcd';
                        el.focus();
                        el.setSelectionRange(4, 4);
                        globalThis.__vt.reset();
                        globalThis.armSlipGuard({ slip_indices: [0] }, { state: 'focused' });
                        globalThis.__vt.advance(6000);
                        el.dispatchEvent(new KeyboardEvent('keydown', { key: 'a', bubbles: true }));
                        el.dispatchEvent(new KeyboardEvent('keyup', { key: 'a', bubbles: true }));
                        el.dispatchEvent(new InputEvent('beforeinput', { data: 'a', bubbles: true }));
                        el.dispatchEvent(new InputEvent('input', { data: 'a', bubbles: true }));
                        el.dispatchEvent(new CompositionEvent('compositionstart', { bubbles: true }));
                        el.dispatchEvent(new CompositionEvent('compositionupdate', { data: 'a', bubbles: true }));
                        el.dispatchEvent(new CompositionEvent('compositionend', { data: 'a', bubbles: true }));
                        el.dispatchEvent(new FocusEvent('blur'));
                        const afterSynthetic = Boolean(globalThis[Symbol.for('goodfetch.guard.arm')]);
                        globalThis.__vt.advance(4000);
                        const at10000 = Boolean(globalThis[Symbol.for('goodfetch.guard.arm')]);
                        return { afterSynthetic, at10000 };
                    }"
                }),
            )
            .await;
        assert_eq!(
            e5["result"]["value"],
            json!({ "afterSynthetic": true, "at10000": false }),
            "E5 untrusted events must neither disarm nor reset expiry"
        );

        // E6: cur > lastBs while swallowUp === true never disarms prematurely
        // or leaks Backspace keyup (S19).
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        const el = document.getElementById('e-max');
                        el.value = 'abcd';
                        el.focus();
                        el.setSelectionRange(4, 4);
                        globalThis.__log = { downs: [], ups: [], beforeinputs: 0, inputs: 0 };
                        globalThis.__vt.reset();
                        globalThis.armSlipGuard({ slip_indices: [0] }, { state: 'focused' });
                    }"
                }),
            )
            .await;
        let r1 = program
            .call(
                "page.keyboard.press",
                &json!({ "page_id": page, "key": "q" }),
            )
            .await;
        let r2 = program
            .call(
                "page.keyboard.down",
                &json!({ "page_id": page, "key": "Backspace" }),
            )
            .await;
        let r3 = program
            .call(
                "page.keyboard.press",
                &json!({ "page_id": page, "key": "a" }),
            )
            .await;
        let mid_e6 = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => Boolean(globalThis[Symbol.for('goodfetch.guard.arm')])" }),
            )
            .await;
        let r4 = program
            .call(
                "page.keyboard.up",
                &json!({ "page_id": page, "key": "Backspace" }),
            )
            .await;
        assert!(
            r1.get("result").is_some()
                && r2.get("result").is_some()
                && r3.get("result").is_some()
                && r4.get("result").is_some(),
            "E6 calls failed: {r1} {r2} {r3} {r4}"
        );
        assert_eq!(
            mid_e6["result"]["value"],
            json!(true),
            "E6 must remain armed until suppressed Backspace keyup completes"
        );
        let e6 = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({
                        value: document.getElementById('e-max').value,
                        downs: globalThis.__log.downs,
                        ups: globalThis.__log.ups,
                        armed: Boolean(globalThis[Symbol.for('goodfetch.guard.arm')]),
                        hookActive: Boolean(globalThis[Symbol.for('goodfetch.guard.hook')]?.active),
                    })"
                }),
            )
            .await;
        let e6_val = &e6["result"]["value"];
        assert_eq!(e6_val["value"], json!("abcd"), "E6: {e6_val}");
        assert!(
            !e6_val["downs"]
                .as_array()
                .expect("E6 downs")
                .iter()
                .any(|k| k == "Backspace"),
            "E6 leaked Backspace keydown: {e6_val}"
        );
        assert!(
            !e6_val["ups"]
                .as_array()
                .expect("E6 ups")
                .iter()
                .any(|k| k == "Backspace"),
            "E6 leaked Backspace keyup after cur > lastBs: {e6_val}"
        );
        assert_eq!(e6_val["armed"], json!(false), "E6 must disarm: {e6_val}");
        assert_eq!(e6_val["hookActive"], json!(false), "E6 hook: {e6_val}");

        // E7: Silent detach via target.remove() suppresses dangling Backspace
        // without leaking onto document.body and disarms cleanly (S20).
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        const el = document.getElementById('e-det');
                        el.focus();
                        el.setSelectionRange(2, 2);
                        globalThis.__log = { downs: [], ups: [], beforeinputs: 0, inputs: 0 };
                        globalThis.__vt.reset();
                        globalThis.armSlipGuard({ slip_indices: [0] }, { state: 'focused' });
                    }"
                }),
            )
            .await;
        let _ = program
            .call(
                "page.keyboard.press",
                &json!({ "page_id": page, "key": "q" }),
            )
            .await;
        program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => document.getElementById('e-det').remove()" }),
            )
            .await;
        let _ = program
            .call(
                "page.keyboard.press",
                &json!({ "page_id": page, "key": "Backspace" }),
            )
            .await;
        let e7 = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({
                        downs: globalThis.__log.downs,
                        ups: globalThis.__log.ups,
                        armed: Boolean(globalThis[Symbol.for('goodfetch.guard.arm')]),
                        hookActive: Boolean(globalThis[Symbol.for('goodfetch.guard.hook')]?.active),
                    })"
                }),
            )
            .await;
        let e7_val = &e7["result"]["value"];
        assert!(
            !e7_val["downs"]
                .as_array()
                .expect("E7 downs")
                .iter()
                .any(|k| k == "Backspace"),
            "E7 leaked Backspace keydown after silent detach: {e7_val}"
        );
        assert!(
            !e7_val["ups"]
                .as_array()
                .expect("E7 ups")
                .iter()
                .any(|k| k == "Backspace"),
            "E7 leaked Backspace keyup after silent detach: {e7_val}"
        );
        assert_eq!(e7_val["armed"], json!(false), "E7 must disarm: {e7_val}");
        assert_eq!(e7_val["hookActive"], json!(false), "E7 hook: {e7_val}");

        // E8: Early blur beats page capture stopPropagation(), disarms on
        // `<body contenteditable>`, idempotent double-disarm, AND no-hook
        // `window` capture fallback beats `document` capture revert listeners (S3, S4, S21).
        let e8_blur = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        const blurStopper = (e) => e.stopPropagation();
                        window.addEventListener('blur', blurStopper, true);
                        const el = document.getElementById('e-blur');
                        el.focus();
                        globalThis.__vt.reset();
                        globalThis.armSlipGuard({ slip_indices: [0] }, { state: 'focused' });
                        const armRef = globalThis[Symbol.for('goodfetch.guard.arm')];
                        el.blur();
                        const afterElBlur = Boolean(globalThis[Symbol.for('goodfetch.guard.arm')]);
                        armRef.disarm();
                        const afterDoubleDisarm = Boolean(globalThis[Symbol.for('goodfetch.guard.arm')]);

                        document.body.contentEditable = 'true';
                        document.body.focus();
                        globalThis.armSlipGuard({ slip_indices: [0] }, { state: 'focused' });
                        document.body.blur();
                        const afterBodyBlur = Boolean(globalThis[Symbol.for('goodfetch.guard.arm')]);
                        document.body.contentEditable = 'inherit';
                        window.removeEventListener('blur', blurStopper, true);
                        return { afterElBlur, afterDoubleDisarm, afterBodyBlur };
                    }"
                }),
            )
            .await;
        assert_eq!(
            e8_blur["result"]["value"],
            json!({ "afterElBlur": false, "afterDoubleDisarm": false, "afterBodyBlur": false }),
            "E8 early blur + body contenteditable + idempotent disarm"
        );

        // S4 fallback (absent GUARD_MARKER hook): attaches all 8 events on
        // `window` capture, still beating a `document` capture revert listener
        // on `<input type="email">`.
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        delete globalThis[Symbol.for('goodfetch.guard.hook')];
                        const fb = document.getElementById('e-fb');
                        fb.value = 'ab';
                        document.addEventListener('input', (e) => {
                            if (e.target === fb) fb.value = 'ab';
                        }, true);
                        fb.focus();
                        globalThis.__log = { downs: [], ups: [], beforeinputs: 0, inputs: 0 };
                        globalThis.__vt.reset();
                        globalThis.armSlipGuard({ slip_indices: [0] }, { state: 'focused' });
                    }"
                }),
            )
            .await;
        let _ = program
            .call(
                "page.keyboard.press",
                &json!({ "page_id": page, "key": "q" }),
            )
            .await;
        let _ = program
            .call(
                "page.keyboard.press",
                &json!({ "page_id": page, "key": "Backspace" }),
            )
            .await;
        let e8_fb = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({
                        value: document.getElementById('e-fb').value,
                        armed: Boolean(globalThis[Symbol.for('goodfetch.guard.arm')]),
                        pendingTimers: globalThis.__vt.pending(),
                    })"
                }),
            )
            .await;
        assert_eq!(
            e8_fb["result"]["value"],
            json!({ "value": "ab", "armed": false, "pendingTimers": 0 }),
            "S4 fallback must suppress reverted email Backspace and disarm cleanly"
        );
    });
}

/// Under `stealth.human_input`, end-to-end `locator.press_sequentially` in real
/// isolated `GUARD_WORLD` (short `timeout.action = 500`, zero sleeps) enforces
/// all #1022 production blockers and DOM-topology invariants simultaneously:
/// - B1: `window` / `document` capture `input` revert on `<input type="email">`
///   and `<input type="number">` never leaks `Backspace`.
/// - B2: `Input.insertText` non-ASCII prefixes stay index-aligned with trailing
///   ASCII slips on `maxlength`, `type="number"`, and `beforeinput.preventDefault()`.
/// - B3: Mid-string `input` filter caret resets (`2->4`, `3->4`) and
///   `keydown.preventDefault()` + `el.select()` never leak `Backspace`.
/// - S8: Reverting `input` filter collapsing a non-empty selection never leaks
///   `Backspace`.
/// - S9: Segment-selecting (`(0,1)->(1,2)`) and case-normalizing (`"AA-AA"`)
///   overwrite masks allow corrective `Backspace`.
/// - S11: Non-text controls with `.value` (`<button>`) fail open and pass
///   corrective `Backspace` through.
/// - S5/S12: Open Shadow DOM, closed Shadow DOM, and `contenteditable` targets
///   suppress rejected slips cleanly.
///
/// Covers: `story:8-44`, `operation:locator.press_sequentially`, `setting:stealth.human_input`
#[test]
fn stealth_press_sequentially_slip_guard_blocks_b1_capture_revert_b2_rejected_insert_and_b3_caret_select()
 {
    let gate = RecordingGate::new();
    let mut settings = stealth_settings(true);
    settings.insert("timeout".to_owned(), json!({ "action": 500 }));
    with_handler_page(&gate, settings, async |program| {
        program.goto(HISTORY, "/").await;
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = `
                          <form id=\"r4-form\">
                            <input id=\"b1-email\" type=\"email\" value=\"aa\">
                            <input id=\"b1-num\" type=\"number\" value=\"12\">
                            <input id=\"b2-max\" type=\"text\" maxlength=\"4\" value=\"abcd\">
                            <input id=\"b2-num\" type=\"number\" value=\"12\">
                            <input id=\"b2-bi\" type=\"text\" value=\"ab\">
                            <input id=\"b3-mid2\" type=\"text\" value=\"1234\">
                            <input id=\"b3-mid3\" type=\"text\" value=\"1234\">
                            <input id=\"b3-sel\" type=\"text\" value=\"keepme\">
                            <input id=\"s8-sel-rev\" type=\"text\" value=\"abcd\">
                            <input id=\"s9-seg\" type=\"text\" value=\"9999:9999\">
                            <input id=\"s9-case\" type=\"text\" value=\"OOOO-OOOO\">
                            <button id=\"s11-btn\" type=\"button\" value=\"v\">Go</button>
                            <div id=\"ce-box\" contenteditable=\"true\">stay</div>
                            <div id=\"open-host\"></div>
                          </form>
                        `;
                        globalThis.r4Cap = { downs: [], ups: [], b1EmailReverts: 0, b1NumReverts: 0 };
                        window.addEventListener('keydown', (e) => {
                            globalThis.r4Cap.downs.push(e.key);
                        }, true);
                        window.addEventListener('keyup', (e) => {
                            globalThis.r4Cap.ups.push(e.key);
                        }, true);

                        // B1: page `window` capture revert on email, `document` capture revert on number.
                        const b1Email = document.getElementById('b1-email');
                        let b1EmailValid = 'aa';
                        window.addEventListener('input', (e) => {
                            if (e.target === b1Email) {
                                if (/[^a]/.test(b1Email.value)) {
                                    globalThis.r4Cap.b1EmailReverts += 1;
                                    b1Email.value = b1EmailValid;
                                } else {
                                    b1EmailValid = b1Email.value;
                                }
                            }
                        }, true);
                        const b1Num = document.getElementById('b1-num');
                        document.addEventListener('input', (e) => {
                            if (e.target === b1Num && b1Num.value !== '12') {
                                globalThis.r4Cap.b1NumReverts += 1;
                                b1Num.value = '12';
                            }
                        }, true);

                        // B2: beforeinput.preventDefault() widget.
                        document.getElementById('b2-bi').addEventListener('beforeinput', (e) => {
                            e.preventDefault();
                        });

                        // B3 part 1: mid-string input filters resetting caret 2->4 and 3->4.
                        const wireMid = (id, pos) => {
                            const el = document.getElementById(id);
                            el.addEventListener('input', () => {
                                el.value = el.value.replace(/[^0-9]/g, '');
                            });
                            el.addEventListener('keyup', (e) => {
                                if (e.key === 'a') el.setSelectionRange(pos, pos);
                            });
                        };
                        wireMid('b3-mid2', 2);
                        wireMid('b3-mid3', 3);

                        // B3 part 2: keydown.preventDefault() + el.select().
                        const b3Sel = document.getElementById('b3-sel');
                        b3Sel.addEventListener('keydown', (e) => {
                            if (e.key.length === 1) {
                                e.preventDefault();
                                b3Sel.select();
                            }
                        });
                        b3Sel.addEventListener('keyup', (e) => {
                            if (e.key === 'a') b3Sel.setSelectionRange(b3Sel.value.length, b3Sel.value.length);
                        });

                        // S8: reverting input filter on selected text collapsing selection to end.
                        const s8 = document.getElementById('s8-sel-rev');
                        s8.addEventListener('input', () => {
                            if (s8.value !== 'abcd') s8.value = 'abcd';
                        });
                        s8.addEventListener('keyup', (e) => {
                            if (e.key === 'a') s8.select();
                        });

                        // S9a: segment-selecting overwrite mask `9999:9999` highlighting each slot.
                        const s9Seg = document.getElementById('s9-seg');
                        const segSlots = [0, 1, 2, 3, 5, 6, 7, 8];
                        let segPrevVal = '9999:9999';
                        let segPrevSlot = 0;
                        s9Seg.addEventListener('keydown', (e) => {
                            if (e.key === 'Backspace') {
                                e.preventDefault();
                                const cur = s9Seg.selectionStart ?? 0;
                                const idx = segSlots.indexOf(cur);
                                const prev = idx > 0 ? segSlots[idx - 1] : cur >= 9 ? 8 : -1;
                                if (prev >= 0) {
                                    const chars = s9Seg.value.split('');
                                    chars[prev] = '9';
                                    s9Seg.value = chars.join('');
                                    s9Seg.setSelectionRange(prev, prev + 1);
                                }
                            } else if (e.key.length === 1) {
                                segPrevVal = s9Seg.value;
                                segPrevSlot = s9Seg.selectionStart ?? 0;
                            }
                        });
                        s9Seg.addEventListener('input', () => {
                            const ch = s9Seg.value[segPrevSlot] ?? '';
                            const slotIdx = segSlots.indexOf(segPrevSlot);
                            if (/^[0-9]$/.test(ch) && slotIdx >= 0) {
                                const chars = segPrevVal.split('');
                                chars[segPrevSlot] = ch;
                                s9Seg.value = chars.join('');
                                if (slotIdx + 1 < segSlots.length) {
                                    const next = segSlots[slotIdx + 1];
                                    s9Seg.setSelectionRange(next, next + 1);
                                } else {
                                    s9Seg.setSelectionRange(9, 9);
                                }
                                return;
                            }
                            s9Seg.value = segPrevVal;
                            s9Seg.setSelectionRange(segPrevSlot, segPrevSlot + 1);
                        });

                        // S9b: case-normalizing overwrite mask `OOOO-OOOO` via beforeinput.preventDefault().
                        const s9Case = document.getElementById('s9-case');
                        const caseSlots = [0, 1, 2, 3, 5, 6, 7, 8];
                        s9Case.addEventListener('keydown', (e) => {
                            if (e.key === 'Backspace') {
                                e.preventDefault();
                                const pos = s9Case.selectionStart ?? 0;
                                let prev = -1;
                                for (const s of caseSlots) if (s < pos) prev = s;
                                if (prev >= 0) {
                                    const chars = s9Case.value.split('');
                                    chars[prev] = 'O';
                                    s9Case.value = chars.join('');
                                    s9Case.setSelectionRange(prev, prev);
                                }
                            }
                        });
                        s9Case.addEventListener('beforeinput', (e) => {
                            if (e.inputType === 'insertText' && typeof e.data === 'string' && /^[a-zA-Z]$/.test(e.data)) {
                                e.preventDefault();
                                const pos = s9Case.selectionStart ?? 0;
                                const targetSlot = caseSlots.find((s) => s >= pos);
                                if (targetSlot !== undefined) {
                                    const chars = s9Case.value.split('');
                                    chars[targetSlot] = e.data.toUpperCase();
                                    s9Case.value = chars.join('');
                                    const nextPos = targetSlot === 3 ? 5 : targetSlot + 1;
                                    s9Case.setSelectionRange(nextPos, nextPos);
                                }
                            }
                        });

                        // S12: contenteditable keydown filter.
                        document.getElementById('ce-box').addEventListener('keydown', (e) => {
                            if (e.key.length === 1) e.preventDefault();
                        });

                        // S5: open shadow root maxlength input.
                        const openSr = document.getElementById('open-host').attachShadow({ mode: 'open' });
                        const openIn = document.createElement('input');
                        openIn.id = 'open-sh-max';
                        openIn.maxLength = 4;
                        openIn.value = 'abcd';
                        openSr.appendChild(openIn);
                        globalThis.__openIn = openIn;
                    }"
                }),
            )
            .await;
        let page = program.page.clone();

        // 1. B1 email (`window` capture revert) + number (`document` capture revert).
        let email_text = "a".repeat(60);
        let reply = program
            .call(
                "locator.press_sequentially",
                &json!({
                    "locator": { "page_id": page, "selector": "#b1-email" },
                    "text": email_text,
                }),
            )
            .await;
        assert!(reply.get("result").is_some(), "#b1-email: {reply}");
        let b1_email = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({
                        value: document.getElementById('b1-email').value,
                        reverts: globalThis.r4Cap.b1EmailReverts,
                        downs: [...globalThis.r4Cap.downs],
                        ups: [...globalThis.r4Cap.ups],
                    })"
                }),
            )
            .await;
        let b1e = &b1_email["result"]["value"];
        assert_eq!(
            b1e["value"],
            json!(format!("aa{email_text}")),
            "B1 email: {b1e}"
        );
        assert!(
            b1e["reverts"].as_u64().unwrap_or(0) >= 1,
            "B1 email expected capture revert(s): {b1e}"
        );
        assert!(
            !b1e["downs"]
                .as_array()
                .expect("downs")
                .iter()
                .any(|k| k == "Backspace"),
            "B1 email leaked Backspace keydown: {b1e}"
        );
        assert!(
            !b1e["ups"]
                .as_array()
                .expect("ups")
                .iter()
                .any(|k| k == "Backspace"),
            "B1 email leaked Backspace keyup: {b1e}"
        );

        program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => { globalThis.r4Cap.downs = []; globalThis.r4Cap.ups = []; }" }),
            )
            .await;
        let num_text = "1".repeat(60);
        let reply = program
            .call(
                "locator.press_sequentially",
                &json!({
                    "locator": { "page_id": page, "selector": "#b1-num" },
                    "text": num_text,
                }),
            )
            .await;
        assert!(reply.get("result").is_some(), "#b1-num: {reply}");
        let b1_num = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({
                        value: document.getElementById('b1-num').value,
                        reverts: globalThis.r4Cap.b1NumReverts,
                        downs: [...globalThis.r4Cap.downs],
                        ups: [...globalThis.r4Cap.ups],
                    })"
                }),
            )
            .await;
        let b1n = &b1_num["result"]["value"];
        assert_eq!(b1n["value"], json!("12"), "B1 number: {b1n}");
        assert!(
            b1n["reverts"].as_u64().unwrap_or(0) >= 1,
            "B1 number expected capture revert(s): {b1n}"
        );
        assert!(
            !b1n["downs"]
                .as_array()
                .expect("downs")
                .iter()
                .any(|k| k == "Backspace"),
            "B1 number leaked Backspace keydown: {b1n}"
        );

        // 2. B2 end-to-end: Input.insertText prefix + ASCII slips in real GUARD_WORLD.
        let b2_text = format!("{}{}", "é".repeat(20), "a".repeat(50));
        let b2_cases = [
            ("#b2-max", "b2-max", "abcd"),
            ("#b2-num", "b2-num", "12"),
            ("#b2-bi", "b2-bi", "ab"),
        ];
        for (selector, id, expected) in b2_cases {
            program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "(id) => {
                            const el = document.getElementById(id);
                            el.focus();
                            if (el.type === 'text') el.setSelectionRange(el.value.length, el.value.length);
                            globalThis.r4Cap.downs = [];
                            globalThis.r4Cap.ups = [];
                        }",
                        "arg": id,
                    }),
                )
                .await;
            let reply = program
                .call(
                    "locator.press_sequentially",
                    &json!({
                        "locator": { "page_id": page, "selector": selector },
                        "text": b2_text,
                    }),
                )
                .await;
            assert!(reply.get("result").is_some(), "{selector}: {reply}");
            let obs = program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "(id) => ({
                            value: document.getElementById(id).value,
                            downs: [...globalThis.r4Cap.downs],
                            ups: [...globalThis.r4Cap.ups],
                        })",
                        "arg": id,
                    }),
                )
                .await;
            let v = &obs["result"]["value"];
            assert_eq!(v["value"], json!(expected), "B2 {selector}: {v}");
            assert!(
                !v["downs"]
                    .as_array()
                    .expect("downs")
                    .iter()
                    .any(|k| k == "Backspace"),
                "B2 {selector} leaked Backspace: {v}"
            );
        }

        // 3. B3 part 1: mid-string input filter caret jump (2->4 and 3->4).
        let mid_text = "a".repeat(50);
        let b3_mid_cases = [
            ("#b3-mid2", "b3-mid2", 2usize),
            ("#b3-mid3", "b3-mid3", 3usize),
        ];
        for (selector, id, pos) in b3_mid_cases {
            program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "({ id, pos }) => {
                            const el = document.getElementById(id);
                            el.value = '1234';
                            el.focus();
                            el.setSelectionRange(pos, pos);
                            globalThis.r4Cap.downs = [];
                            globalThis.r4Cap.ups = [];
                        }",
                        "arg": { "id": id, "pos": pos },
                    }),
                )
                .await;
            let reply = program
                .call(
                    "locator.press_sequentially",
                    &json!({
                        "locator": { "page_id": page, "selector": selector },
                        "text": mid_text,
                    }),
                )
                .await;
            assert!(reply.get("result").is_some(), "{selector}: {reply}");
            let obs = program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "(id) => ({
                            value: document.getElementById(id).value,
                            downs: [...globalThis.r4Cap.downs],
                        })",
                        "arg": id,
                    }),
                )
                .await;
            let v = &obs["result"]["value"];
            assert_eq!(v["value"], json!("1234"), "B3 mid-string {selector}: {v}");
            assert!(
                v["downs"].as_array().expect("downs").len() > mid_text.len(),
                "B3 {selector} expected slip keydowns: {v}"
            );
            assert!(
                !v["downs"]
                    .as_array()
                    .expect("downs")
                    .iter()
                    .any(|k| k == "Backspace"),
                "B3 {selector} leaked Backspace on caret jump: {v}"
            );
        }

        // 4. B3 part 2: keydown.preventDefault() + el.select().
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        const el = document.getElementById('b3-sel');
                        el.value = 'keepme';
                        el.focus();
                        el.setSelectionRange(6, 6);
                        globalThis.r4Cap.downs = [];
                    }"
                }),
            )
            .await;
        let reply = program
            .call(
                "locator.press_sequentially",
                &json!({
                    "locator": { "page_id": page, "selector": "#b3-sel" },
                    "text": mid_text,
                }),
            )
            .await;
        assert!(reply.get("result").is_some(), "#b3-sel: {reply}");
        let b3_sel = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({
                        value: document.getElementById('b3-sel').value,
                        downs: [...globalThis.r4Cap.downs],
                    })"
                }),
            )
            .await;
        let b3s = &b3_sel["result"]["value"];
        assert_eq!(b3s["value"], json!("keepme"), "B3 select: {b3s}");
        assert!(
            !b3s["downs"]
                .as_array()
                .expect("downs")
                .iter()
                .any(|k| k == "Backspace"),
            "B3 keydown.preventDefault()+select() leaked Backspace: {b3s}"
        );

        // 5. S8: reverting input filter on selected text collapsing selection.
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        const el = document.getElementById('s8-sel-rev');
                        el.value = 'abcd';
                        el.focus();
                        el.select();
                        globalThis.r4Cap.downs = [];
                    }"
                }),
            )
            .await;
        let reply = program
            .call(
                "locator.press_sequentially",
                &json!({
                    "locator": { "page_id": page, "selector": "#s8-sel-rev" },
                    "text": mid_text,
                }),
            )
            .await;
        assert!(reply.get("result").is_some(), "#s8-sel-rev: {reply}");
        let s8_obs = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({
                        value: document.getElementById('s8-sel-rev').value,
                        downs: [...globalThis.r4Cap.downs],
                    })"
                }),
            )
            .await;
        let s8v = &s8_obs["result"]["value"];
        assert_eq!(s8v["value"], json!("abcd"), "S8: {s8v}");
        assert!(
            !s8v["downs"]
                .as_array()
                .expect("downs")
                .iter()
                .any(|k| k == "Backspace"),
            "S8 reverting input on selected text leaked Backspace: {s8v}"
        );

        // 6. S9a: segment-selecting overwrite mask (`9999:9999` -> `0000:0000`;
        //    `'0'` slips 100% to `'9'`).
        let mut saw_seg_slip = false;
        for attempt in 0..160usize {
            program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "() => {
                            const el = document.getElementById('s9-seg');
                            el.value = '9999:9999';
                            el.focus();
                            el.setSelectionRange(0, 1);
                            globalThis.r4Cap.downs = [];
                        }"
                    }),
                )
                .await;
            let reply = program
                .call(
                    "locator.press_sequentially",
                    &json!({
                        "locator": { "page_id": page, "selector": "#s9-seg" },
                        "text": "00000000",
                    }),
                )
                .await;
            assert!(reply.get("result").is_some(), "#s9-seg {attempt}: {reply}");
            let obs = program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "() => ({
                            value: document.getElementById('s9-seg').value,
                            downs: [...globalThis.r4Cap.downs],
                        })"
                    }),
                )
                .await;
            let v = &obs["result"]["value"];
            assert_eq!(
                v["value"],
                json!("0000:0000"),
                "S9a segment mask {attempt}: {v}"
            );
            if v["downs"]
                .as_array()
                .is_some_and(|kds| kds.iter().any(|k| k == "9"))
            {
                saw_seg_slip = true;
                break;
            }
        }
        assert!(
            saw_seg_slip,
            "expected at least one '0'->'9' slip on segment-selecting mask"
        );

        // 7. S9b: case-normalizing beforeinput.preventDefault() overwrite mask
        //    (`OOOO-OOOO` -> `PPPP-PPPP`; `'p'` slips 50% to `'o'`).
        let mut saw_case_slip = false;
        for attempt in 0..160usize {
            program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "() => {
                            const el = document.getElementById('s9-case');
                            el.value = 'OOOO-OOOO';
                            el.focus();
                            el.setSelectionRange(0, 0);
                            globalThis.r4Cap.downs = [];
                        }"
                    }),
                )
                .await;
            let reply = program
                .call(
                    "locator.press_sequentially",
                    &json!({
                        "locator": { "page_id": page, "selector": "#s9-case" },
                        "text": "pppppppp",
                    }),
                )
                .await;
            assert!(reply.get("result").is_some(), "#s9-case {attempt}: {reply}");
            let obs = program
                .on_page(
                    "page.evaluate",
                    json!({
                        "function": "() => ({
                            value: document.getElementById('s9-case').value,
                            downs: [...globalThis.r4Cap.downs],
                        })"
                    }),
                )
                .await;
            let v = &obs["result"]["value"];
            assert_eq!(
                v["value"],
                json!("PPPP-PPPP"),
                "S9b case mask {attempt}: {v}"
            );
            if v["downs"]
                .as_array()
                .is_some_and(|kds| kds.iter().any(|k| k == "o"))
            {
                saw_case_slip = true;
                break;
            }
        }
        assert!(
            saw_case_slip,
            "expected at least one 'p'->'o' slip on case-normalizing beforeinput mask"
        );

        // 8. S11: `<button>` (has `.value`) fails open and passes corrective Backspace through.
        program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => { globalThis.r4Cap.downs = []; }" }),
            )
            .await;
        let reply = program
            .call(
                "locator.press_sequentially",
                &json!({
                    "locator": { "page_id": page, "selector": "#s11-btn" },
                    "text": "a".repeat(60),
                }),
            )
            .await;
        assert!(reply.get("result").is_some(), "#s11-btn: {reply}");
        let s11 = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => [...globalThis.r4Cap.downs]" }),
            )
            .await;
        assert!(
            s11["result"]["value"]
                .as_array()
                .expect("s11 downs")
                .iter()
                .any(|k| k == "Backspace"),
            "S11 <button> must fail open and pass Backspace through: {s11}"
        );

        // 9. S5 / S12: open Shadow DOM and contenteditable.
        let topology_cases = [
            ("#open-sh-max", "() => globalThis.__openIn.value"),
            (
                "#ce-box",
                "() => document.getElementById('ce-box').textContent",
            ),
        ];
        for (selector, read_expr) in topology_cases {
            program
                .on_page(
                    "page.evaluate",
                    json!({ "function": "() => { globalThis.r4Cap.downs = []; }" }),
                )
                .await;
            let reply = program
                .call(
                    "locator.press_sequentially",
                    &json!({
                        "locator": { "page_id": page, "selector": selector },
                        "text": mid_text,
                    }),
                )
                .await;
            assert!(reply.get("result").is_some(), "{selector}: {reply}");
            let val = program
                .on_page("page.evaluate", json!({ "function": read_expr }))
                .await;
            let downs = program
                .on_page(
                    "page.evaluate",
                    json!({ "function": "() => [...globalThis.r4Cap.downs]" }),
                )
                .await;
            let expected = if selector == "#ce-box" {
                "stay"
            } else {
                "abcd"
            };
            assert_eq!(val["result"]["value"], json!(expected), "{selector}: {val}");
            assert!(
                !downs["result"]["value"]
                    .as_array()
                    .expect("downs")
                    .iter()
                    .any(|k| k == "Backspace"),
                "{selector} leaked Backspace: {downs}"
            );
        }
    });
}

/// Under `stealth.human_input`, `locator.press_sequentially` targeting an
/// `<input>` inside a closed Shadow DOM (`attachShadow({ mode: "closed" })`)
/// resolves via `closedRoots`, isolates `beforeinput`/`input` via `closedHost`,
/// suppresses rejected slips without leaking `Backspace`, and preserves
/// reverting capture protection on closed-shadow `<input type="email">`
/// (S5, I2; ADR 0035, #1022).
///
/// Covers: `story:8-44`, `operation:locator.press_sequentially`, `setting:stealth.human_input`
#[test]
fn stealth_press_sequentially_slip_guard_isolates_closed_shadow_root() {
    let gate = RecordingGate::new();
    let mut settings = stealth_settings(true);
    settings.insert("timeout".to_owned(), json!({ "action": 1500 }));
    with_handler_page(&gate, settings, async |program| {
        program.goto(HISTORY, "/").await;
        program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => {
                        document.body.innerHTML = '<div id=\"closed-host\"></div>';
                        globalThis.closedCap = { downs: [], ups: [], reverts: 0 };
                        window.addEventListener('keydown', (e) => {
                            globalThis.closedCap.downs.push(e.key);
                        }, true);
                        window.addEventListener('keyup', (e) => {
                            globalThis.closedCap.ups.push(e.key);
                        }, true);
                        const sr = document.getElementById('closed-host').attachShadow({ mode: 'closed' });
                        const maxIn = document.createElement('input');
                        maxIn.id = 'closed-sh-max';
                        maxIn.maxLength = 4;
                        maxIn.value = 'abcd';
                        sr.appendChild(maxIn);
                        const emailIn = document.createElement('input');
                        emailIn.id = 'closed-sh-email';
                        emailIn.type = 'email';
                        emailIn.value = 'aa';
                        let emailValid = 'aa';
                        sr.addEventListener('input', (e) => {
                            if (e.target === emailIn) {
                                if (/[^a]/.test(emailIn.value)) {
                                    globalThis.closedCap.reverts += 1;
                                    emailIn.value = emailValid;
                                } else {
                                    emailValid = emailIn.value;
                                }
                            }
                        }, true);
                        sr.appendChild(emailIn);
                        globalThis.__closedMax = maxIn;
                        globalThis.__closedEmail = emailIn;
                    }"
                }),
            )
            .await;
        let page = program.page.clone();

        let text = "a".repeat(50);
        let r1 = program
            .call(
                "locator.press_sequentially",
                &json!({
                    "locator": { "page_id": page, "selector": "#closed-sh-max" },
                    "text": text,
                }),
            )
            .await;
        assert!(r1.get("result").is_some(), "#closed-sh-max: {r1}");
        let max_obs = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({
                        value: globalThis.__closedMax.value,
                        downs: [...globalThis.closedCap.downs],
                        ups: [...globalThis.closedCap.ups],
                    })"
                }),
            )
            .await;
        let mv = &max_obs["result"]["value"];
        assert_eq!(mv["value"], json!("abcd"), "closed maxlength: {mv}");
        assert!(
            !mv["downs"]
                .as_array()
                .expect("downs")
                .iter()
                .any(|k| k == "Backspace"),
            "closed maxlength leaked Backspace: {mv}"
        );

        program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => { globalThis.closedCap.downs = []; globalThis.closedCap.ups = []; }" }),
            )
            .await;
        let r2 = program
            .call(
                "locator.press_sequentially",
                &json!({
                    "locator": { "page_id": page, "selector": "#closed-sh-email" },
                    "text": text,
                }),
            )
            .await;
        assert!(r2.get("result").is_some(), "#closed-sh-email: {r2}");
        let email_obs = program
            .on_page(
                "page.evaluate",
                json!({
                    "function": "() => ({
                        value: globalThis.__closedEmail.value,
                        reverts: globalThis.closedCap.reverts,
                        downs: [...globalThis.closedCap.downs],
                        ups: [...globalThis.closedCap.ups],
                    })"
                }),
            )
            .await;
        let ev = &email_obs["result"]["value"];
        assert_eq!(
            ev["value"],
            json!(format!("aa{text}")),
            "closed email: {ev}"
        );
        assert!(
            ev["reverts"].as_u64().unwrap_or(0) >= 1,
            "closed email expected revert(s): {ev}"
        );
        assert!(
            !ev["downs"]
                .as_array()
                .expect("downs")
                .iter()
                .any(|k| k == "Backspace"),
            "closed email leaked Backspace: {ev}"
        );
    });
}
