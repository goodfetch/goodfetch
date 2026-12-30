//! Page API conformance cases for `#3281`: Playwright's one-round-trip getters,
//! state questions, non-waiting `all*` reads, absent attribute `null`, and
//! reading the Proving ground's virtualized list without scrolling (ADRs 0085
//! and 0121; `story:5-32`, `story:5-33`).

use std::time::{Duration, Instant};

use goodfetch_protocol::page::functions::PAGE_EVALUATE;
use goodfetch_protocol::page::locator_reads::{
    LOCATOR_ALL_INNER_TEXTS, LOCATOR_ALL_TEXT_CONTENTS, LOCATOR_BOUNDING_BOX,
    LOCATOR_GET_ATTRIBUTE, LOCATOR_INNER_HTML, LOCATOR_INNER_TEXT, LOCATOR_INPUT_VALUE,
    LOCATOR_IS_CHECKED, LOCATOR_IS_DISABLED, LOCATOR_IS_EDITABLE, LOCATOR_IS_ENABLED,
    LOCATOR_TEXT_CONTENT,
};
use goodfetch_protocol::page::{
    LOCATOR_COUNT, LOCATOR_IS_HIDDEN, LOCATOR_IS_VISIBLE, PAGE_GOTO, TARGET_NOT_UNIQUE,
    TARGET_UNSUPPORTED,
};
use serde_json::{Value, json};

