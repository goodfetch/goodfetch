//! A Collie program's locator actions over stdio (spec #577, ticket #700),
//! through `goodfetch-protocol`'s types: `locator.click`, `locator.fill`
//! and `locator.press` act through the guard on the Proving ground's
//! actionability pages, whose oracle sees which control received which
//! event, and whether the event was trusted. Each test has its own
//! Goodfetch home, a cleared environment, its own Proving ground and a
//! Browser cache in its own folder (ADRs 0059 and 0094); the guard's
//! window, `timeout.action`, is shortened through the Run's settings.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "the test polls the Proving ground's oracle and reads the Run trace on its own thread, never an async worker"
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::home::RUN_TRACE_CDP_COMMANDS;
use goodfetch_protocol::page::{PageOpened, TargetNotUniqueDetails};
use goodfetch_test_client::Hello;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::ToolStatus;
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, Mode, ProvingGround, TestEnv, browser_cache, cli,
};
use rstest::rstest;
use serde_json::{Map, Value, json};

use goodfetch_test_client::Attached;

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// The Proving ground's own seed for these tests.
const SEED: u64 = 700;

/// How long a call may take: the first page launches the browser, checking
/// its build's digest, and the Run's end waits for the browser to exit.
const BROWSER_DEADLINE: Duration = Duration::from_secs(60);

/// How long the oracle is asked again for an Effect a page posts after its
/// event.
const EFFECT_WAIT: Duration = Duration::from_secs(10);

/// One locator action of a task.
#[derive(Clone, Copy, Debug)]
enum Step {
    Click(&'static str),
    Fill(&'static str, &'static str),
    Press(&'static str, &'static str),
}

impl Step {
    fn call(self, page: &Value) -> (&'static str, Value) {
        let locator = |selector: &str| json!({ "page_id": page, "selector": selector });
        match self {
            Self::Click(selector) => ("locator.click", json!({ "locator": locator(selector) })),
            Self::Fill(selector, value) => (
                "locator.fill",
                json!({ "locator": locator(selector), "value": value }),
            ),
            Self::Press(selector, key) => (
                "locator.press",
                json!({ "locator": locator(selector), "key": key }),
            ),
        }
    }
}

/// A Run's page on the Proving ground's task `task`, its engine's
/// `hello` naming `surface`, its Run's `timeout.action` `action_timeout`.
struct OnTask {
    engine: Attached,
    page: Value,
    next_id: i64,
}

impl OnTask {
    fn open(
        env: &TestEnv,
        cache: &Path,
        proving_ground: &ProvingGround,
        task: &str,
        surface: Surface,
        action_timeout: u64,
    ) -> Self {
        Self::open_with(
            env,
            cache,
            proving_ground,
            task,
            surface,
            action_timeout,
            &Map::new(),
        )
    }

    /// [`Self::open`], the Run's settings holding `settings` too.
    fn open_with(
        env: &TestEnv,
        cache: &Path,
        proving_ground: &ProvingGround,
        task: &str,
        surface: Surface,
        action_timeout: u64,
        settings: &Map<String, Value>,
    ) -> Self {
        let mut engine = Attached::start_with(env, COLLIE, BROWSER_DEADLINE, |command| {
            command.env(BROWSERS_PATH_VARIABLE, cache);
        });
        engine.send(&Hello::needing(Product::Collie).surface(surface).message());
        let _ = engine.next();
        let resolve: Map<String, Value> = proving_ground
            .description()
            .resolve
            .iter()
            .map(|(host, address)| (host.clone(), json!([address])))
            .collect();
        let mut run_settings = settings.clone();
        crate::page::allow_private(&mut run_settings, resolve.keys());
        run_settings.insert("network".to_owned(), json!({ "resolve": resolve }));
        run_settings.insert("timeout".to_owned(), json!({ "action": action_timeout }));
        let started = engine.ask(
            1,
            "run.start",
            &json!({ "run_id": "locators", "settings": run_settings }),
        );
        assert!(started.get("result").is_some(), "{started}");
        let opened = engine.ask(2, "run.new_page", &json!({ "run_id": "locators" }));
        let opened: PageOpened = serde_json::from_value(opened["result"].clone())
            .unwrap_or_else(|error| panic!("{error}: {opened}"));
        let page = json!(opened.page_id);
        let url = proving_ground.start_url(task).unwrap();
        let went = engine.ask(3, "page.goto", &json!({ "page_id": page, "url": url }));
        assert_eq!(went["result"]["response"]["status"], json!(200), "{went}");
        Self {
            engine,
            page,
            next_id: 4,
        }
    }

    fn act(&mut self, step: Step) -> Value {
        let (method, params) = step.call(&self.page);
        let id = self.next_id;
        self.next_id += 1;
        self.engine.ask(id, method, &params)
    }

