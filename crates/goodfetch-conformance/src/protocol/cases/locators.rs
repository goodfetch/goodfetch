//! Page API conformance cases for Playwright locator constructors, XPath,
//! `locator.test_id_attribute` scoping, open and closed shadow roots, and
//! `locator.evaluate` (ADR 0085, ADR 0121; spec #576, tickets #3275, #3286).
//!
//! Size: one concern, the locator conformance suite's `Case` table and the
//! assertions its selector, shadow-root, frame-locator, and `locator.evaluate`
//! cases share against the proving ground.

mod actions;
mod reads;
mod uploads;

use std::time::{Duration, Instant};

use goodfetch_protocol::journey::TaskId;
use goodfetch_protocol::page::aria_snapshot::LOCATOR_ARIA_SNAPSHOT;
use goodfetch_protocol::page::functions::{
    LOCATOR_EVALUATE, LOCATOR_EVALUATE_ALL, PAGE_EVALUATE, PAGE_FUNCTION_FAILED,
    PAGE_VALUE_INVALID, PageFunctionFailedDetails, PageValueInvalidDetails,
};
use goodfetch_protocol::page::session::{RUN_NEW_SESSION, SESSION_NEW_PAGE};
use goodfetch_protocol::page::waits::LOCATOR_WAIT_FOR;
use goodfetch_protocol::page::{
    FrameLocator, LOCATOR_CLICK, LOCATOR_COUNT, LOCATOR_IS_HIDDEN, LOCATOR_IS_VISIBLE, Locator,
    PAGE_GOTO, RUN_NEW_PAGE, SELECTOR_INVALID, SelectorInvalidDetails, TARGET_NOT_UNIQUE,
    TargetNotUniqueDetails,
};
use goodfetch_protocol::result_document::OracleOutcome;
use serde_json::{Value, json};

use super::{CLEAN_UP_HOST, Checks, Site, finish_run, new_page, poll, run_trace, start_run};
use crate::EngineTarget;
use crate::protocol::connection::{Connection, Gone};
use crate::proving_ground::Submission;

const EFFECT_WAIT: Duration = Duration::from_secs(10);

/// A case of `locators.*`, by its ID in `conformance/page/cases.toml`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Case {
    ConstructorsMatchLikePlaywright,
    TestIdAttributeScopedToRunSessionAndPage,
    OpenShadowRootsAndXpath,
    SelectorRulesRejectPlaywrightEngines,
    ClosedShadowRoots,
    LocatorEvaluateClosedShadow,
    StrictQuestionsAndNarrowing,
    WrongKindAndLabelFollowing,
    ForceAndProvenance,
    EveryActionThroughGuard,
    FrameLocatorsAcrossFrames,
    SetInputFilesUploads,
    FileChooserEventAndSetFiles,
    GettersAndAllReads,
    VirtualizedListReadNoScroll,
}

impl Case {
    pub(super) fn from_id(id: &str) -> Option<Self> {
        Some(match id {
            "locator-constructors-match-like-playwright" => Self::ConstructorsMatchLikePlaywright,
            "test-id-attribute-is-scoped-to-run-session-and-page" => {
                Self::TestIdAttributeScopedToRunSessionAndPage
            }
            "css-and-get-by-pierce-open-shadow-roots-while-xpath-does-not" => {
                Self::OpenShadowRootsAndXpath
            }
            "playwright-selector-engines-and-extensions-fail-with-selector-invalid" => {
                Self::SelectorRulesRejectPlaywrightEngines
            }
            "closed-shadow-roots-match-click-and-strict-count-without-exposing-shadow-root" => {
                Self::ClosedShadowRoots
            }
            "locator-evaluate-reaches-closed-shadow-roots-in-either-world" => {
                Self::LocatorEvaluateClosedShadow
            }
            "non-waiting-questions-raise-target-not-unique-at-once-and-narrowing-answers" => {
                Self::StrictQuestionsAndNarrowing
            }
            "wrong-kind-targets-raise-target-unsupported-at-once-after-following-label" => {
                Self::WrongKindAndLabelFollowing
            }
            "force-acts-through-cover-keeps-uniqueness-and-marks-provenance-unguarded" => {
                Self::ForceAndProvenance
            }
            "every-locator-action-runs-through-the-guard-on-proving-ground-pages" => {
                Self::EveryActionThroughGuard
            }
            "frame-locators-reach-same-origin-and-cross-origin-frames-and-round-trip-owner" => {
                Self::FrameLocatorsAcrossFrames
            }
            "set-input-files-uploads-streamed-in-memory-and-path-files-to-the-proving-ground" => {
                Self::SetInputFilesUploads
            }
            "file-chooser-event-intercepts-dialog-and-set-files-sets-chosen-files" => {
                Self::FileChooserEventAndSetFiles
            }
            "getters-and-all-reads-answer-200-cell-table-in-one-round-trip-and-absent-attribute-is-null" => {
                Self::GettersAndAllReads
            }
            "virtualized-list-read-returns-only-rendered-rows-without-scrolling" => {
                Self::VirtualizedListReadNoScroll
            }
            _ => return None,
        })
    }

    pub(super) fn run(
        self,
        connection: &mut Connection,
        target: &EngineTarget,
        site: &Site,
        checks: &mut Checks,
    ) -> Result<(), Gone> {
        match self {
            Self::ConstructorsMatchLikePlaywright => {
                constructors_match_like_playwright(connection, site, checks)
            }
            Self::TestIdAttributeScopedToRunSessionAndPage => {
                test_id_attribute_scoping(connection, site, checks)
            }
            Self::OpenShadowRootsAndXpath => open_shadow_roots_and_xpath(connection, site, checks),
            Self::SelectorRulesRejectPlaywrightEngines => {
                selector_rules_reject_playwright_engines(connection, site, checks)
            }
            Self::ClosedShadowRoots => closed_shadow_roots(connection, site, checks),
            Self::LocatorEvaluateClosedShadow => {
                locator_evaluate_closed_shadow(connection, target, site, checks)
            }
            Self::StrictQuestionsAndNarrowing => {
                strict_questions_and_narrowing(connection, site, checks)
            }
            Self::WrongKindAndLabelFollowing => {
                actions::wrong_kind_and_label_following(connection, site, checks)
            }
            Self::ForceAndProvenance => {
                actions::force_and_provenance(connection, target, site, checks)
            }
            Self::EveryActionThroughGuard => {
                actions::every_action_through_guard(connection, site, checks)
            }
            Self::FrameLocatorsAcrossFrames => {
                frame_locators_across_frames(connection, site, checks)
            }
            Self::SetInputFilesUploads => {
                uploads::set_input_files_uploads(connection, target, site, checks)
            }
            Self::FileChooserEventAndSetFiles => {
                uploads::file_chooser_event_and_set_files(connection, site, checks)
            }
            Self::GettersAndAllReads => reads::getters_and_all_reads(connection, site, checks),
            Self::VirtualizedListReadNoScroll => {
                reads::virtualized_list_read_no_scroll(connection, site, checks)
            }
        }
    }
}

