//! Page API conformance cases for `#3278`: `target_unsupported` on wrong-kind
//! targets (after `<label>` following), `force` / `action.force` with
//! Provenance unguarded marking and preserved uniqueness, and every Playwright
//! locator action running through the guard on Proving ground pages (ADR 0085).

use std::time::{Duration, Instant};

use goodfetch_protocol::journey::TaskId;
use goodfetch_protocol::page::actions::{
    LOCATOR_BLUR, LOCATOR_CHECK, LOCATOR_CLEAR, LOCATOR_DBLCLICK, LOCATOR_DRAG_TO, LOCATOR_FOCUS,
    LOCATOR_HOVER, LOCATOR_PRESS_SEQUENTIALLY, LOCATOR_SCROLL_INTO_VIEW_IF_NEEDED,
    LOCATOR_SELECT_OPTION, LOCATOR_SELECT_TEXT, LOCATOR_SET_CHECKED, LOCATOR_SET_INPUT_FILES,
    LOCATOR_TAP, LOCATOR_UNCHECK,
};
use goodfetch_protocol::page::functions::PAGE_EVALUATE;
use goodfetch_protocol::page::{
    LOCATOR_CLICK, LOCATOR_FILL, LOCATOR_PRESS, PAGE_GOTO, TARGET_NOT_UNIQUE, TARGET_UNSUPPORTED,
    TargetUnsupportedDetails,
};
use goodfetch_protocol::result_document::OracleOutcome;
use serde_json::{Value, json};

use super::super::{Checks, Site, finish_run, new_page, poll, run_trace, start_run};
use crate::EngineTarget;
use crate::protocol::connection::{Connection, Gone};
use crate::proving_ground::Submission;

const EFFECT_WAIT: Duration = Duration::from_secs(10);

fn eval_value(connection: &mut Connection, page_id: &Value, function: &str) -> Result<Value, Gone> {
    let answer = connection.call(
        PAGE_EVALUATE.name,
        &json!({ "page_id": page_id, "function": function, "world": "isolated" }),
    )?;
    Ok(answer["result"]["value"].clone())
}

fn goto_page(
    connection: &mut Connection,
    page_id: &Value,
    url: &str,
    checks: &mut Checks,
    label: &str,
) -> Result<bool, Gone> {
    let went = connection.call(PAGE_GOTO.name, &json!({ "page_id": page_id, "url": url }))?;
    let ok = went["result"]["response"]["status"] == 200;
    checks.check(format!("`page.goto` loads {label}"), ok);
    Ok(ok)
}