    fn click_locator(&mut self, selector: &str, steps: &Value) -> Value {
        self.call_locator("locator.click", selector, steps, &json!({}))
    }

    fn call_locator(
        &mut self,
        method: &str,
        selector: &str,
        steps: &Value,
        extra: &Value,
    ) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let mut params = json!({
            "locator": {
                "page_id": self.page,
                "selector": selector,
                "steps": steps,
            }
        });
        if let Some(map) = extra.as_object() {
            for (key, value) in map {
                params[key] = value.clone();
            }
        }
        self.engine.ask(id, method, &params)
    }

    fn evaluate_page(&mut self, function: &str) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.engine.ask(
            id,
            "page.evaluate",
            &json!({
                "page_id": self.page,
                "function": function,
            }),
        )
    }

    /// Finishes the Run and stops the engine.
    fn finish(mut self) {
        let id = self.next_id;
        let _ = self
            .engine
            .ask(id, "run.finish", &json!({ "run_id": "locators" }));
        let _ = self.engine.finish();
    }
}

/// The oracle's outcome for `task` reported as `status`, asked again until
/// it is `verified` or [`EFFECT_WAIT`] passes, since a page posts its
/// Effect after its event.
fn outcome(proving_ground: &ProvingGround, task: &str, status: ToolStatus) -> Value {
    let started = std::time::Instant::now();
    loop {
        let verdict = proving_ground.judge(task, status).unwrap();
        if verdict["outcome"] == "verified" || started.elapsed() > EFFECT_WAIT {
            return verdict;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Each task done through clicks is verified by the oracle. A click waits
/// out an overlay, a disabled or hidden target, a duplicate a re-render
/// leaves for a moment, and a target that slips away from the pointer,
/// whose click is cancelled on the decoy and replayed; a locator survives
/// a re-render that replaces its element; and the pointer opens a hover
/// menu.
/// Covers: story:5-2, story:5-3, story:5-10, story:5-18, operation:locator.click
#[rstest]
#[case::overlay("actionability/2", &[Step::Click("#target")])]
#[case::delayed("actionability/3", &[Step::Click("#target")])]
#[case::hidden("actionability/4", &[Step::Click("#target")])]
#[case::moving("actionability/5", &[Step::Click("#target")])]
#[case::rerender("actionability/6", &[Step::Click("#target")])]
#[case::moved("actionability/18", &[Step::Click("#target")])]
#[case::ambiguous_until_rerendered("actionability/27", &[Step::Click("#target")])]
#[case::hover_menu("actionability/29", &[Step::Click("#menu"), Step::Click("#export")])]
#[case::wrapped_link("actionability/31", &[Step::Click("#target")])]
#[case::sticky_bar("actionability/32", &[Step::Click("#target")])]
#[case::covered_centre("actionability/33", &[Step::Click("#target")])]
fn a_task_done_through_clicks_is_verified_by_the_oracle(
    #[case] task: &str,
    #[case] steps: &[Step],
) {
    verified_by_the_oracle(task, steps);
}

/// Each task done through typed text is verified by the oracle: the text
/// reaches a controlled field, which then saves, a contenteditable box, and
/// a field taking text beyond ASCII.
/// Covers: story:5-10, operation:locator.fill
#[rstest]
#[case::controlled_field("actionability/28", &[Step::Fill("#name", "Goodfetch"), Step::Click("#save")])]
#[case::contenteditable("actionability/16", &[Step::Fill("#editor", "Goodfetch")])]
#[case::unicode("actionability/17", &[Step::Fill("#field", "Ünïcødé — 漢字 😀")])]
fn a_task_done_through_typed_text_is_verified_by_the_oracle(
    #[case] task: &str,
    #[case] steps: &[Step],
) {
    verified_by_the_oracle(task, steps);
}

/// Enter pressed in a field is verified by the oracle.
/// Covers: story:5-10, operation:locator.press
#[test]
fn enter_pressed_in_a_field_is_verified_by_the_oracle() {
    verified_by_the_oracle("actionability/15", &[Step::Press("#field", "Enter")]);
}

/// Does `task` through the locator actions `steps`, and asserts that the
/// oracle verifies it: one trusted event of the right kind on the right
/// control, none on a decoy and none twice. Every action answers an empty
/// result: no handle on an element.
fn verified_by_the_oracle(task: &str, steps: &[Step]) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut page = OnTask::open(
        &env,
        &cache,
        &proving_ground,
        task,
        Surface::SdkPython,
        10_000,
    );

    let answers: Vec<Value> = steps.iter().map(|step| page.act(*step)).collect();
    let verdict = outcome(&proving_ground, task, ToolStatus::Success);
    page.finish();

    assert_eq!(
        (
            answers
                .iter()
                .map(|answer| answer
                    .get("result")
                    .cloned()
                    .unwrap_or_else(|| answer.clone()))
                .collect::<Vec<_>>(),
            &verdict["outcome"],
        ),
        (vec![json!({}); steps.len()], &json!("verified")),
        "{verdict}"
    );
}

/// A locator still matching two elements when `timeout.action` passes
/// raises `target_not_unique`, listing every match with the locator that
/// reaches it alone in the caller's language, its `limit` naming the
/// setting and its layer; nothing was clicked.
/// Covers: story:5-3, error:target_not_unique, setting:timeout.action, operation:locator.click
#[rstest]
#[case::python(
    Surface::SdkPython,
    "page.locator(\"#target\")",
    ["page.locator(\"#target\").nth(0)", "page.locator(\"#target\").nth(1)"]
)]
#[case::typescript(
    Surface::SdkTypescript,
    "page.locator('#target')",
    ["page.locator('#target').nth(0)", "page.locator('#target').nth(1)"]
)]
fn a_target_still_ambiguous_at_the_deadline_raises_target_not_unique_listing_every_match(
    #[case] surface: Surface,
    #[case] target: &str,
    #[case] matches: [&str; 2],
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut page = OnTask::open(
        &env,
        &cache,
        &proving_ground,
        "actionability/9",
        surface,
        1_000,
    );

    let clicked = page.act(Step::Click("#target"));
    let verdict = outcome(&proving_ground, "actionability/9", ToolStatus::Failure);
    page.finish();

    let details: TargetNotUniqueDetails = serde_json::from_value(clicked["error"]["data"].clone())
        .unwrap_or_else(|error| panic!("{error}: {clicked}"));
    assert_eq!(
        (
            &clicked["error"]["data"]["code"],
            details.target.as_str(),
            details
                .matches
                .iter()
                .map(|found| (found.element.as_str(), found.locator.as_str()))
                .collect::<Vec<_>>(),
            (
                details.limit.as_ref().expect("limit").key.as_str(),
                &details.limit.as_ref().expect("limit").value,
                details.limit.as_ref().expect("limit").layer.as_str(),
            ),
            details.elapsed >= 1_000,
            &verdict["outcome"],
        ),
        (
            &json!("target_not_unique"),
            target,
            vec![
                ("<button id=\"target\">Target</button>", matches[0]),
                ("<button id=\"target\">Other target</button>", matches[1]),
            ],
            ("timeout.action", &json!(1_000), "run"),
            true,
            &json!("verified"),
        ),
        "{clicked}"
    );
}