fn eval_ids(connection: &mut Connection, locator: &Value) -> Result<Vec<String>, Gone> {
    let answer = connection.call(
        LOCATOR_EVALUATE_ALL.name,
        &json!({
            "locator": locator,
            "function": "(els) => els.map(el => el.id || el.textContent.trim())",
            "world": "isolated",
        }),
    )?;
    let list = answer["result"]["value"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    Ok(list
        .into_iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect())
}

fn goto_locators(
    connection: &mut Connection,
    page_id: &Value,
    url: &str,
    checks: &mut Checks,
) -> Result<bool, Gone> {
    let went = connection.call(PAGE_GOTO.name, &json!({ "page_id": page_id, "url": url }))?;
    let ok = went["result"]["response"]["status"] == 200;
    checks.check("`page.goto` loads the locators page", ok);
    Ok(ok)
}

#[expect(
    clippy::too_many_lines,
    reason = "single conformance case covering all 7 Playwright locator constructors, XPath, and trusted click"
)]
fn constructors_match_like_playwright(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let (task, run_id) = ("actionability/35", "conformance-locators-constructors");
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
        if goto_locators(connection, &page_id, &url, checks)? {
            let cases: &[(&str, Value, &[&str])] = &[
                (
                    "getByRole(button, name: 'save') is case-insensitive substring",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "role", "role": "button", "name": "save" } }),
                    &["save-btn", "save-exact", "shadow-btn"],
                ),
                (
                    "getByRole(button, name: 'Save', exact: true) matches whole case-sensitively",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "role", "role": "button", "name": "Save", "exact": true } }),
                    &["save-exact"],
                ),
                (
                    "getByRole(button, name: 'save', exact: true) rejects wrong case",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "role", "role": "button", "name": "save", "exact": true } }),
                    &[],
                ),
                (
                    "getByRole(button, pressed: true) matches aria-pressed=true",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "role", "role": "button", "pressed": true } }),
                    &["save-exact"],
                ),
                (
                    "getByRole(button, disabled: true) matches disabled button",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "role", "role": "button", "disabled": true } }),
                    &["disabled-btn"],
                ),
                (
                    "getByRole excludes hidden elements by default",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "role", "role": "button", "name": "Hidden Action" } }),
                    &[],
                ),
                (
                    "getByRole includeHidden: true finds hidden elements",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "role", "role": "button", "name": "Hidden Action", "include_hidden": true } }),
                    &["hidden-btn"],
                ),
                (
                    "getByRole(heading, level: 2) matches h2",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "role", "role": "heading", "level": 2 } }),
                    &["Sub Section"],
                ),
                (
                    "getByRole(checkbox, checked: true) matches checked checkbox",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "role", "role": "checkbox", "checked": true } }),
                    &["agree-cb"],
                ),
                (
                    "getByRole(link, name: 'documentation') matches link",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "role", "role": "link", "name": "documentation" } }),
                    &["docs-link"],
                ),
                (
                    "getByText normalizes whitespace and matches case-insensitively",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "text", "text": "hello world" } }),
                    &["text-hello", "text-hello-sub"],
                ),
                (
                    "getByText exact: true matches whole normalized text",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "text", "text": "Hello World", "exact": true } }),
                    &["text-hello"],
                ),
                (
                    "getByLabel matches <label for>",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "label", "text": "email address" } }),
                    &["email-input"],
                ),
                (
                    "getByLabel matches wrapping <label>",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "label", "text": "Display Name", "exact": true } }),
                    &["name-input"],
                ),
                (
                    "getByLabel matches aria-labelledby",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "label", "text": "Access Code" } }),
                    &["code-input"],
                ),
                (
                    "getByLabel matches aria-label",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "label", "text": "filter items" } }),
                    &["search-input"],
                ),
                (
                    "getByPlaceholder matches case-insensitive substring",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "placeholder", "text": "enter your" } }),
                    &["name-input"],
                ),
                (
                    "getByAltText matches alt attribute",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "alt_text", "text": "mascot" } }),
                    &["brand-img"],
                ),
                (
                    "getByTitle matches title attribute",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "title", "text": "save changes" } }),
                    &["save-btn"],
                ),
                (
                    "getByTestId matches exact data-testid",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "test_id", "test_id": "save-default" } }),
                    &["save-btn"],
                ),
                (
                    "getByTestId is case-sensitive",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "test_id", "test_id": "SAVE-DEFAULT" } }),
                    &[],
                ),
                (
                    "XPath // finds light DOM element",
                    json!({ "page_id": page_id, "selector": "//button[@id='save-btn']" }),
                    &["save-btn"],
                ),
                (
                    "XPath xpath= prefix finds light DOM element",
                    json!({ "page_id": page_id, "selector": "xpath=//a[@id='docs-link']" }),
                    &["docs-link"],
                ),
                (
                    "XPath .. resolves parent from chained locator",
                    json!({ "page_id": page_id, "selector": "#text-hello", "steps": [{ "kind": "locator", "locator": { "selector": ".." } }] }),
                    &["text-wrap"],
                ),
            ];
            for (label, locator, expected) in cases {
                let actual = eval_ids(connection, locator)?;
                let want: Vec<String> = expected.iter().map(|s| (*s).to_owned()).collect();
                checks.check(format!("{label} (got {actual:?})"), actual == want);
            }

            let click_id = connection.request(
                LOCATOR_CLICK.name,
                &json!({
                    "locator": {
                        "page_id": page_id,
                        "selector": "",
                        "by": { "kind": "role", "role": "button", "name": "Save Draft", "exact": true }
                    }
                }),
            )?;
            let clicked = connection.browser_answer(click_id)?.message;
            checks.check(
                "clicking via getByRole lands cleanly",
                clicked.get("result").is_some(),
            );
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
                "the oracle verifies the trusted click on `#save-btn`",
                verdict.ok() == Some(OracleOutcome::Verified),
            );
        }
    }
    finish_run(connection, run_id)
}