fn verify_oracle(site: &Site, task: &str, checks: &mut Checks) {
    let task_id = TaskId::try_from(task.to_owned()).expect("valid task id");
    let verdict = poll::try_until(
        EFFECT_WAIT,
        Duration::from_millis(100),
        || {
            site.proving_ground
                .judge::<Value>(&Submission {
                    task: &task_id,
                    status: "success",
                    records: &[],
                })
                .map(|answer| answer.outcome)
        },
        |outcome| *outcome == OracleOutcome::Verified,
    );
    checks.check(
        format!("Proving ground oracle verifies `{task}`"),
        verdict.ok() == Some(OracleOutcome::Verified),
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous conformance harness measures wall-clock latency to assert immediate refusal"
)]
#[expect(
    clippy::too_many_lines,
    reason = "single conformance case exercising target_unsupported and <label> following across all target-typed actions"
)]
pub(super) fn wrong_kind_and_label_following(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let (task, run_id) = ("actionability/35", "conformance-locators-unsupported");
    let Some(url) = site.start_url(task).map(str::to_owned) else {
        checks.check(format!("the Proving ground serves `{task}`"), false);
        return Ok(());
    };
    start_run(
        connection,
        site,
        run_id,
        &json!({ "timeout": { "action": 10_000 } }),
        checks,
    )?;
    if let Some(page) = new_page(connection, run_id, checks)? {
        let page_id = json!(page.page_id);
        if goto_page(connection, &page_id, &url, checks, task)? {
            let bad_cases: &[(&str, Value, &str)] = &[
                (
                    LOCATOR_FILL.name,
                    json!({ "locator": { "page_id": page_id, "selector": "#text-wrap" }, "value": "hi" }),
                    "<div",
                ),
                (
                    LOCATOR_CLEAR.name,
                    json!({ "locator": { "page_id": page_id, "selector": "#text-wrap" } }),
                    "<div",
                ),
                (
                    LOCATOR_SELECT_OPTION.name,
                    json!({ "locator": { "page_id": page_id, "selector": "#email-input" }, "values": [{ "value": "x" }] }),
                    "<input",
                ),
                (
                    LOCATOR_SET_INPUT_FILES.name,
                    json!({ "locator": { "page_id": page_id, "selector": "#save-btn" }, "files": [] }),
                    "<button",
                ),
                (
                    LOCATOR_SET_INPUT_FILES.name,
                    json!({
                        "locator": { "page_id": page_id, "selector": "#upload-file" },
                        "files": [
                            { "name": "a.txt", "content_base64": "YQ==" },
                            { "name": "b.txt", "content_base64": "Yg==" }
                        ]
                    }),
                    "<input",
                ),
                (
                    LOCATOR_CHECK.name,
                    json!({ "locator": { "page_id": page_id, "selector": "#text-wrap" } }),
                    "<div",
                ),
                (
                    LOCATOR_UNCHECK.name,
                    json!({ "locator": { "page_id": page_id, "selector": "#radio-a" } }),
                    "<input",
                ),
                (
                    LOCATOR_SET_CHECKED.name,
                    json!({ "locator": { "page_id": page_id, "selector": "#radio-a" }, "checked": false }),
                    "<input",
                ),
            ];
            for (method, params, found_prefix) in bad_cases {
                let started = Instant::now();
                let reply = connection.call(method, params)?;
                let elapsed = started.elapsed();
                let data = &reply["error"]["data"];
                let details = serde_json::from_value::<TargetUnsupportedDetails>(data.clone()).ok();
                checks.check(
                    format!(
                        "`{method}` raises `{}` at once naming action, accepts and found (got {data})",
                        TARGET_UNSUPPORTED.name
                    ),
                    data["code"] == TARGET_UNSUPPORTED.name
                        && elapsed < Duration::from_secs(3)
                        && details.as_ref().is_some_and(|d| {
                            d.action == *method
                                && !d.accepts.is_empty()
                                && d.found.starts_with(found_prefix)
                        }),
                );
            }

            // `<label>` following across fill, clear, select_option, set_input_files, click, check, uncheck, set_checked.
            let filled = connection.call(
                LOCATOR_FILL.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#email-label" }, "value": "ada@example.com" }),
            )?;
            let val = eval_value(
                connection,
                &page_id,
                "() => document.querySelector('#email-input').value",
            )?;
            checks.check(
                "`locator.fill` follows `<label>` to its `<input>`",
                filled.get("result").is_some() && val == json!("ada@example.com"),
            );

            let cleared = connection.call(
                LOCATOR_CLEAR.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#email-label" } }),
            )?;
            let val_after_clear = eval_value(
                connection,
                &page_id,
                "() => document.querySelector('#email-input').value",
            )?;
            checks.check(
                "`locator.clear` follows `<label>` and clears the `<input>`",
                cleared.get("result").is_some() && val_after_clear == json!(""),
            );

            let selected = connection.call(
                LOCATOR_SELECT_OPTION.name,
                &json!({
                    "locator": { "page_id": page_id, "selector": "#color-label" },
                    "values": [{ "label": "Blue" }]
                }),
            )?;
            let color_val = eval_value(
                connection,
                &page_id,
                "() => document.querySelector('#color-select').value",
            )?;
            checks.check(
                "`locator.select_option` follows `<label>` to `<select>` and returns selected values",
                selected["result"]["values"] == json!(["blue"]) && color_val == json!("blue"),
            );

            let uploaded = connection.call(
                LOCATOR_SET_INPUT_FILES.name,
                &json!({
                    "locator": { "page_id": page_id, "selector": "#upload-label" },
                    "files": [{ "name": "report.txt", "mime_type": "text/plain", "content_base64": "aGVsbG8=" }]
                }),
            )?;
            let file_info = eval_value(
                connection,
                &page_id,
                "() => { const f = document.querySelector('#upload-file').files[0]; return f ? { name: f.name, type: f.type, size: f.size } : null; }",
            )?;
            checks.check(
                "`locator.set_input_files` follows `<label>` to `<input type=file>`",
                uploaded.get("result").is_some()
                    && file_info
                        == json!({ "name": "report.txt", "type": "text/plain", "size": 5 }),
            );

            let cleared_files = connection.call(
                LOCATOR_SET_INPUT_FILES.name,
                &json!({
                    "locator": { "page_id": page_id, "selector": "#upload-label" },
                    "files": []
                }),
            )?;
            let file_count = eval_value(
                connection,
                &page_id,
                "() => document.querySelector('#upload-file').files.length",
            )?;
            checks.check(
                "`locator.set_input_files` with empty list clears files",
                cleared_files.get("result").is_some() && file_count == json!(0),
            );

            // Clicking `<label for="delayed-cb">` waits until `#delayed-cb` enables, then toggles it.
            let clicked_lbl = connection.call(
                LOCATOR_CLICK.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#delayed-cb-label" } }),
            )?;
            let checked_after_click = eval_value(
                connection,
                &page_id,
                "() => document.querySelector('#delayed-cb').checked",
            )?;
            checks.check(
                "`locator.click` on `<label>` waits for disabled checkbox and toggles it",
                clicked_lbl.get("result").is_some() && checked_after_click == json!(true),
            );

            let unchecked = connection.call(
                LOCATOR_UNCHECK.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#delayed-cb-label" } }),
            )?;
            let checked_after_uncheck = eval_value(
                connection,
                &page_id,
                "() => document.querySelector('#delayed-cb').checked",
            )?;
            checks.check(
                "`locator.uncheck` follows `<label>` and unchecks checkbox",
                unchecked.get("result").is_some() && checked_after_uncheck == json!(false),
            );

            let rechecked = connection.call(
                LOCATOR_SET_CHECKED.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#delayed-cb-label" }, "checked": true }),
            )?;
            let idempotent = connection.call(
                LOCATOR_CHECK.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#delayed-cb-label" } }),
            )?;
            let checked_final = eval_value(
                connection,
                &page_id,
                "() => document.querySelector('#delayed-cb').checked",
            )?;
            checks.check(
                "`locator.set_checked(true)` and idempotent `locator.check` leave checkbox checked",
                rechecked.get("result").is_some()
                    && idempotent.get("result").is_some()
                    && checked_final == json!(true),
            );
        }
    }
    finish_run(connection, run_id)
}

