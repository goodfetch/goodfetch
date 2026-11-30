//! Locators by what a user sees, actions that wait for one actionable element,
//! and one obvious way per task on the linked engine and Proving ground
//! (ADRs 0085, 0092 and 0121; issue #1237):
//! - Fills and reads the `quotes/1` dependent form with zero sleeps (both
//!   async and `blocking`), verified by the Proving ground oracle.
//! - Verifies `target_not_unique` lists both matches in Rust's spelling,
//!   `is_visible` / `is_hidden` / `count` / `all` answer immediately without
//!   waiting, `target_unsupported` carries `action`, `accepts`, `found`,
//!   `force(true)` marks a call unguarded and succeeds on a disabled target,
//!   and `text=` / `:has-text()` fail `selector_invalid` naming the method.

use std::time::Duration;

use goodfetch_collie::settings::{Settings, timeout};
use goodfetch_collie::{AriaRole, ByRole, Collie, Error, ErrorCode, TextMatch, blocking};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::page::{
    SelectorInvalidDetails, TargetNotUniqueDetails, TargetUnsupportedDetails,
};
use goodfetch_test_support::{
    ProvingGround, TestEnv, ToolStatus, browser_cache_in_home, case_logs, real_time_runtime,
};
use serde_json::Value;

use super::options;

const SEED: u64 = 1237;

fn proving_ground(env: &TestEnv) -> ProvingGround {
    browser_cache_in_home(env).unwrap();
    let proving_ground = ProvingGround::start(env, SEED).unwrap();
    env.user_configuration(&proving_ground.description().reaching());
    proving_ground
}

fn failure<T: std::fmt::Debug>(result: Result<T, Error>) -> Error {
    match result {
        Err(error) => error,
        Ok(value) => panic!("expected Err, got Ok({value:?})"),
    }
}

fn extract_confirm_code(alert_text: &str) -> String {
    let rest = alert_text
        .strip_prefix("Type ")
        .unwrap_or_else(|| panic!("unexpected alert text: {alert_text:?}"));
    let code = rest
        .strip_suffix(" to confirm the tag.")
        .unwrap_or_else(|| panic!("unexpected alert text: {alert_text:?}"));
    code.to_owned()
}

struct DependentFormOutcome {
    select_count: u64,
    select_all_len: usize,
    absent_visible: bool,
    absent_hidden: bool,
    absent_count: u64,
    absent_all_len: usize,
    ambiguous: Error,
    ambiguous_deadline: Error,
    wrong_kind: Error,
    text_engine: Error,
    has_text_pseudo: Error,
    quote_count: u64,
    quote_all_len: usize,
    records: Vec<Value>,
}

async fn run_dependent_form_case(env: &TestEnv, search_url: &str) -> DependentFormOutcome {
    let collie = Collie::connect(options(env)).await.unwrap();
    let run = collie.start().await.unwrap();
    let page = run.new_page().await.unwrap();
    page.goto(search_url).await.unwrap();

    // 1. Immediate queries answer at once without waiting.
    let select_count = page.locator("select").count().await.unwrap();
    let select_all = page.locator("select").all().await.unwrap();
    let absent_visible = page.locator("#does-not-exist").is_visible().await.unwrap();
    let absent_hidden = page.locator("#does-not-exist").is_hidden().await.unwrap();
    let absent_count = page.locator("#does-not-exist").count().await.unwrap();
    let absent_all = page.locator("#does-not-exist").all().await.unwrap();

    // 2. Two matches raise target_not_unique listing them in Rust spelling.
    let ambiguous = failure(page.locator("select").is_visible().await);

    // 3. Wrong-kind target raises target_unsupported with action, accepts, found.
    let wrong_kind = failure(
        page.get_by_role(ByRole::new(AriaRole::Button).name("Search"))
            .check()
            .await,
    );

    // 4. Forbidden Playwright selector engines / CSS extensions fail selector_invalid.
    let text_engine = failure(page.locator("text=Search").click().await);
    let has_text_pseudo = failure(page.locator("button:has-text(\"Search\")").click().await);

    // 5. `force` marks a call unguarded (clicking initially disabled Tag select succeeds).
    page.get_by_label(TextMatch::exact("Tag"))
        .click()
        .force(true)
        .await
        .unwrap();

    // 6. Dependent form quotes/1 filled and read with zero sleeps.
    let (quote_count, quote_all_len, records) = fill_and_read_quotes_form(&page).await;

    page.close().await.unwrap();
    run.finish().await.unwrap();

    // 7. Waiting action on 2 matches under a short `timeout.action` raises
    // `target_not_unique` (replacing `deadline_exceeded`), naming `timeout.action`
    // in `limit` with `elapsed > 0`.
    let short_run = collie
        .start()
        .settings(Settings::new().set(timeout::ACTION, Duration::from_millis(400)))
        .await
        .unwrap();
    let short_page = short_run.new_page().await.unwrap();
    short_page.goto(search_url).await.unwrap();
    let ambiguous_deadline = failure(short_page.locator("select").click().await);
    short_page.close().await.unwrap();
    short_run.finish().await.unwrap();

    collie.close().await.unwrap();

    DependentFormOutcome {
        select_count,
        select_all_len: select_all.len(),
        absent_visible,
        absent_hidden,
        absent_count,
        absent_all_len: absent_all.len(),
        ambiguous,
        ambiguous_deadline,
        wrong_kind,
        text_engine,
        has_text_pseudo,
        quote_count,
        quote_all_len,
        records,
    }
}