#[expect(
    clippy::too_many_lines,
    reason = "single conformance case checking Run -> Session -> Page scoping and cross-Run isolation"
)]
fn test_id_attribute_scoping(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let (task, run_a, run_b) = (
        "actionability/35",
        "conformance-testid-scope-a",
        "conformance-testid-scope-b",
    );
    let Some(url) = site.start_url(task).map(str::to_owned) else {
        checks.check(format!("the Proving ground serves `{task}`"), false);
        return Ok(());
    };
    start_run(
        connection,
        site,
        run_a,
        &json!({ "locator": { "test_id_attribute": "data-qa" } }),
        checks,
    )?;
    if let Some(run_page) = new_page(connection, run_a, checks)? {
        let run_page_id = json!(run_page.page_id);
        if goto_locators(connection, &run_page_id, &url, checks)? {
            let qa = eval_ids(
                connection,
                &json!({ "page_id": run_page_id, "selector": "", "by": { "kind": "test_id", "test_id": "save-qa" } }),
            )?;
            let def = eval_ids(
                connection,
                &json!({ "page_id": run_page_id, "selector": "", "by": { "kind": "test_id", "test_id": "save-default" } }),
            )?;
            checks.check(
                "Run-scoped locator.test_id_attribute=data-qa matches data-qa and not data-testid",
                qa == vec!["save-btn"] && def.is_empty(),
            );
        }

        // Session overrides Run back to data-testid.
        let session_reply = connection.call(
            RUN_NEW_SESSION.name,
            &json!({
                "run_id": run_a,
                "settings": { "locator": { "test_id_attribute": "data-testid" } }
            }),
        )?;
        let session_id = session_reply["result"]["session_id"].clone();
        checks.check(
            "`run.new_session` opens with overridden test_id_attribute",
            session_id.is_string(),
        );
        if session_id.is_string() {
            let s_page_reply =
                connection.call(SESSION_NEW_PAGE.name, &json!({ "session_id": session_id }))?;
            let s_page_id = s_page_reply["result"]["page_id"].clone();
            if s_page_id.is_string() && goto_locators(connection, &s_page_id, &url, checks)? {
                let def = eval_ids(
                    connection,
                    &json!({ "page_id": s_page_id, "selector": "", "by": { "kind": "test_id", "test_id": "save-default" } }),
                )?;
                let qa = eval_ids(
                    connection,
                    &json!({ "page_id": s_page_id, "selector": "", "by": { "kind": "test_id", "test_id": "save-qa" } }),
                )?;
                checks.check(
                    "Session-scoped locator.test_id_attribute=data-testid overrides Run",
                    def == vec!["save-btn"] && qa.is_empty(),
                );

                // Page overrides Session back to data-qa without affecting sibling page.
                let p_page_reply = connection.call(
                    SESSION_NEW_PAGE.name,
                    &json!({
                        "session_id": session_id,
                        "settings": { "locator": { "test_id_attribute": "data-qa" } }
                    }),
                )?;
                let p_page_id = p_page_reply["result"]["page_id"].clone();
                if p_page_id.is_string() && goto_locators(connection, &p_page_id, &url, checks)? {
                    let p_qa = eval_ids(
                        connection,
                        &json!({ "page_id": p_page_id, "selector": "", "by": { "kind": "test_id", "test_id": "save-qa" } }),
                    )?;
                    let sibling_def = eval_ids(
                        connection,
                        &json!({ "page_id": s_page_id, "selector": "", "by": { "kind": "test_id", "test_id": "save-default" } }),
                    )?;
                    checks.check(
                        "Page-scoped locator.test_id_attribute=data-qa overrides only that page",
                        p_qa == vec!["save-btn"] && sibling_def == vec!["save-btn"],
                    );
                }
            }
        }
    }

    // A second Run with default settings is completely unaffected (no global registry).
    start_run(connection, site, run_b, &json!({}), checks)?;
    let b_page_reply = connection.call(RUN_NEW_PAGE.name, &json!({ "run_id": run_b }))?;
    let b_page_id = b_page_reply["result"]["page_id"].clone();
    if b_page_id.is_string() && goto_locators(connection, &b_page_id, &url, checks)? {
        let def = eval_ids(
            connection,
            &json!({ "page_id": b_page_id, "selector": "", "by": { "kind": "test_id", "test_id": "save-default" } }),
        )?;
        let qa = eval_ids(
            connection,
            &json!({ "page_id": b_page_id, "selector": "", "by": { "kind": "test_id", "test_id": "save-qa" } }),
        )?;
        checks.check(
            "a separate Run keeps default data-testid with no global bleed",
            def == vec!["save-btn"] && qa.is_empty(),
        );
    }
    finish_run(connection, run_b)?;
    finish_run(connection, run_a)
}