use super::super::{Checks, Site, finish_run, new_page, start_run};
use crate::protocol::connection::{Connection, Gone};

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

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous conformance harness measures wall-clock latency to assert immediate absent reads"
)]
#[expect(
    clippy::too_many_lines,
    reason = "single conformance case exercising all 16 Playwright getter/question/all* semantics on the 200-cell table page"
)]
pub(super) fn getters_and_all_reads(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let (task, run_id) = ("actionability/36", "conformance-locator-reads");
    let Some(base_url) = site.start_url(task).map(str::to_owned) else {
        checks.check(format!("the Proving ground serves `{task}`"), false);
        return Ok(());
    };
    let table_url = format!("{base_url}table");
    start_run(
        connection,
        site,
        run_id,
        &json!({ "timeout": { "action": 500 } }),
        checks,
    )?;
    if let Some(page) = new_page(connection, run_id, checks)? {
        let page_id = json!(page.page_id);
        if goto_page(
            connection,
            &page_id,
            &table_url,
            checks,
            "the 200-cell table page",
        )? {
            let loc = |selector: &str| json!({ "page_id": page_id, "selector": selector });

            // 200-cell table read via allTextContents, allInnerTexts, count.
            let expected: Vec<String> = (1..=20)
                .flat_map(|r| (1..=10).map(move |c| format!("R{r}C{c}")))
                .collect();
            let count = connection.call(
                LOCATOR_COUNT.name,
                &json!({ "locator": loc("#grid-200 td") }),
            )?;
            checks.check(
                "`locator.count` reports 200 table cells",
                count["result"]["count"] == json!(200),
            );
            let all_tc = connection.call(
                LOCATOR_ALL_TEXT_CONTENTS.name,
                &json!({ "locator": loc("#grid-200 td") }),
            )?;
            checks.check(
                "`locator.all_text_contents` returns all 200 cells in order",
                all_tc["result"]["values"] == json!(expected),
            );
            let all_it = connection.call(
                LOCATOR_ALL_INNER_TEXTS.name,
                &json!({ "locator": loc("#grid-200 td") }),
            )?;
            checks.check(
                "`locator.all_inner_texts` returns all 200 cells in order",
                all_it["result"]["values"] == json!(expected),
            );

            // Absent non-waiting reads answer immediately.
            let absent = loc("#never-present");
            let started = Instant::now();
            let vis = connection.call(LOCATOR_IS_VISIBLE.name, &json!({ "locator": absent }))?;
            let hid = connection.call(LOCATOR_IS_HIDDEN.name, &json!({ "locator": absent }))?;
            let cnt = connection.call(LOCATOR_COUNT.name, &json!({ "locator": absent }))?;
            let empty_tc = connection.call(
                LOCATOR_ALL_TEXT_CONTENTS.name,
                &json!({ "locator": absent }),
            )?;
            let empty_it =
                connection.call(LOCATOR_ALL_INNER_TEXTS.name, &json!({ "locator": absent }))?;
            checks.check(
                "absent `is_visible`, `is_hidden`, `count`, and `all*` answer immediately",
                vis["result"]["value"] == json!(false)
                    && hid["result"]["value"] == json!(true)
                    && cnt["result"]["count"] == json!(0)
                    && empty_tc["result"]["values"] == json!([])
                    && empty_it["result"]["values"] == json!([])
                    && started.elapsed() < Duration::from_secs(2),
            );

            // Single-element content getters and absent attribute = null.
            let tc = connection.call(
                LOCATOR_TEXT_CONTENT.name,
                &json!({ "locator": loc("#text-sample") }),
            )?;
            checks.check(
                "`locator.text_content` includes hidden child text",
                tc["result"]["value"] == json!("Visible SecretHidden Bold"),
            );
            let it = connection.call(
                LOCATOR_INNER_TEXT.name,
                &json!({ "locator": loc("#text-sample") }),
            )?;
            checks.check(
                "`locator.inner_text` returns rendered text",
                it["result"]["value"] == json!("Visible Bold"),
            );
            let ih = connection.call(
                LOCATOR_INNER_HTML.name,
                &json!({ "locator": loc("#html-sample") }),
            )?;
            checks.check(
                "`locator.inner_html` returns element HTML",
                ih["result"]["value"] == json!("<em>Hello</em> <span>World</span>"),
            );
            let missing_attr = connection.call(
                LOCATOR_GET_ATTRIBUTE.name,
                &json!({ "locator": loc("#attr-el"), "name": "data-missing" }),
            )?;
            checks.check(
                "`locator.get_attribute` returns explicit `null` for absent attribute",
                missing_attr["result"] == json!({ "value": null }),
            );
            let present_attr = connection.call(
                LOCATOR_GET_ATTRIBUTE.name,
                &json!({ "locator": loc("#attr-el"), "name": "data-present" }),
            )?;
            checks.check(
                "`locator.get_attribute` returns attribute value when present",
                present_attr["result"]["value"] == json!("yes"),
            );

            // input_value, bounding_box, and state questions (with <label> retargeting & wrong-kind checks).
            let iv = connection.call(
                LOCATOR_INPUT_VALUE.name,
                &json!({ "locator": loc("#name-label") }),
            )?;
            checks.check(
                "`locator.input_value` follows `<label>` to its control",
                iv["result"]["value"] == json!("Alice"),
            );
            let bad_iv = connection.call(
                LOCATOR_INPUT_VALUE.name,
                &json!({ "locator": loc("#plain") }),
            )?;
            checks.check(
                "`locator.input_value` fails with `target_unsupported` on `<div>`",
                bad_iv["error"]["data"]["code"] == json!(TARGET_UNSUPPORTED.name),
            );

            let bbox = connection.call(
                LOCATOR_BOUNDING_BOX.name,
                &json!({ "locator": loc("#box-target") }),
            )?;
            let hidden_bbox = connection.call(
                LOCATOR_BOUNDING_BOX.name,
                &json!({ "locator": loc("#hidden-box") }),
            )?;
            checks.check(
                "`locator.bounding_box` returns geometry when visible and `null` when hidden",
                bbox["result"]["value"]["width"] == json!(120.0)
                    && bbox["result"]["value"]["height"] == json!(40.0)
                    && hidden_bbox["result"] == json!({ "value": null }),
            );

            let enabled = connection.call(
                LOCATOR_IS_ENABLED.name,
                &json!({ "locator": loc("#enabled-btn") }),
            )?;
            let disabled = connection.call(
                LOCATOR_IS_DISABLED.name,
                &json!({ "locator": loc("#disabled-label") }),
            )?;
            let checked = connection.call(
                LOCATOR_IS_CHECKED.name,
                &json!({ "locator": loc("#cb-label") }),
            )?;
            let bad_checked = connection.call(
                LOCATOR_IS_CHECKED.name,
                &json!({ "locator": loc("#plain") }),
            )?;
            let editable = connection.call(
                LOCATOR_IS_EDITABLE.name,
                &json!({ "locator": loc("#user-name") }),
            )?;
            let readonly_editable = connection.call(
                LOCATOR_IS_EDITABLE.name,
                &json!({ "locator": loc("#ro-input") }),
            )?;
            checks.check(
                "`is_enabled`, `is_disabled`, `is_checked`, and `is_editable` match element state",
                enabled["result"]["value"] == json!(true)
                    && disabled["result"]["value"] == json!(true)
                    && checked["result"]["value"] == json!(true)
                    && bad_checked["error"]["data"]["code"] == json!(TARGET_UNSUPPORTED.name)
                    && editable["result"]["value"] == json!(true)
                    && readonly_editable["result"]["value"] == json!(false),
            );

            let ambig = connection.call(
                LOCATOR_TEXT_CONTENT.name,
                &json!({ "locator": loc(".dup-cell") }),
            )?;
            checks.check(
                "single-element getter raises `target_not_unique` on persistent ambiguity",
                ambig["error"]["data"]["code"] == json!(TARGET_NOT_UNIQUE.name),
            );
        }
    }
    finish_run(connection, run_id)
}