async fn fill_and_read_quotes_form(page: &goodfetch_collie::Page) -> (u64, usize, Vec<Value>) {
    page.get_by_label("Author")
        .select_option("Cleo Marsh")
        .await
        .unwrap();
    page.get_by_label(TextMatch::exact("Tag"))
        .select_option("inspirational")
        .await
        .unwrap();
    page.get_by_label("Confirm the tag")
        .fill("inspirational")
        .await
        .unwrap();
    page.get_by_role(ByRole::new(AriaRole::Button).name("Search"))
        .click()
        .await
        .unwrap();

    let alert_val = page
        .get_by_role(AriaRole::Alert)
        .evaluate_all("(els) => els.map((el) => el.textContent ?? '')")
        .await
        .unwrap()
        .unwrap();
    let alert_text = alert_val.as_array().unwrap()[0].as_str().unwrap();
    let confirm_code = extract_confirm_code(alert_text);

    page.get_by_label("Confirm the tag")
        .fill(&confirm_code)
        .await
        .unwrap();
    page.get_by_role(ByRole::new(AriaRole::Button).name("Search"))
        .click()
        .await
        .unwrap();

    let quote_count = page.locator("li.quote").count().await.unwrap();
    let quote_all = page.locator("li.quote").all().await.unwrap();
    let records_val = page
        .locator("li.quote")
        .evaluate_all(
            "(els) => els.map((el) => ({\
                id: el.getAttribute('data-id') ?? '',\
                text: el.querySelector('.text')?.textContent ?? '',\
                author: el.querySelector('.author')?.textContent ?? '',\
                tag: el.querySelector('.tag')?.textContent ?? '',\
            }))",
        )
        .await
        .unwrap()
        .unwrap();
    let records: Vec<Value> = records_val.as_array().unwrap().clone();
    (quote_count, quote_all.len(), records)
}