fn open_shadow_roots_and_xpath(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let (task, run_id) = ("actionability/35", "conformance-locators-shadow");
    let Some(url) = site.start_url(task).map(str::to_owned) else {
        checks.check(format!("the Proving ground serves `{task}`"), false);
        return Ok(());
    };
    start_run(connection, site, run_id, &json!({}), checks)?;
    if let Some(page) = new_page(connection, run_id, checks)? {
        let page_id = json!(page.page_id);
        if goto_locators(connection, &page_id, &url, checks)? {
            let cases: &[(&str, Value, &[&str])] = &[
                (
                    "CSS pierces open shadow root",
                    json!({ "page_id": page_id, "selector": "#shadow-btn" }),
                    &["shadow-btn"],
                ),
                (
                    "getByRole pierces open shadow root",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "role", "role": "button", "name": "Shadow Save" } }),
                    &["shadow-btn"],
                ),
                (
                    "getByText pierces open shadow root",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "text", "text": "Inside Open Shadow" } }),
                    &["shadow-text"],
                ),
                (
                    "getByLabel pierces open shadow root",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "label", "text": "Shadow Email" } }),
                    &["shadow-input"],
                ),
                (
                    "getByPlaceholder pierces open shadow root",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "placeholder", "text": "shadow@example.com" } }),
                    &["shadow-input"],
                ),
                (
                    "getByAltText pierces open shadow root",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "alt_text", "text": "Shadow Logo" } }),
                    &["shadow-img"],
                ),
                (
                    "getByTitle pierces open shadow root",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "title", "text": "Shadow tooltip" } }),
                    &["shadow-btn"],
                ),
                (
                    "getByTestId pierces open shadow root",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "test_id", "test_id": "shadow-save" } }),
                    &["shadow-btn"],
                ),
                (
                    "XPath // does NOT pierce open shadow root",
                    json!({ "page_id": page_id, "selector": "//button[@id='shadow-btn']" }),
                    &[],
                ),
                (
                    "XPath xpath= does NOT pierce open shadow root",
                    json!({ "page_id": page_id, "selector": "xpath=//span[@id='shadow-text']" }),
                    &[],
                ),
            ];
            for (label, locator, expected) in cases {
                let actual = eval_ids(connection, locator)?;
                let want: Vec<String> = expected.iter().map(|s| (*s).to_owned()).collect();
                checks.check(format!("{label} (got {actual:?})"), actual == want);
            }
        }
    }
    finish_run(connection, run_id)
}

fn selector_rules_reject_playwright_engines(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let (task, run_id) = ("actionability/35", "conformance-selector-invalid");
    let Some(url) = site.start_url(task).map(str::to_owned) else {
        checks.check(format!("the Proving ground serves `{task}`"), false);
        return Ok(());
    };
    start_run(connection, site, run_id, &json!({}), checks)?;
    if let Some(page) = new_page(connection, run_id, checks)? {
        let page_id = json!(page.page_id);
        if goto_locators(connection, &page_id, &url, checks)? {
            let rejected: &[(&str, &str)] = &[
                ("text=Save Draft", "getByText"),
                ("button:has-text('Save')", "hasText"),
                ("div >> button", ".locator("),
                ("role=button[name='Save']", "getByRole"),
                ("internal:role=button", "getByRole"),
                ("button:visible", "visible: true"),
                (":nth-match(button, 1)", "nth("),
            ];
            for &(selector, expected_fix) in rejected {
                let click_reply = connection.call(
                    LOCATOR_CLICK.name,
                    &json!({ "locator": { "page_id": page_id, "selector": selector } }),
                )?;
                let data = &click_reply["error"]["data"];
                let details = serde_json::from_value::<SelectorInvalidDetails>(data.clone()).ok();
                checks.check(
                    format!(
                        "`locator.click` rejects `{selector}` with `{}` naming `{expected_fix}`",
                        SELECTOR_INVALID.name
                    ),
                    data["code"] == SELECTOR_INVALID.name
                        && details.as_ref().is_some_and(|d| {
                            d.selector == selector && d.fix.contains(expected_fix)
                        }),
                );
            }
            // Standard CSS `:has()` and `:is()` remain accepted.
            let accepted = eval_ids(
                connection,
                &json!({ "page_id": page_id, "selector": ":is(button#save-btn, a#docs-link)" }),
            )?;
            checks.check(
                "standard CSS `:is()` is accepted",
                accepted == vec!["save-btn", "docs-link"],
            );
            let has_accepted = eval_ids(
                connection,
                &json!({ "page_id": page_id, "selector": "div:has(> #text-hello)" }),
            )?;
            checks.check(
                "standard CSS `:has()` is accepted",
                has_accepted == vec!["text-wrap"],
            );
        }
    }
    finish_run(connection, run_id)
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous conformance harness measures wall-clock latency to assert immediate refusal"
)]
fn strict_questions_and_narrowing(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let (task, run_id) = ("actionability/34", "conformance-strict-questions");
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
        if goto_locators(connection, &page_id, &url, checks)? {
            for method in [LOCATOR_IS_VISIBLE.name, LOCATOR_IS_HIDDEN.name] {
                let started = Instant::now();
                let reply = connection.call(
                    method,
                    &json!({ "locator": { "page_id": page_id, "selector": "#items li" } }),
                )?;
                let elapsed = started.elapsed();
                let data = &reply["error"]["data"];
                let details = serde_json::from_value::<TargetNotUniqueDetails>(data.clone()).ok();
                checks.check(
                    format!(
                        "`{method}` on ambiguous locator raises `{}` immediately",
                        TARGET_NOT_UNIQUE.name
                    ),
                    data["code"] == TARGET_NOT_UNIQUE.name
                        && elapsed < Duration::from_secs(3)
                        && details.as_ref().is_some_and(|d| {
                            d.matches.len() == 4 && d.elapsed == 0 && d.limit.is_none()
                        }),
                );
            }

            let narrowed: &[(&str, Value, bool, bool)] = &[
                (
                    "first() answers visible=true, hidden=false",
                    json!({ "page_id": page_id, "selector": "#items li", "steps": [{ "kind": "first" }] }),
                    true,
                    false,
                ),
                (
                    "last() (#hidden-second) answers visible=false, hidden=true",
                    json!({ "page_id": page_id, "selector": "#items li", "steps": [{ "kind": "last" }] }),
                    false,
                    true,
                ),
                (
                    "nth(1) (#second-a) answers visible=true, hidden=false",
                    json!({ "page_id": page_id, "selector": "#items li", "steps": [{ "kind": "nth", "index": 1 }] }),
                    true,
                    false,
                ),
                (
                    "nth(-1) (#hidden-second) answers visible=false, hidden=true",
                    json!({ "page_id": page_id, "selector": "#items li", "steps": [{ "kind": "nth", "index": -1 }] }),
                    false,
                    true,
                ),
                (
                    "absent locator answers visible=false, hidden=true immediately",
                    json!({ "page_id": page_id, "selector": "#does-not-exist" }),
                    false,
                    true,
                ),
            ];
            for (label, locator, want_visible, want_hidden) in narrowed {
                let vis =
                    connection.call(LOCATOR_IS_VISIBLE.name, &json!({ "locator": locator }))?;
                let hid =
                    connection.call(LOCATOR_IS_HIDDEN.name, &json!({ "locator": locator }))?;
                checks.check(
                    format!("{label} (vis={vis}, hid={hid})"),
                    vis["result"]["value"] == json!(want_visible)
                        && hid["result"]["value"] == json!(want_hidden),
                );
            }

            check_locator_count(connection, &page_id, checks)?;
        }
    }
    finish_run(connection, run_id)
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous conformance harness measures wall-clock latency to assert immediate answer"
)]
fn check_locator_count(
    connection: &mut Connection,
    page_id: &Value,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let started = Instant::now();
    let ambiguous_count = connection.call(
        LOCATOR_COUNT.name,
        &json!({ "locator": { "page_id": page_id, "selector": "#items li" } }),
    )?;
    let count_elapsed = started.elapsed();
    checks.check(
        format!(
            "`{}` on ambiguous locator answers 4 immediately without raising `{}` (got {ambiguous_count})",
            LOCATOR_COUNT.name, TARGET_NOT_UNIQUE.name
        ),
        ambiguous_count["result"]["count"] == json!(4) && count_elapsed < Duration::from_secs(3),
    );
    let absent_count = connection.call(
        LOCATOR_COUNT.name,
        &json!({ "locator": { "page_id": page_id, "selector": "#does-not-exist" } }),
    )?;
    checks.check(
        format!(
            "`{}` on absent locator answers 0 immediately (got {absent_count})",
            LOCATOR_COUNT.name
        ),
        absent_count["result"]["count"] == json!(0),
    );
    let narrowed_count = connection.call(
        LOCATOR_COUNT.name,
        &json!({ "locator": { "page_id": page_id, "selector": "#items li", "steps": [{ "kind": "first" }] } }),
    )?;
    checks.check(
        format!(
            "`{}` on narrowed first() locator answers 1 (got {narrowed_count})",
            LOCATOR_COUNT.name
        ),
        narrowed_count["result"]["count"] == json!(1),
    );
    Ok(())
}