/// A target never found, never enabled, never uncovered, or swapped for
/// another control under the pointer raises `deadline_exceeded` when
/// `timeout.action` passes, naming the step it waited for and the
/// setting; nothing was carried out on the page.
/// Covers: story:5-2, error:deadline_exceeded, setting:timeout.action, operation:locator.click
#[rstest]
#[case::never_found("actionability/7", "#nothing", "target_attached", None)]
#[case::never_enabled("actionability/7", "#target", "target_enabled", None)]
#[case::never_uncovered(
    "actionability/8",
    "#target",
    "target_receives_events",
    Some("<div id=\"overlay\"></div>")
)]
#[case::swapped_under_the_pointer("actionability/19", "#target", "target_attached", None)]
fn a_target_never_actionable_raises_deadline_exceeded_naming_the_step(
    #[case] task: &str,
    #[case] selector: &'static str,
    #[case] waited_for: &str,
    #[case] message_contains: Option<&str>,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut page = OnTask::open(
        &env,
        &cache,
        &proving_ground,
        task,
        Surface::SdkPython,
        1_000,
    );

    let clicked = page.act(Step::Click(selector));
    let verdict = outcome(&proving_ground, task, ToolStatus::Failure);
    page.finish();

    assert_eq!(
        (
            &clicked["error"]["data"]["code"],
            &clicked["error"]["data"]["waited_for"],
            &clicked["error"]["data"]["limit"],
            &verdict["outcome"],
        ),
        (
            &json!("deadline_exceeded"),
            &json!(waited_for),
            &json!({ "key": "timeout.action", "value": 1_000, "layer": "run", "origin": "settings" }),
            &json!("verified"),
        ),
        "{clicked} {verdict}"
    );
    if let Some(expected) = message_contains {
        let message = clicked["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains(expected),
            "expected error message to name `{expected}`, got: {clicked}"
        );
    }
}

/// How many times the Run's trace records each CDP method.
fn traced_counts(env: &TestEnv) -> BTreeMap<String, usize> {
    let file = HomeLayout::of(env.home()).run_trace("locators", RUN_TRACE_CDP_COMMANDS);
    let mut counts = BTreeMap::new();
    for line in std::fs::read_to_string(&file)
        .unwrap_or_else(|error| panic!("{}: {error}", file.display()))
        .lines()
    {
        let method = serde_json::from_str::<Value>(line).unwrap()["method"]
            .as_str()
            .unwrap()
            .to_owned();
        *counts.entry(method).or_default() += 1;
    }
    counts
}