#[expect(
    clippy::too_many_lines,
    reason = "single conformance case covering per-call force, Run action.force, uniqueness, and Provenance"
)]
pub(super) fn force_and_provenance(
    connection: &mut Connection,
    target: &EngineTarget,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let Some(covered_url) = site.start_url("actionability/8").map(str::to_owned) else {
        checks.check("the Proving ground serves `actionability/8`", false);
        return Ok(());
    };
    let Some(ambiguous_url) = site.start_url("actionability/9").map(str::to_owned) else {
        checks.check("the Proving ground serves `actionability/9`", false);
        return Ok(());
    };

    // 1. Per-call `force: true` clicks through cover without replay, keeps uniqueness, and marks Provenance unguarded.
    let run_per_call = "conformance-locators-force-call";
    start_run(
        connection,
        site,
        run_per_call,
        &json!({ "timeout": { "action": 400 } }),
        checks,
    )?;
    if let Some(page) = new_page(connection, run_per_call, checks)? {
        let page_id = json!(page.page_id);
        if goto_page(
            connection,
            &page_id,
            &covered_url,
            checks,
            "actionability/8",
        )? {
            let forced_click = connection.call(
                LOCATOR_CLICK.name,
                &json!({
                    "locator": { "page_id": page_id, "selector": "#target" },
                    "force": true
                }),
            )?;
            checks.check(
                "`locator.click({ force: true })` completes through covering overlay without replay",
                forced_click.get("result").is_some(),
            );
        }
        if goto_page(
            connection,
            &page_id,
            &ambiguous_url,
            checks,
            "actionability/9",
        )? {
            let ambiguous_force = connection.call(
                LOCATOR_CLICK.name,
                &json!({
                    "locator": { "page_id": page_id, "selector": "#target" },
                    "force": true
                }),
            )?;
            checks.check(
                "`force: true` still keeps uniqueness and raises `target_not_unique` on ambiguous locator",
                ambiguous_force["error"]["data"]["code"] == TARGET_NOT_UNIQUE.name,
            );
        }
    }
    finish_run(connection, run_per_call)?;
    let prov = checks.run_trace(run_trace::provenance(target, run_per_call));
    checks.check(
        "Provenance marks per-call forced action `unguarded: true`",
        prov.iter().any(|entry| {
            entry["action"] == "forced_action"
                && entry["operation"] == LOCATOR_CLICK.name
                && entry["unguarded"] == json!(true)
        }),
    );

    // 2. Run-level `action.force: true` applies to plain calls without per-call `force`.
    let run_setting = "conformance-locators-force-setting";
    start_run(
        connection,
        site,
        run_setting,
        &json!({ "timeout": { "action": 400 }, "action": { "force": true } }),
        checks,
    )?;
    if let Some(page) = new_page(connection, run_setting, checks)? {
        let page_id = json!(page.page_id);
        if goto_page(
            connection,
            &page_id,
            &covered_url,
            checks,
            "actionability/8 (action.force=true)",
        )? {
            let setting_click = connection.call(
                LOCATOR_CLICK.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#target" } }),
            )?;
            checks.check(
                "Run setting `action.force: true` lets plain `locator.click` act through cover",
                setting_click.get("result").is_some(),
            );
        }
    }
    finish_run(connection, run_setting)?;
    let setting_prov = checks.run_trace(run_trace::provenance(target, run_setting));
    checks.check(
        "Provenance marks `action.force: true` action `unguarded: true`",
        setting_prov.iter().any(|entry| {
            entry["action"] == "forced_action"
                && entry["operation"] == LOCATOR_CLICK.name
                && entry["unguarded"] == json!(true)
        }),
    );
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "exercises every remaining locator action against Proving ground actionability pages"
)]
pub(super) fn every_action_through_guard(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let run_id = "conformance-locators-all-actions";
    start_run(
        connection,
        site,
        run_id,
        &json!({ "timeout": { "action": 10_000 } }),
        checks,
    )?;
    if let Some(page) = new_page(connection, run_id, checks)? {
        let page_id = json!(page.page_id);

        // 1. `dblclick` on actionability/11
        if let Some(url) = site.start_url("actionability/11").map(str::to_owned)
            && goto_page(connection, &page_id, &url, checks, "actionability/11")?
        {
            let reply = connection.call(
                LOCATOR_DBLCLICK.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#target" } }),
            )?;
            checks.check("`locator.dblclick` succeeds", reply.get("result").is_some());
            verify_oracle(site, "actionability/11", checks);
        }

        // 2. Right-click (`click { button: "right" }`) on actionability/12
        if let Some(url) = site.start_url("actionability/12").map(str::to_owned)
            && goto_page(connection, &page_id, &url, checks, "actionability/12")?
        {
            let reply = connection.call(
                LOCATOR_CLICK.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#target" }, "button": "right" }),
            )?;
            checks.check(
                "`locator.click({ button: right })` succeeds",
                reply.get("result").is_some(),
            );
            verify_oracle(site, "actionability/12", checks);
        }

        // 3. `hover` on actionability/10 and actionability/29 (hover-menu)
        if let Some(url) = site.start_url("actionability/10").map(str::to_owned)
            && goto_page(connection, &page_id, &url, checks, "actionability/10")?
        {
            let reply = connection.call(
                LOCATOR_HOVER.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#target" } }),
            )?;
            checks.check("`locator.hover` succeeds", reply.get("result").is_some());
            verify_oracle(site, "actionability/10", checks);
        }
        if let Some(url) = site.start_url("actionability/29").map(str::to_owned)
            && goto_page(connection, &page_id, &url, checks, "actionability/29")?
        {
            let hovered = connection.call(
                LOCATOR_HOVER.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#menu" } }),
            )?;
            let clicked = connection.call(
                LOCATOR_CLICK.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#export" } }),
            )?;
            checks.check(
                "`locator.hover` opens hover menu and `locator.click` activates `#export`",
                hovered.get("result").is_some() && clicked.get("result").is_some(),
            );
            verify_oracle(site, "actionability/29", checks);
        }

        // 4. `drag_to` on actionability/13
        if let Some(url) = site.start_url("actionability/13").map(str::to_owned)
            && goto_page(connection, &page_id, &url, checks, "actionability/13")?
        {
            let reply = connection.call(
                LOCATOR_DRAG_TO.name,
                &json!({
                    "locator": { "page_id": page_id, "selector": "#source" },
                    "target": { "page_id": page_id, "selector": "#dropzone" }
                }),
            )?;
            checks.check("`locator.drag_to` succeeds", reply.get("result").is_some());
            verify_oracle(site, "actionability/13", checks);
        }

        // 5. `press_sequentially` + `select_option` + `check` + `click` on actionability/20 (`form`)
        if let Some(url) = site.start_url("actionability/20").map(str::to_owned)
            && goto_page(connection, &page_id, &url, checks, "actionability/20")?
        {
            let typed = connection.call(
                LOCATOR_PRESS_SEQUENTIALLY.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#name" }, "text": "Goodfetch" }),
            )?;
            let chosen = connection.call(
                LOCATOR_SELECT_OPTION.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#region" }, "values": [{ "value": "eu" }] }),
            )?;
            let checked = connection.call(
                LOCATOR_CHECK.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#consent" } }),
            )?;
            let submitted = connection.call(
                LOCATOR_CLICK.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#submit" } }),
            )?;
            checks.check(
                "form actions (`press_sequentially`, `select_option`, `check`, `click`) succeed",
                typed.get("result").is_some()
                    && chosen["result"]["values"] == json!(["eu"])
                    && checked.get("result").is_some()
                    && submitted.get("result").is_some(),
            );
            verify_oracle(site, "actionability/20", checks);
        }

        // 6. `tap`, `focus`, `blur`, `select_text`, `press`, and `scroll_into_view_if_needed` on actionability/35
        if let Some(url) = site.start_url("actionability/35").map(str::to_owned)
            && goto_page(connection, &page_id, &url, checks, "actionability/35")?
        {
            let tapped = connection.call(
                LOCATOR_TAP.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#tap-btn" } }),
            )?;
            let tap_log = eval_value(
                connection,
                &page_id,
                "() => document.querySelector('#tap-log').textContent",
            )?;
            checks.check(
                "`locator.tap` dispatches trusted touch events on `#tap-btn`",
                tapped.get("result").is_some()
                    && tap_log.as_str().is_some_and(|s| s.contains("touch:")),
            );

            let focused = connection.call(
                LOCATOR_FOCUS.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#email-input" } }),
            )?;
            let blurred = connection.call(
                LOCATOR_BLUR.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#email-input" } }),
            )?;
            let focus_log = eval_value(
                connection,
                &page_id,
                "() => document.querySelector('#focus-log').textContent",
            )?;
            checks.check(
                "`locator.focus` and `locator.blur` move focus on `#email-input`",
                focused.get("result").is_some()
                    && blurred.get("result").is_some()
                    && focus_log == json!("focus:blur:"),
            );

            let _ = connection.call(
                LOCATOR_FILL.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#email-input" }, "value": "select-me" }),
            )?;
            let selected = connection.call(
                LOCATOR_SELECT_TEXT.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#email-label" } }),
            )?;
            let pressed = connection.call(
                LOCATOR_PRESS.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#email-input" }, "key": "Backspace" }),
            )?;
            let remaining = eval_value(
                connection,
                &page_id,
                "() => document.querySelector('#email-input').value",
            )?;
            checks.check(
                "`locator.select_text` follows `<label>` and `locator.press(Backspace)` deletes selection",
                selected.get("result").is_some()
                    && pressed.get("result").is_some()
                    && remaining == json!(""),
            );

            let scrolled = connection.call(
                LOCATOR_SCROLL_INTO_VIEW_IF_NEEDED.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#below-fold" } }),
            )?;
            let in_view = eval_value(
                connection,
                &page_id,
                "() => { const r = document.querySelector('#below-fold').getBoundingClientRect(); return r.top >= 0 && r.bottom <= innerHeight; }",
            )?;
            checks.check(
                "`locator.scroll_into_view_if_needed` scrolls `#below-fold` into viewport",
                scrolled.get("result").is_some() && in_view == json!(true),
            );
        }
    }
    finish_run(connection, run_id)
}