/// Covers `story:5-15`: frame locators reach same-origin (`navigation/4`) and
/// cross-origin out-of-process (`navigation/5`) iframes of the Proving ground,
/// support selector-less `frameLocator()`, and round-trip `contentFrame()` and
/// `owner()` across wire locators.
#[expect(
    clippy::too_many_lines,
    reason = "single conformance case exercising same-origin iframe, cross-origin OOPIF, owner/contentFrame round-trip, and selector-less frameLocator"
)]
fn frame_locators_across_frames(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let run_id = "conformance-frame-locators";
    let Some(same_origin_url) = site.start_url("navigation/4").map(str::to_owned) else {
        checks.check("the Proving ground serves `navigation/4`", false);
        return Ok(());
    };
    let Some(cross_origin_url) = site.start_url("navigation/5").map(str::to_owned) else {
        checks.check("the Proving ground serves `navigation/5`", false);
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
        let page_id = page.page_id.clone();
        let page_id_json = json!(page.page_id);

        // 1. Same-origin iframe (`navigation/4`) + contentFrame()/owner() round-trip.
        if goto_locators(connection, &page_id_json, &same_origin_url, checks)? {
            let owner_locator = Locator::new(page_id.clone(), "#frame");
            let frame = owner_locator.content_frame();
            let round_tripped_owner = frame.owner();
            checks.check(
                "`contentFrame()` and `owner()` round-trip the owner locator",
                round_tripped_owner == owner_locator,
            );
            let owner_vis = connection.call(
                LOCATOR_IS_VISIBLE.name,
                &json!({ "locator": round_tripped_owner }),
            )?;
            checks.check(
                "round-tripped `owner()` locator finds the visible `<iframe>` element",
                owner_vis["result"]["value"] == json!(true),
            );

            let confirm = frame.locator("#confirm");
            let waited = connection.call(
                LOCATOR_WAIT_FOR.name,
                &json!({ "locator": confirm, "state": "visible" }),
            )?;
            checks.check(
                "`locator.wait_for` finds `#confirm` inside the same-origin iframe",
                waited.get("result").is_some(),
            );

            let count = connection.call(LOCATOR_COUNT.name, &json!({ "locator": confirm }))?;
            checks.check(
                "`locator.count` returns 1 inside the same-origin iframe",
                count["result"]["count"] == json!(1),
            );

            let ids = eval_ids(connection, &json!(confirm))?;
            checks.check(
                "`locator.evaluate_all` reads `#confirm` inside the same-origin iframe",
                ids == vec!["confirm"],
            );

            let click_id =
                connection.request(LOCATOR_CLICK.name, &json!({ "locator": confirm }))?;
            let clicked = connection.browser_answer(click_id)?.message;
            checks.check(
                "`locator.click` lands inside the same-origin iframe",
                clicked.get("result").is_some(),
            );

            let task_id = TaskId::try_from("navigation/4".to_owned()).expect("valid task id");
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
                "the oracle verifies the trusted click inside the same-origin iframe (`navigation/4`)",
                verdict.ok() == Some(OracleOutcome::Verified),
            );
        }

        // 2. Cross-origin out-of-process iframe (`navigation/5`) via selector-less & named frameLocator.
        if goto_locators(connection, &page_id_json, &cross_origin_url, checks)? {
            let oopif_frame = FrameLocator::new(page_id.clone(), Some("#frame"));
            let oopif_owner = oopif_frame.owner();
            let oopif_round_trip = oopif_owner.content_frame();
            checks.check(
                "OOPIF `owner().contentFrame()` round-trips the frame chain",
                oopif_round_trip == oopif_frame,
            );

            let any_confirm = FrameLocator::new(page_id.clone(), None).locator("#confirm");
            let waited = connection.call(
                LOCATOR_WAIT_FOR.name,
                &json!({ "locator": any_confirm, "state": "visible" }),
            )?;
            checks.check(
                "selector-less `frameLocator()` reaches `#confirm` inside the cross-origin OOPIF",
                waited.get("result").is_some(),
            );

            let confirm = oopif_round_trip.locator("#confirm");
            let ids = eval_ids(connection, &json!(confirm))?;
            checks.check(
                "`locator.evaluate_all` reads `#confirm` inside the cross-origin OOPIF",
                ids == vec!["confirm"],
            );

            let click_id =
                connection.request(LOCATOR_CLICK.name, &json!({ "locator": confirm }))?;
            let clicked = connection.browser_answer(click_id)?.message;
            checks.check(
                "`locator.click` lands inside the cross-origin OOPIF",
                clicked.get("result").is_some(),
            );

            let task_id = TaskId::try_from("navigation/5".to_owned()).expect("valid task id");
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
                "the oracle verifies the trusted click inside the cross-origin OOPIF (`navigation/5`)",
                verdict.ok() == Some(OracleOutcome::Verified),
            );

            // 3. Invalid Playwright selector engine in a frame hop raises `selector_invalid`.
            let bad_frame_locator =
                FrameLocator::new(page_id.clone(), Some("text=frame")).locator("#confirm");
            let bad_reply =
                connection.call(LOCATOR_CLICK.name, &json!({ "locator": bad_frame_locator }))?;
            checks.check(
                "Playwright selector engine in a frame hop raises `selector_invalid`",
                bad_reply["error"]["data"]["code"] == SELECTOR_INVALID.name,
            );

            // 4. Multi-frame ambiguity raises `target_not_unique` via selector-less `frameLocator()`.
            let multi_url = format!("http://clean-up.test:{}/frame-locators", site.port);
            if goto_locators(connection, &page_id_json, &multi_url, checks)? {
                let wait_cross = FrameLocator::new(page_id.clone(), Some("#cross-origin"))
                    .locator("#shared-btn");
                let _ = connection.call(
                    LOCATOR_WAIT_FOR.name,
                    &json!({ "locator": wait_cross, "state": "visible" }),
                )?;
                let ambiguous = FrameLocator::new(page_id, None).locator("#shared-btn");
                let reply =
                    connection.call(LOCATOR_IS_VISIBLE.name, &json!({ "locator": ambiguous }))?;
                checks.check(
                    "selector-less `frameLocator()` matching both same-origin and cross-origin frames raises `target_not_unique`",
                    reply["error"]["data"]["code"] == TARGET_NOT_UNIQUE.name,
                );
            }
        }
    }

    finish_run(connection, run_id)
}