/// A click on a target with no animation or transition running checks and
/// arms in one round trip into the guard's world, sends its three pointer
/// events and disarms through the kept guard bundle handle: no stability
/// wait, no second check (ADR 0019's speed target; ADR 0140 C3 #1893,
/// C4-1 `4b84d7e691`, and C4-2 `4727180a3f`). Live hiding and the Consent
/// prompt runner's answering are off, and the Page check matches by URL
/// alone, so every isolated-world call on the document shares its single
/// kept guard world (1 `Page.createIsolatedWorld` total, ADR 0140 C4-2)
/// and the Run trace holds 6 `Runtime.callFunctionOn` calls total:
/// (1) the Consent wall test's start (`consent::begin`, ADR 0048),
/// (2) composed block detection + first-pass prompt check (`C4-1`
/// `4b84d7e691`), (3) `persist_page_state`'s `localStorage` read after
/// `goto` (`a1a3b4f1d3`), (4) guard check/arm, (5) guard disarm via the
/// kept bundle handle (`C3` `8d3b435599`), and (6) `persist_page_state`'s
/// `localStorage` read after `act` (`a1a3b4f1d3`).
/// Covers: story:5-2, operation:locator.click
#[test]
fn a_click_with_no_animation_running_checks_and_arms_in_one_round_trip() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut settings = Map::new();
    settings.insert("live_view".to_owned(), json!({ "hiding": "off" }));
    settings.insert("consent".to_owned(), json!({ "handling": "detect" }));
    settings.insert(
        "session".to_owned(),
        json!({ "page_check": { "login_page": { "kind": "glob", "pattern": "**/login" } } }),
    );
    settings.insert("browser".to_owned(), json!({ "cdp_command_log": true }));
    let mut page = OnTask::open_with(
        &env,
        &cache,
        &proving_ground,
        "actionability/1",
        Surface::SdkPython,
        10_000,
        &settings,
    );

    let clicked = page.act(Step::Click("#target"));
    page.finish();
    let counts = traced_counts(&env);

    assert_eq!(
        (
            &clicked["result"],
            counts.get("Page.createIsolatedWorld"),
            counts.get("Runtime.callFunctionOn"),
            counts.get("Input.dispatchMouseEvent"),
            counts.get("Runtime.enable"),
        ),
        (&json!({}), Some(&1), Some(&6), Some(&3), None),
        "{counts:?}"
    );
}

/// A composed locator built as `locator('li').filter({ hasText: 'Second' }).nth(0)`
/// crosses the wire and clicks the matching item on a Proving ground page (#2329).
/// Covers: operation:locator.click
#[test]
fn a_composed_locator_clicks_the_matching_element() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut page = OnTask::open(
        &env,
        &cache,
        &proving_ground,
        "actionability/34",
        Surface::SdkTypescript,
        10_000,
    );

    let clicked = page.click_locator(
        "li",
        &json!([
            { "kind": "filter", "has_text": "Second" },
            { "kind": "nth", "index": 0 },
        ]),
    );
    let verdict = outcome(&proving_ground, "actionability/34", ToolStatus::Success);
    page.finish();

    assert_eq!(
        (&clicked["result"], &verdict["outcome"]),
        (&json!({}), &json!("verified")),
        "clicked={clicked} verdict={verdict}"
    );
}

/// Composed locator steps (`and`, `or`, `filter` with text/regex/has/visible,
/// `first`, `last`, negative `nth`, and nested `locator`) resolve in the engine as
/// ADR 0085 specifies and click the target element (#2329).
/// Covers: operation:locator.click
#[rstest]
#[case::and("li", json!([{ "kind": "and", "locator": { "selector": ".active" } }]))]
#[case::or_fallback("#missing", json!([{ "kind": "or", "locator": { "selector": "#second-a" } }]))]
#[case::or_document_order(
    "#second-b",
    json!([
        { "kind": "or", "locator": { "selector": "#second-a" } },
        { "kind": "first" },
    ])
)]
#[case::filter_has("li", json!([{ "kind": "filter", "has": { "selector": ".badge" } }]))]
#[case::filter_regex_has_not_text_and_visible(
    "li",
    json!([
        {
            "kind": "filter",
            "has_text": { "pattern": "^second", "flags": "i" },
            "has_not_text": "hidden",
            "visible": true,
        },
        { "kind": "first" },
    ])
)]
#[case::nested_locator_and_last(
    "#items",
    json!([
        { "kind": "locator", "locator": { "selector": "li" } },
        { "kind": "filter", "has": { "selector": ".badge" } },
        { "kind": "last" },
    ])
)]
#[case::negative_nth(
    "li",
    json!([
        { "kind": "filter", "has_text": "Second", "visible": true },
        { "kind": "nth", "index": -2 },
    ])
)]
fn a_composed_locator_chain_resolves_and_clicks_the_target(
    #[case] selector: &str,
    #[case] steps: Value,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut page = OnTask::open(
        &env,
        &cache,
        &proving_ground,
        "actionability/34",
        Surface::SdkTypescript,
        10_000,
    );

    let clicked = page.click_locator(selector, &steps);
    let verdict = outcome(&proving_ground, "actionability/34", ToolStatus::Success);
    page.finish();

    assert_eq!(
        (&clicked["result"], &verdict["outcome"]),
        (&json!({}), &json!("verified")),
        "clicked={clicked} verdict={verdict}"
    );
}