/// The `locators-dependent-form-and-actionability` client conformance case in
/// Rust's `linked` mode: fills and reads `quotes/1` without any sleep, judged
/// by the Proving ground oracle, and exercises `target_not_unique`,
/// `is_visible`/`is_hidden`/`count`/`all`, `target_unsupported`, `force(true)`,
/// and `selector_invalid` for `text=` and `:has-text()`.
///
/// Covers: story:11-78, story:11-79, story:11-80, operation:locator.count, operation:locator.is_visible, operation:locator.is_hidden, operation:locator.select_option, error:selector_invalid, error:target_not_unique, error:target_unsupported
#[test]
fn locators_dependent_form_and_actionability_linked() {
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "locators-dependent-form-and-actionability",
        RustMode::Linked,
    )
    .unwrap();
    let env = TestEnv::new();
    let pg = proving_ground(&env);
    let search_url = pg.start_url("quotes/1").unwrap();

    let out = real_time_runtime().block_on(run_dependent_form_case(&env, &search_url));

    let answer = pg
        .judge_records("quotes/1", ToolStatus::Success, &out.records)
        .unwrap();
    case.oracle_answer(serde_json::from_value(answer.clone()).unwrap());

    case.check(
        "the oracle verifies the quotes/1 dependent form records",
        || {
            assert_eq!(answer["outcome"], "verified", "{answer}");
            assert!(out.quote_count >= 1);
            assert_eq!(usize::try_from(out.quote_count).unwrap(), out.quote_all_len);
        },
    );
    case.check("immediate queries answered at once", || {
        assert_eq!((out.select_count, out.select_all_len), (2, 2));
        assert!(!out.absent_visible);
        assert!(out.absent_hidden);
        assert_eq!((out.absent_count, out.absent_all_len), (0, 0));
    });
    case.check(
        "target_not_unique lists both matches in Rust spelling (immediate and waiting deadline)",
        || {
            assert_eq!(out.ambiguous.code(), ErrorCode::TARGET_NOT_UNIQUE);
            let details: TargetNotUniqueDetails = out.ambiguous.details().unwrap();
            assert_eq!(details.matches.len(), 2);
            assert_eq!(
                details.matches[0].locator,
                "page.locator(\"select\").nth(0)"
            );
            assert_eq!(
                details.matches[1].locator,
                "page.locator(\"select\").nth(1)"
            );

            assert_eq!(out.ambiguous_deadline.code(), ErrorCode::TARGET_NOT_UNIQUE);
            let deadline: TargetNotUniqueDetails = out.ambiguous_deadline.details().unwrap();
            assert_eq!(deadline.matches.len(), 2);
            assert_eq!(
                deadline.matches[0].locator,
                "page.locator(\"select\").nth(0)"
            );
            assert_eq!(
                deadline.matches[1].locator,
                "page.locator(\"select\").nth(1)"
            );
            let limit = deadline
                .limit
                .as_ref()
                .expect("waiting action target_not_unique carries timeout.action limit");
            assert_eq!(limit.key, "timeout.action");
            assert_eq!(limit.value, serde_json::json!(400));
            assert!(
                deadline.elapsed > 0,
                "waiting action elapsed should be > 0, got {}",
                deadline.elapsed
            );
        },
    );
    case.check(
        "target_unsupported carries action, accepts, and found",
        || {
            assert_eq!(out.wrong_kind.code(), ErrorCode::TARGET_UNSUPPORTED);
            let details: TargetUnsupportedDetails = out.wrong_kind.details().unwrap();
            assert!(details.action.contains("check"));
            assert_ne!(details.accepts, "");
            assert!(details.found.to_lowercase().contains("button"));
        },
    );
    case.check(
        "text= and :has-text() fail selector_invalid naming the method",
        || {
            assert_eq!(out.text_engine.code(), ErrorCode::SELECTOR_INVALID);
            let details: SelectorInvalidDetails = out.text_engine.details().unwrap();
            assert!(
                details.fix.contains("getByText") || details.fix.contains("get_by_text"),
                "unexpected fix: {}",
                details.fix
            );
            assert_eq!(out.has_text_pseudo.code(), ErrorCode::SELECTOR_INVALID);
            let details: SelectorInvalidDetails = out.has_text_pseudo.details().unwrap();
            assert!(
                details.fix.contains("filter")
                    || details.fix.contains("hasText")
                    || details.fix.contains("has_text"),
                "unexpected fix: {}",
                details.fix
            );
        },
    );
}

/// The blocking twin fills and reads `quotes/1` with zero sleeps, verified by
/// the Proving ground oracle.
///
/// Covers: story:11-78, story:11-79
#[test]
fn blocking_locators_fill_and_read_dependent_form() {
    let env = TestEnv::new();
    let pg = proving_ground(&env);
    let search_url = pg.start_url("quotes/1").unwrap();

    let collie = blocking::Collie::connect(options(&env)).unwrap();
    let run = collie.start().send().unwrap();
    let page = run.new_page().send().unwrap();
    page.goto(&search_url).send().unwrap();

    page.get_by_label("Author")
        .select_option("Cleo Marsh")
        .send()
        .unwrap();
    page.get_by_label(TextMatch::exact("Tag"))
        .select_option("inspirational")
        .send()
        .unwrap();
    page.get_by_label("Confirm the tag")
        .fill("inspirational")
        .send()
        .unwrap();
    page.get_by_role(ByRole::new(AriaRole::Button).name("Search"))
        .click()
        .send()
        .unwrap();

    let alert_val = page
        .get_by_role(AriaRole::Alert)
        .evaluate_all("(els) => els.map((el) => el.textContent ?? '')")
        .send()
        .unwrap()
        .unwrap();
    let confirm_code = extract_confirm_code(alert_val.as_array().unwrap()[0].as_str().unwrap());

    page.get_by_label("Confirm the tag")
        .fill(&confirm_code)
        .send()
        .unwrap();
    page.get_by_role(ByRole::new(AriaRole::Button).name("Search"))
        .click()
        .send()
        .unwrap();

    let quote_all = page.locator("li.quote").all().send().unwrap();
    assert!(!quote_all.is_empty());
    let records_val = page
        .locator("li.quote")
        .evaluate_all(
            "(els) => els.map((el) => ({\
                id: el.getAttribute('data-id') ?? '',\
                text: el.querySelector('.text')?.textContent ?? '',\
                author: el.querySelector('.author')?.textContent ?? '',\
                tag: el.querySelector('.tag')?.textContent ?? '',\
            }))",
        )
        .send()
        .unwrap()
        .unwrap();
    let records: Vec<Value> = records_val.as_array().unwrap().clone();

    page.close().send().unwrap();
    run.finish().send().unwrap();
    collie.close().unwrap();

    let answer = pg
        .judge_records("quotes/1", ToolStatus::Success, &records)
        .unwrap();
    assert_eq!(answer["outcome"], "verified", "{answer}");
}