/// Page state conformance case for closed author shadow roots on Chromium
/// (ADR 0121, `#3286`, `story:5-17`): CSS and `getBy*` locators, `click`,
/// `count`, `is_visible`, `aria_snapshot`, and `target_not_unique` strictness
/// span light DOM plus imperative and declarative closed roots;
/// `element.shadowRoot` remains `null` and `attachShadow` stays native; XPath
/// enters neither open nor closed shadow roots; and user-agent shadow roots
/// (`<input>`) and inert `<template>` content are never entered.
#[expect(
    clippy::too_many_lines,
    reason = "single conformance case checking closed shadow root matching, actions, aria_snapshot, strictness, XPath, UA roots, and inert templates"
)]
fn closed_shadow_roots(
    connection: &mut Connection,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let run_id = "conformance-closed-shadow-roots";
    let url = site.named_url(CLEAN_UP_HOST, "/guard-closed-shadow");
    start_run(
        connection,
        site,
        run_id,
        &json!({ "timeout": { "action": 5_000 } }),
        checks,
    )?;
    if let Some(page) = new_page(connection, run_id, checks)? {
        let page_id = json!(page.page_id);
        if goto_locators(connection, &page_id, &url, checks)? {
            let matching_cases: &[(&str, Value, &[&str])] = &[
                (
                    "CSS pierces imperative closed shadow root",
                    json!({ "page_id": page_id, "selector": "#closed-btn" }),
                    &["closed-btn"],
                ),
                (
                    "CSS pierces declarative closed shadow root",
                    json!({ "page_id": page_id, "selector": "#decl-closed-btn" }),
                    &["decl-closed-btn"],
                ),
                (
                    "getByRole pierces imperative closed shadow root",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "role", "role": "button", "name": "Closed button", "exact": true } }),
                    &["closed-btn"],
                ),
                (
                    "getByRole pierces declarative closed shadow root",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "role", "role": "button", "name": "Declarative closed", "exact": true } }),
                    &["decl-closed-btn"],
                ),
                (
                    "getByText pierces imperative and declarative closed shadow roots",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "text", "text": "Inside imperative closed root" } }),
                    &["closed-note"],
                ),
                (
                    "getByText pierces declarative closed shadow root",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "text", "text": "Inside declarative closed root" } }),
                    &["decl-note"],
                ),
                (
                    "getByLabel pierces imperative closed shadow root",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "label", "text": "Closed field" } }),
                    &["closed-input"],
                ),
                (
                    "getByTestId pierces imperative closed shadow root",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "test_id", "test_id": "closed-btn-tid" } }),
                    &["closed-btn"],
                ),
                (
                    "getByTestId pierces declarative closed shadow root",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "test_id", "test_id": "decl-btn-tid" } }),
                    &["decl-closed-btn"],
                ),
                (
                    "XPath // does NOT pierce imperative closed shadow root",
                    json!({ "page_id": page_id, "selector": "//button[@id='closed-btn']" }),
                    &[],
                ),
                (
                    "XPath xpath= does NOT pierce declarative closed shadow root",
                    json!({ "page_id": page_id, "selector": "xpath=//button[@id='decl-closed-btn']" }),
                    &[],
                ),
                (
                    "XPath // does NOT pierce open shadow root",
                    json!({ "page_id": page_id, "selector": "//button[@id='open-btn']" }),
                    &[],
                ),
                (
                    "user-agent shadow root internals (#editing-view-port) are never entered",
                    json!({ "page_id": page_id, "selector": "#editing-view-port" }),
                    &[],
                ),
                (
                    "user-agent shadow root internals (#placeholder) are never entered",
                    json!({ "page_id": page_id, "selector": "#placeholder" }),
                    &[],
                ),
                (
                    "getByText never enters user-agent shadow root text",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "text", "text": "ua-placeholder" } }),
                    &[],
                ),
                (
                    "inert <template> content is never entered by CSS",
                    json!({ "page_id": page_id, "selector": "#inert-btn" }),
                    &[],
                ),
                (
                    "inert <template> content is never entered by getByRole",
                    json!({ "page_id": page_id, "selector": "", "by": { "kind": "role", "role": "button", "name": "Inert template button" } }),
                    &[],
                ),
            ];
            for (label, locator, expected) in matching_cases {
                let actual = eval_ids(connection, locator)?;
                let want: Vec<String> = expected.iter().map(|s| (*s).to_owned()).collect();
                checks.check(format!("{label} (got {actual:?})"), actual == want);
            }

            // `locator.evaluate_all` in main world also reaches closed roots without exposing shadowRoot.
            let main_all = connection.call(
                LOCATOR_EVALUATE_ALL.name,
                &json!({
                    "locator": { "page_id": page_id, "selector": ".dup-item" },
                    "function": "(els) => ({ ids: els.map(e => e.id), secret: window.__pageSecret, closedNull: document.getElementById('closed-host').shadowRoot === null })",
                    "world": "main",
                }),
            )?;
            checks.check(
                "`locator.evaluate_all` in main world spans light + closed roots without exposing shadowRoot",
                main_all["result"]["value"]
                    == json!({
                        "ids": ["light-dup", "closed-dup"],
                        "secret": "closed-shadow-page-global",
                        "closedNull": true
                    }),
            );

            // `locator.count`, `locator.is_visible`, and strictness (`target_not_unique`) across light + closed roots.
            let dup_count = connection.call(
                LOCATOR_COUNT.name,
                &json!({ "locator": { "page_id": page_id, "selector": ".dup-item" } }),
            )?;
            checks.check(
                "`locator.count` counts matches across light DOM and closed shadow roots (2)",
                dup_count["result"]["count"] == json!(2),
            );
            let dup_vis = connection.call(
                LOCATOR_IS_VISIBLE.name,
                &json!({ "locator": { "page_id": page_id, "selector": ".dup-item" } }),
            )?;
            let dup_details =
                serde_json::from_value::<TargetNotUniqueDetails>(dup_vis["error"]["data"].clone())
                    .ok();
            checks.check(
                "`locator.is_visible` across light + closed roots raises `target_not_unique` with 2 matches",
                dup_vis["error"]["data"]["code"] == json!(TARGET_NOT_UNIQUE.name)
                    && dup_details.as_ref().is_some_and(|d| d.matches.len() == 2),
            );
            let closed_vis = connection.call(
                LOCATOR_IS_VISIBLE.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#closed-btn" } }),
            )?;
            checks.check(
                "`locator.is_visible` on unique closed-root button answers true",
                closed_vis["result"]["value"] == json!(true),
            );

            // `locator.aria_snapshot` and `page.aria_snapshot` reach imperative and declarative closed shadow roots.
            let imp_snap = connection.call(
                LOCATOR_ARIA_SNAPSHOT.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#closed-btn" } }),
            )?;
            checks.check(
                "`locator.aria_snapshot` reaches imperative closed shadow root button",
                imp_snap["result"]["snapshot"]
                    .as_str()
                    .is_some_and(|s| s.contains("Closed button")),
            );
            let decl_snap = connection.call(
                LOCATOR_ARIA_SNAPSHOT.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#decl-closed-btn" } }),
            )?;
            checks.check(
                "`locator.aria_snapshot` reaches declarative closed shadow root button",
                decl_snap["result"]["snapshot"]
                    .as_str()
                    .is_some_and(|s| s.contains("Declarative closed")),
            );
            let page_snap = connection.call(
                goodfetch_protocol::page::aria_snapshot::PAGE_ARIA_SNAPSHOT.name,
                &json!({ "page_id": page_id }),
            )?;
            checks.check(
                "`page.aria_snapshot` reaches imperative and declarative closed shadow roots",
                page_snap["result"]["snapshot"].as_str().is_some_and(|s| {
                    s.contains("Closed button") && s.contains("Declarative closed")
                }),
            );

            // `locator.click` reaches imperative and declarative closed shadow roots.
            let click_imp_id = connection.request(
                LOCATOR_CLICK.name,
                &json!({
                    "locator": {
                        "page_id": page_id,
                        "selector": "",
                        "by": { "kind": "role", "role": "button", "name": "Closed button", "exact": true }
                    }
                }),
            )?;
            let click_imp = connection.browser_answer(click_imp_id)?.message;
            checks.check(
                "`locator.click` via getByRole lands inside imperative closed shadow root",
                click_imp.get("result").is_some(),
            );
            let click_decl_id = connection.request(
                LOCATOR_CLICK.name,
                &json!({ "locator": { "page_id": page_id, "selector": "#decl-closed-btn" } }),
            )?;
            let click_decl = connection.browser_answer(click_decl_id)?.message;
            checks.check(
                "`locator.click` lands inside declarative closed shadow root",
                click_decl.get("result").is_some(),
            );

            // Verify clicks landed and `shadowRoot === null` + native `attachShadow` in main world.
            let state = connection.call(
                PAGE_EVALUATE.name,
                &json!({
                    "page_id": page_id,
                    "world": "main",
                    "function": "() => ({
                        closedClicks: window.__closedClicks,
                        declClicks: window.__declClicks,
                        closedShadowNull: document.getElementById('closed-host').shadowRoot === null,
                        declShadowNull: document.getElementById('decl-host').shadowRoot === null,
                        attachShadowNative: Function.prototype.toString.call(Element.prototype.attachShadow).includes('[native code]')
                    })"
                }),
            )?;
            checks.check(
                "imperative and declarative clicks landed while shadowRoot stays null and attachShadow stays native",
                state["result"]["value"]
                    == json!({
                        "closedClicks": 1,
                        "declClicks": 1,
                        "closedShadowNull": true,
                        "declShadowNull": true,
                        "attachShadowNative": true
                    }),
            );
        }
    }
    finish_run(connection, run_id)
}