pub(super) fn virtualized_list_read_no_scroll(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let (task, run_id) = ("actionability/36", "conformance-virtualized-list-read");
    let Some(url) = site.start_url(task).map(str::to_owned) else {
        checks.check(format!("the Proving ground serves `{task}`"), false);
        return Ok(());
    };
    start_run(connection, site, run_id, &json!({}), checks)?;
    if let Some(page) = new_page(connection, run_id, checks)? {
        let page_id = json!(page.page_id);
        if goto_page(
            connection,
            &page_id,
            &url,
            checks,
            "the Proving ground virtualized list",
        )? {
            let rows = json!({ "page_id": page_id, "selector": ".vrow" });
            let declared = connection.call(
                LOCATOR_GET_ATTRIBUTE.name,
                &json!({
                    "locator": { "page_id": page_id, "selector": "#scroller" },
                    "name": "aria-rowcount",
                }),
            )?;
            let count = connection.call(LOCATOR_COUNT.name, &json!({ "locator": rows }))?;
            let rendered = count["result"]["count"].as_u64().unwrap_or(0);
            let all_tc =
                connection.call(LOCATOR_ALL_TEXT_CONTENTS.name, &json!({ "locator": rows }))?;
            let all_it =
                connection.call(LOCATOR_ALL_INNER_TEXTS.name, &json!({ "locator": rows }))?;
            let below = connection.call(
                LOCATOR_BOUNDING_BOX.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#below-fold" } }),
            )?;
            let scroll = connection.call(
                PAGE_EVALUATE.name,
                &json!({
                    "page_id": page_id,
                    "function": "() => ({ top: document.getElementById('scroller').scrollTop, y: window.scrollY, events: window.__scrollEvents })",
                    "world": "isolated",
                }),
            )?;
            checks.check(
                "virtualized list declares 1,000 rows while reads return only rendered rows without scrolling",
                declared["result"]["value"] == json!("1000")
                    && (5..50).contains(&rendered)
                    && all_tc["result"]["values"].as_array().map(Vec::len)
                        == usize::try_from(rendered).ok()
                    && all_it["result"]["values"] == all_tc["result"]["values"]
                    && below["result"]["value"]["y"].as_f64().unwrap_or(0.0) > 1500.0
                    && scroll["result"]["value"] == json!({ "top": 0, "y": 0, "events": 0 }),
            );
        }
    }
    finish_run(connection, run_id)
}