/// Composed locators work across non-click operations (`locator.evaluate_all`,
/// `locator.wait_for`, `locator.wait_for_count`), honor `filter.has_not`,
/// pre-validate malformed nested selectors/regexes even when `current` is empty
/// or short-circuited, preserve document order across open shadow roots, and
/// collect `<slot>` text in slot order without unslotted light-DOM text (#2329).
/// Covers: operation:locator.evaluate_all, operation:locator.wait_for, operation:locator.wait_for_count, operation:locator.click, error:pattern_unsupported
#[test]
fn composed_locators_cover_waits_evaluate_all_has_not_validation_and_shadow_dom() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut page = OnTask::open(
        &env,
        &cache,
        &proving_ground,
        "actionability/34",
        Surface::SdkTypescript,
        5_000,
    );

    assert_composed_waits_and_has_not(&mut page);
    assert_composed_prevalidation_and_regex(&mut page);
    assert_composed_shadow_dom_order_and_slots(&mut page);
    page.finish();
}

fn assert_composed_waits_and_has_not(page: &mut OnTask) {
    // filter.has_not + locator.evaluate_all excludes #second-a (which has .badge).
    let has_not = page.call_locator(
        "locator.evaluate_all",
        "li",
        &json!([
            {
                "kind": "filter",
                "has_text": "Second",
                "visible": true,
                "has_not": { "selector": ".badge" },
            }
        ]),
        &json!({ "function": "(els) => els.map((el) => el.id)" }),
    );
    assert_eq!(has_not["result"]["value"], json!(["second-b"]), "{has_not}");

    // Composed locator.wait_for (visible) and locator.wait_for_count.
    let waited = page.call_locator(
        "locator.wait_for",
        "li",
        &json!([
            {
                "kind": "filter",
                "has_text": "Second",
                "has": { "selector": ".badge" },
            }
        ]),
        &json!({ "state": "visible" }),
    );
    assert_eq!(waited["result"], json!({}), "{waited}");

    let counted = page.call_locator(
        "locator.wait_for_count",
        "li",
        &json!([{ "kind": "filter", "has_text": "Second", "visible": true }]),
        &json!({ "count": { "min": 2, "max": 2 } }),
    );
    assert_eq!(counted["result"]["count"], json!(2), "{counted}");
}

fn assert_composed_prevalidation_and_regex(page: &mut OnTask) {
    // F3: Playwright `>>` chains fail with `selector_invalid` (ADR 0085) and
    // unparsable nested CSS fails immediately with `invalid_params` even when
    // current is empty or an earlier filter predicate short-circuits.
    for (bad_selector, expected_code) in [
        ("div >> span", "selector_invalid"),
        ("div[", "invalid_params"),
    ] {
        let empty_has_invalid = json!([{ "kind": "filter", "has": { "selector": bad_selector } }]);
        let short_circuit_has_not = json!([
            {
                "kind": "filter",
                "has_text": "no-such-text",
                "has_not": { "selector": bad_selector },
            }
        ]);
        let empty_nested_invalid =
            json!([{ "kind": "locator", "locator": { "selector": bad_selector } }]);
        for (method, selector, steps, extra) in [
            ("locator.click", "#absent", &empty_has_invalid, json!({})),
            (
                "locator.wait_for",
                "#absent",
                &empty_has_invalid,
                json!({ "state": "detached" }),
            ),
            (
                "locator.evaluate_all",
                "#absent",
                &empty_has_invalid,
                json!({ "function": "(els) => els.length" }),
            ),
            (
                "locator.evaluate_all",
                "li",
                &short_circuit_has_not,
                json!({ "function": "(els) => els.length" }),
            ),
            (
                "locator.evaluate_all",
                "#absent",
                &empty_nested_invalid,
                json!({ "function": "(els) => els.length" }),
            ),
        ] {
            let reply = page.call_locator(method, selector, steps, &extra);
            assert_eq!(
                reply["error"]["data"]["code"],
                json!(expected_code),
                "expected {expected_code} for {method} on {selector} {steps}: {reply}"
            );
        }
    }

    // F4: ADR 0081 regex syntax & flag enforcement.
    let lookaround = page.call_locator(
        "locator.evaluate_all",
        "li",
        &json!([{ "kind": "filter", "has_text": { "pattern": "(?=Second)" } }]),
        &json!({ "function": "(els) => els.length" }),
    );
    assert_eq!(
        lookaround["error"]["data"]["code"],
        json!("pattern_unsupported"),
        "{lookaround}"
    );
    let sticky = page.call_locator(
        "locator.evaluate_all",
        "li",
        &json!([{ "kind": "filter", "has_text": { "pattern": "Second", "flags": "y" } }]),
        &json!({ "function": "(els) => els.length" }),
    );
    assert_eq!(
        sticky["error"]["data"]["code"],
        json!("invalid_params"),
        "{sticky}"
    );
}