/// Page state conformance case for `locator.evaluate` on elements inside closed
/// author shadow roots (ADR 0121, `#3286`, `story:5-17`, `operation:locator.evaluate`):
/// runs in both `main` (sees page global, Provenance marks main-world injection,
/// `shadowRoot` stays `null`) and `isolated` (no page global), and enforces
/// `target_not_unique`, `page_value_invalid`, and `page_function_failed`.
#[expect(
    clippy::too_many_lines,
    reason = "single conformance case covering locator.evaluate in main and isolated worlds plus error contracts and Provenance"
)]
fn locator_evaluate_closed_shadow(
    connection: &mut Connection,
    target: &EngineTarget,
    site: &Site,
    checks: &mut Checks,
) -> Result<(), Gone> {
    let run_id = "conformance-locator-evaluate-closed-shadow";
    let url = site.named_url(CLEAN_UP_HOST, "/guard-closed-shadow");
    start_run(
        connection,
        site,
        run_id,
        &json!({ "timeout": { "action": 750 } }),
        checks,
    )?;
    if let Some(page) = new_page(connection, run_id, checks)? {
        let page_id = json!(page.page_id);
        if goto_locators(connection, &page_id, &url, checks)? {
            // 1. Imperative closed root in main world: receives element + arg, sees page global, shadowRoot stays null.
            let imp_main = connection.call(
                LOCATOR_EVALUATE.name,
                &json!({
                    "locator": { "page_id": page_id, "selector": "#closed-btn" },
                    "function": "(el, prefix) => ({ id: el.id, text: `${prefix}:${el.textContent}`, secret: window.__pageSecret, shadowNull: document.getElementById('closed-host').shadowRoot === null })",
                    "arg": "imp",
                    "world": "main",
                }),
            )?;
            checks.check(
                "`locator.evaluate` in main world reaches imperative closed root, sees page global, and keeps shadowRoot null",
                imp_main["result"]["value"]
                    == json!({
                        "id": "closed-btn",
                        "text": "imp:Closed button",
                        "secret": "closed-shadow-page-global",
                        "shadowNull": true
                    }),
            );

            // 2. Declarative closed root in main world.
            let decl_main = connection.call(
                LOCATOR_EVALUATE.name,
                &json!({
                    "locator": { "page_id": page_id, "selector": "#decl-closed-btn" },
                    "function": "(el) => ({ id: el.id, secret: window.__pageSecret, declNull: document.getElementById('decl-host').shadowRoot === null })",
                    "world": "main",
                }),
            )?;
            checks.check(
                "`locator.evaluate` in main world reaches declarative closed root and keeps shadowRoot null",
                decl_main["result"]["value"]
                    == json!({
                        "id": "decl-closed-btn",
                        "secret": "closed-shadow-page-global",
                        "declNull": true
                    }),
            );

            // 3. Imperative and declarative closed roots in isolated world: no page global.
            let imp_iso = connection.call(
                LOCATOR_EVALUATE.name,
                &json!({
                    "locator": { "page_id": page_id, "selector": "#closed-btn" },
                    "function": "(el, tag) => ({ id: el.id, tag, globalType: typeof window.__pageSecret })",
                    "arg": "iso",
                    "world": "isolated",
                }),
            )?;
            checks.check(
                "`locator.evaluate` in isolated world reaches imperative closed root without seeing page global",
                imp_iso["result"]["value"]
                    == json!({
                        "id": "closed-btn",
                        "tag": "iso",
                        "globalType": "undefined"
                    }),
            );
            let decl_iso = connection.call(
                LOCATOR_EVALUATE.name,
                &json!({
                    "locator": { "page_id": page_id, "selector": "#decl-closed-btn" },
                    "function": "(el) => ({ id: el.id, globalType: typeof window.__pageSecret })",
                    "world": "isolated",
                }),
            )?;
            checks.check(
                "`locator.evaluate` in isolated world reaches declarative closed root without seeing page global",
                decl_iso["result"]["value"]
                    == json!({
                        "id": "decl-closed-btn",
                        "globalType": "undefined"
                    }),
            );

            // 4. Ambiguous locator spanning light + closed roots raises `target_not_unique`.
            let ambig = connection.call(
                LOCATOR_EVALUATE.name,
                &json!({
                    "locator": { "page_id": page_id, "selector": ".dup-item" },
                    "function": "(el) => el.id",
                    "world": "isolated",
                }),
            )?;
            let ambig_details =
                serde_json::from_value::<TargetNotUniqueDetails>(ambig["error"]["data"].clone())
                    .ok();
            checks.check(
                "`locator.evaluate` across light + closed roots raises `target_not_unique` with 2 matches",
                ambig["error"]["data"]["code"] == json!(TARGET_NOT_UNIQUE.name)
                    && ambig_details.as_ref().is_some_and(|d| d.matches.len() == 2),
            );

            // 5. Returning a DOM node raises `page_value_invalid` naming `$.el` and `node`.
            let bad_val = connection.call(
                LOCATOR_EVALUATE.name,
                &json!({
                    "locator": { "page_id": page_id, "selector": "#closed-btn" },
                    "function": "(el) => ({ el })",
                    "world": "isolated",
                }),
            )?;
            let bad_val_details =
                serde_json::from_value::<PageValueInvalidDetails>(bad_val["error"]["data"].clone())
                    .ok();
            checks.check(
                format!(
                    "`locator.evaluate` returning a DOM node raises `{}` naming `$.el` and `node`",
                    PAGE_VALUE_INVALID.name
                ),
                bad_val["error"]["data"]["code"] == json!(PAGE_VALUE_INVALID.name)
                    && bad_val_details.as_ref().is_some_and(|d| {
                        d.path == "$.el" && serde_json::to_value(d.kind).ok() == Some(json!("node"))
                    }),
            );

            // 6. Reading an undeclared program variable raises `page_function_failed` naming `locator.evaluate`.
            let failed_fn = connection.call(
                LOCATOR_EVALUATE.name,
                &json!({
                    "locator": { "page_id": page_id, "selector": "#closed-btn" },
                    "function": "(el) => programVariable + el.id",
                    "world": "main",
                }),
            )?;
            let failed_details = serde_json::from_value::<PageFunctionFailedDetails>(
                failed_fn["error"]["data"].clone(),
            )
            .ok();
            checks.check(
                format!(
                    "`locator.evaluate` reading a program variable raises `{}` with a ReferenceError fix",
                    PAGE_FUNCTION_FAILED.name
                ),
                failed_fn["error"]["data"]["code"] == json!(PAGE_FUNCTION_FAILED.name)
                    && failed_details.as_ref().is_some_and(|d| {
                        d.name.as_deref() == Some("ReferenceError")
                            && d.fix.as_deref().is_some_and(|fix| {
                                fix.contains("locator.evaluate(\"(element, programVariable)")
                                    || fix.contains("locator.evaluate((element, programVariable)")
                            })
                    }),
            );
        }
    }
    finish_run(connection, run_id)?;
    let marked = checks.run_trace(run_trace::provenance(target, run_id));
    checks.check(
        "the Session's Provenance marks main-world `locator.evaluate` as a main-world injection",
        marked.iter().any(|line| {
            line["action"] == json!("main_world_injection")
                && line["by"] == json!(LOCATOR_EVALUATE.name)
        }),
    );
    Ok(())
}