fn assert_composed_shadow_dom_order_and_slots(page: &mut OnTask) {
    // F7 & F8: shadow-DOM document order and <slot> text ordering without unslotted text.
    let injected = page.evaluate_page(
        r#"() => {
            const wrap = document.createElement('div');
            wrap.id = 'shadow-wrap';
            const host = document.createElement('div');
            host.id = 'sh-host';
            const shadow = host.attachShadow({ mode: 'open' });
            const inShadow = document.createElement('button');
            inShadow.id = 'in-shadow';
            inShadow.textContent = 'Shadow';
            shadow.appendChild(inShadow);
            const inLight = document.createElement('button');
            inLight.id = 'in-light';
            inLight.textContent = 'Light';
            wrap.append(host, inLight);

            const slotHost = document.createElement('div');
            slotHost.id = 'slot-host';
            const unslotted = document.createElement('span');
            unslotted.textContent = 'UnslottedSecret';
            const slotted = document.createElement('span');
            slotted.slot = 'mid';
            slotted.textContent = 'Middle';
            slotHost.append(unslotted, slotted);
            const slotShadow = slotHost.attachShadow({ mode: 'open' });
            slotShadow.innerHTML = '<span>Prefix </span><slot name="mid">Fallback</slot><span> Suffix</span>';

            document.body.append(wrap, slotHost);
            return true;
        }"#,
    );
    assert_eq!(injected["result"]["value"], json!(true), "{injected}");

    let order = page.call_locator(
        "locator.evaluate_all",
        "#shadow-wrap",
        &json!([{ "kind": "locator", "locator": { "selector": "button" } }]),
        &json!({ "function": "(els) => els.map((el) => el.id)" }),
    );
    assert_eq!(
        order["result"]["value"],
        json!(["in-shadow", "in-light"]),
        "{order}"
    );

    let first_direct = page.call_locator(
        "locator.evaluate_all",
        "#shadow-wrap button, #in-shadow",
        &json!([{ "kind": "first" }]),
        &json!({ "function": "(els) => els.map((el) => el.id)" }),
    );
    let first_via_or = page.call_locator(
        "locator.evaluate_all",
        "#absent",
        &json!([
            { "kind": "or", "locator": { "selector": "#shadow-wrap button, #in-shadow" } },
            { "kind": "first" },
        ]),
        &json!({ "function": "(els) => els.map((el) => el.id)" }),
    );
    assert_eq!(
        (
            &first_direct["result"]["value"],
            &first_via_or["result"]["value"]
        ),
        (&json!(["in-shadow"]), &json!(["in-shadow"])),
        "direct={first_direct} or={first_via_or}"
    );

    let slot_ordered = page.call_locator(
        "locator.evaluate_all",
        "#slot-host",
        &json!([{ "kind": "filter", "has_text": "Prefix Middle Suffix" }]),
        &json!({ "function": "(els) => els.map((el) => el.id)" }),
    );
    assert_eq!(
        slot_ordered["result"]["value"],
        json!(["slot-host"]),
        "{slot_ordered}"
    );
    let slot_unslotted = page.call_locator(
        "locator.evaluate_all",
        "#slot-host",
        &json!([{ "kind": "filter", "has_text": "UnslottedSecret" }]),
        &json!({ "function": "(els) => els.map((el) => el.id)" }),
    );
    assert_eq!(
        slot_unslotted["result"]["value"],
        json!([]),
        "{slot_unslotted}"
    );
    let slot_fallback = page.call_locator(
        "locator.evaluate_all",
        "#slot-host",
        &json!([{ "kind": "filter", "has_text": "Fallback" }]),
        &json!({ "function": "(els) => els.map((el) => el.id)" }),
    );
    assert_eq!(
        slot_fallback["result"]["value"],
        json!([]),
        "{slot_fallback}"
    );
}

/// A composed locator chain that still matches two elements at the deadline
/// raises `target_not_unique`, rendering the composed locator and each match's
/// `.nth(i)` locator in the caller's surface form (#2329).
/// Covers: error:target_not_unique, operation:locator.click
#[rstest]
#[case::or_typescript(
    Surface::SdkTypescript,
    "#second-a",
    json!([{ "kind": "or", "locator": { "selector": "#second-b" } }]),
    "page.locator('#second-a').or(page.locator('#second-b'))",
    [
        "page.locator('#second-a').or(page.locator('#second-b')).nth(0)",
        "page.locator('#second-a').or(page.locator('#second-b')).nth(1)",
    ]
)]
#[case::or_python(
    Surface::SdkPython,
    "#second-a",
    json!([{ "kind": "or", "locator": { "selector": "#second-b" } }]),
    "page.locator(\"#second-a\").or_(page.locator(\"#second-b\"))",
    [
        "page.locator(\"#second-a\").or_(page.locator(\"#second-b\")).nth(0)",
        "page.locator(\"#second-a\").or_(page.locator(\"#second-b\")).nth(1)",
    ]
)]
#[case::filter_typescript(
    Surface::SdkTypescript,
    "li",
    json!([{ "kind": "filter", "has_text": "Second", "visible": true }]),
    "page.locator('li').filter({ hasText: 'Second', visible: true })",
    [
        "page.locator('li').filter({ hasText: 'Second', visible: true }).nth(0)",
        "page.locator('li').filter({ hasText: 'Second', visible: true }).nth(1)",
    ]
)]
#[case::filter_python(
    Surface::SdkPython,
    "li",
    json!([{ "kind": "filter", "has_text": "Second", "visible": true }]),
    "page.locator(\"li\").filter(has_text=\"Second\", visible=True)",
    [
        "page.locator(\"li\").filter(has_text=\"Second\", visible=True).nth(0)",
        "page.locator(\"li\").filter(has_text=\"Second\", visible=True).nth(1)",
    ]
)]
fn a_composed_locator_matching_two_elements_raises_target_not_unique(
    #[case] surface: Surface,
    #[case] selector: &str,
    #[case] steps: Value,
    #[case] expected_target: &str,
    #[case] expected_locators: [&str; 2],
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut page = OnTask::open(
        &env,
        &cache,
        &proving_ground,
        "actionability/34",
        surface,
        500,
    );

    let clicked = page.click_locator(selector, &steps);
    page.finish();

    let details: TargetNotUniqueDetails = serde_json::from_value(clicked["error"]["data"].clone())
        .unwrap_or_else(|error| panic!("{error}: {clicked}"));
    assert_eq!(
        (
            &clicked["error"]["data"]["code"],
            details.target.as_str(),
            details
                .matches
                .iter()
                .map(|found| found.locator.as_str())
                .collect::<Vec<_>>(),
            details.matches.len(),
        ),
        (
            &json!("target_not_unique"),
            expected_target,
            expected_locators.to_vec(),
            2,
        ),
        "{clicked}"
    );
}

/// A composed locator resolves in one page evaluation per check: the counted
/// CDP commands of a composed click match a plain locator click's (#2329).
/// Covers: operation:locator.click
#[test]
fn a_composed_locator_click_sends_the_same_cdp_commands_as_a_plain_locator() {
    let run_click = |composed: bool| -> BTreeMap<String, usize> {
        let env = TestEnv::new();
        let proving_ground = ProvingGround::start(&env, SEED).unwrap();
        let cache = browser_cache(&env).unwrap();
        let mut settings = Map::new();
        settings.insert("live_view".to_owned(), json!({ "hiding": "off" }));
        settings.insert("consent".to_owned(), json!({ "handling": "detect" }));
        settings.insert(
            "session".to_owned(),
            json!({ "page_check": { "login_page": { "kind": "glob", "pattern": "**/login" } } }),
        );
        settings.insert("browser".to_owned(), json!({ "cdp_command_log": true }));
        let mut page = OnTask::open_with(
            &env,
            &cache,
            &proving_ground,
            "actionability/34",
            Surface::SdkTypescript,
            10_000,
            &settings,
        );
        let clicked = if composed {
            page.click_locator(
                "li",
                &json!([
                    {
                        "kind": "filter",
                        "has_text": "Second",
                        "has": { "selector": ".badge" },
                        "visible": true,
                    },
                    { "kind": "and", "locator": { "selector": ".active" } },
                    { "kind": "nth", "index": 0 },
                ]),
            )
        } else {
            page.act(Step::Click("#second-a"))
        };
        assert_eq!(clicked["result"], json!({}), "{clicked}");
        page.finish();
        traced_counts(&env)
    };

    let plain = run_click(false);
    let composed = run_click(true);

    assert_eq!(
        (
            composed.get("Page.createIsolatedWorld"),
            composed.get("Runtime.callFunctionOn"),
            composed.get("Input.dispatchMouseEvent"),
            composed.get("Runtime.enable"),
        ),
        (
            plain.get("Page.createIsolatedWorld"),
            plain.get("Runtime.callFunctionOn"),
            plain.get("Input.dispatchMouseEvent"),
            plain.get("Runtime.enable"),
        ),
        "plain={plain:?} composed={composed:?}"
    );
}

/// `locator click`, generated from the catalog: no engine holds the page
/// it names, so it fails with `closed`.
/// Covers: command:locator.click
#[rstest]
#[case::attached(Mode::Attached)]
#[case::daemon(Mode::Daemon)]
fn locator_click_on_a_page_no_engine_holds_fails_with_closed(#[case] mode: Mode) {
    fails_with_closed(&["locator", "click"], mode);
}

/// `locator fill`, generated from the catalog: no engine holds the page
/// it names, so it fails with `closed`.
/// Covers: command:locator.fill
#[rstest]
#[case::attached(Mode::Attached)]
#[case::daemon(Mode::Daemon)]
fn locator_fill_on_a_page_no_engine_holds_fails_with_closed(#[case] mode: Mode) {
    fails_with_closed(&["locator", "fill", "--value", "Goodfetch"], mode);
}

/// `locator press`, generated from the catalog: no engine holds the page
/// it names, so it fails with `closed`.
/// Covers: command:locator.press
#[rstest]
#[case::attached(Mode::Attached)]
#[case::daemon(Mode::Daemon)]
fn locator_press_on_a_page_no_engine_holds_fails_with_closed(#[case] mode: Mode) {
    fails_with_closed(&["locator", "press", "--key", "Enter"], mode);
}

/// All Playwright locator action and state-query CLI commands generated from
/// the catalog reach the CLI and fail with `closed` on an unknown page.
#[rstest]
/// Covers: command:locator.aria-snapshot
#[case::aria_snapshot(&["locator", "aria-snapshot"])]
/// Covers: command:locator.blur
#[case::blur(&["locator", "blur"])]
/// Covers: command:locator.check
#[case::check(&["locator", "check"])]
/// Covers: command:locator.clear
#[case::clear(&["locator", "clear"])]
/// Covers: command:locator.count
#[case::count(&["locator", "count"])]
/// Covers: command:locator.dblclick
#[case::dblclick(&["locator", "dblclick"])]
/// Covers: command:locator.drag-to
#[case::drag_to(&["locator", "drag-to", "--target", r##"{"page_id":"page-1","selector":"#dest"}"##])]
/// Covers: command:locator.focus
#[case::focus(&["locator", "focus"])]
/// Covers: command:locator.hover
#[case::hover(&["locator", "hover"])]
/// Covers: command:locator.is-hidden
#[case::is_hidden(&["locator", "is-hidden"])]
/// Covers: command:locator.is-visible
#[case::is_visible(&["locator", "is-visible"])]
/// Covers: command:locator.press-sequentially
#[case::press_sequentially(&["locator", "press-sequentially", "--text", "hi"])]
/// Covers: command:locator.scroll-into-view-if-needed
#[case::scroll_into_view_if_needed(&["locator", "scroll-into-view-if-needed"])]
/// Covers: command:locator.select-option
#[case::select_option(&["locator", "select-option", "--values", r#"{"value":"a"}"#])]
/// Covers: command:locator.select-text
#[case::select_text(&["locator", "select-text"])]
/// Covers: command:locator.set-checked
#[case::set_checked(&["locator", "set-checked", "--checked"])]
/// Covers: command:locator.set-input-files
#[case::set_input_files(&["locator", "set-input-files", "--files", r#"{"name":"a.txt","mime_type":"text/plain","content_base64":""}"#])]
/// Covers: command:locator.tap
#[case::tap(&["locator", "tap"])]
/// Covers: command:locator.uncheck
#[case::uncheck(&["locator", "uncheck"])]
fn locator_commands_on_a_page_no_engine_holds_fail_with_closed(#[case] command: &[&str]) {
    fails_with_closed(command, Mode::Attached);
}

/// Runs the locator command `command` in `mode` on a page no engine
/// holds, and asserts that it fails with `closed`, naming its operation.
fn fails_with_closed(command: &[&str], mode: Mode) {
    let env = TestEnv::new();
    let mut arguments = command.to_vec();
    arguments.extend([
        "--locator",
        r##"{"page_id":"page-1","selector":"#target"}"##,
        "--json",
    ]);

    let checked = cli(&env, COLLIE)
        .args(arguments)
        .mode(mode)
        .json("CommandFailed")
        .unwrap();

    assert_eq!(
        (
            checked.output.exit,
            &checked.documents[0]["error"]["code"],
            &checked.documents[0]["error"]["operation"],
        ),
        (
            Some(3),
            &json!("closed"),
            &json!(format!("locator.{}", command[1].replace('-', "_"))),
        )
    );
}
