use goodfetch_protocol::connection::Form;
use goodfetch_protocol::page::functions::{
    LOCATOR_EVALUATE_ALL, LOCATOR_SCROLL_COLLECT, PAGE_EVALUATE, World,
};
use goodfetch_protocol::page::waits::{LOCATOR_WAIT_FOR_FUNCTION, PAGE_WAIT_FOR_FUNCTION};
use rstest::rstest;
use serde_json::json;

use super::{
    COLLECT, Matches, Prepared, TARGETS, Thrown, WALK, error_message, failed, init_script, prepare,
    prepare_empty_locator_all, prepare_on_element, prepare_on_locator, prepare_scroll_collect,
    walker_installer,
};

/// A source that is one function, comments and a closing `;` around it
/// allowed, is called with its argument: it takes one, which the script
/// sent passes it.
#[rstest]
#[case::arrow("() => { window.mark = 1; }")]
#[case::arrow_with_one_parameter("mark => { window.mark = mark; }")]
#[case::arrow_with_an_expression_body("(mark) => (window.mark = mark)")]
#[case::function("function () { window.mark = 1; }")]
#[case::named_async_function("async function patch(mark) { window.mark = mark; }")]
#[case::generator("function* marks() { yield 1; }")]
#[case::comment_before("// marks the window\n() => { window.mark = 1; }")]
#[case::block_comment_before("/* marks */ async () => { window.mark = 1; }")]
#[case::comment_and_semicolon_after("() => { window.mark = 1; }; // done")]
#[case::braces_in_strings_and_comments(
    "function () { const close = '}'; /* } */ window.mark = `${close}`; }"
)]
fn a_function_is_called_with_its_argument(#[case] source: &str) {
    let script = init_script(source, Some(&json!({ "mark": "passed" }))).ok();
    assert!(
        script
            .as_deref()
            .is_some_and(|script| script.contains(r#"{\"mark\":\"passed\"}"#)),
        "{source:?} gave {script:?}"
    );
}

/// A source that is more than one function, or none, runs as it is, and
/// is refused an argument.
#[rstest]
#[case::statement("window.mark = 1;")]
#[case::declaration_then_call("function patch() { window.mark = 1; }\npatch();")]
#[case::declaration_then_call_on_one_line("function patch() { window.mark = 1; }; patch();")]
#[case::called_at_once("(() => { window.mark = 1; })();")]
#[case::arrow_then_statement("() => 1; window.mark = 1;")]
#[case::identifier_statement("patch();")]
fn a_script_runs_as_it_is_and_takes_no_argument(#[case] source: &str) {
    assert_eq!(init_script(source, None).ok().as_deref(), Some(source));
    assert!(init_script(source, Some(&json!(1))).is_err());
}

/// An error's message is its description's first line past its name, with
/// or without one, and none for the name alone.
#[rstest]
#[case::named(
    Some("TypeError"),
    "TypeError: the page said no\n    at <anonymous>:1:7",
    "the page said no"
)]
#[case::name_alone(Some("Error"), "Error\n    at <anonymous>:1:7", "")]
#[case::other_name(
    Some("RangeError"),
    "SyntaxError: Unexpected token",
    "SyntaxError: Unexpected token"
)]
#[case::no_name(None, "Uncaught 42", "Uncaught 42")]
fn an_errors_message_is_its_first_line_past_its_name(
    #[case] name: Option<&str>,
    #[case] description: &str,
    #[case] message: &str,
) {
    assert_eq!(error_message(name, description), message);
}

/// A `ReferenceError`'s fix spells the call of the operation that ran,
/// in the form the program declares: a locator's page function takes its
/// matches first, so the fix's function takes the argument second.
#[rstest]
#[case::page_evaluate(PAGE_EVALUATE.name, Form::Typescript, "page.evaluate((x) => …, x)")]
#[case::page_evaluate_python(PAGE_EVALUATE.name, Form::Python, "page.evaluate(\"(x) => …\", x)")]
#[case::locator_evaluate_all(
    LOCATOR_EVALUATE_ALL.name,
    Form::Typescript,
    "locator.evaluateAll((elements, x) => …, x)"
)]
#[case::locator_evaluate_all_python(
    LOCATOR_EVALUATE_ALL.name,
    Form::Python,
    "locator.evaluate_all(\"(elements, x) => …\", x)"
)]
#[case::page_wait_for_function(
    PAGE_WAIT_FOR_FUNCTION.name,
    Form::Typescript,
    "page.waitForFunction((x) => …, x)"
)]
#[case::page_wait_for_function_python(
    PAGE_WAIT_FOR_FUNCTION.name,
    Form::Python,
    "page.wait_for_function(\"(x) => …\", x)"
)]
#[case::locator_wait_for_function(
    LOCATOR_WAIT_FOR_FUNCTION.name,
    Form::Typescript,
    "locator.waitForFunction((element, x) => …, x)"
)]
#[case::locator_wait_for_function_python(
    LOCATOR_WAIT_FOR_FUNCTION.name,
    Form::Python,
    "locator.wait_for_function(\"(element, x) => …\", x)"
)]
#[case::locator_scroll_collect(
    LOCATOR_SCROLL_COLLECT.name,
    Form::Typescript,
    "locator.scrollCollect((row, x) => …, x)"
)]
fn a_reference_errors_fix_spells_the_call_of_its_operation(
    #[case] operation: &'static str,
    #[case] form: Form,
    #[case] call: &str,
) {
    let thrown = Thrown {
        name: Some("ReferenceError".to_owned()),
        message: "x is not defined".to_owned(),
        stack: None,
    };

    let fix = failed(thrown, (form, operation))
        .details()
        .and_then(|details| details["fix"].as_str().map(ToOwned::to_owned))
        .unwrap_or_default();

    assert!(
        fix.contains("`x`") && fix.contains(&format!("`{call}`")),
        "{fix}"
    );
}

/// Isolated-world prepared page functions invoke the context's installed
/// walker handle and carry none of `walk.js`, `targets.js`, `collect.js`, or
/// `resolve.js`, while the one-time installer carries all four.
#[test]
fn isolated_prepared_calls_omit_walker_and_helpers_which_installer_bundles() {
    let installer = walker_installer();
    assert!(installer.contains(WALK));
    assert!(installer.contains(TARGETS));
    assert!(installer.contains(COLLECT));
    assert!(installer.contains(crate::locator::RESOLVE_JS));

    let eval = prepare("() => 1", None, World::Isolated);
    let Prepared::Isolated(eval_body) = eval else {
        panic!("expected isolated call");
    };
    assert!(!eval_body.contains(WALK));
    assert!(eval_body.contains("this.walk("));
    assert!(eval_body.contains(".bind(globalThis)"));

    let locator = prepare_on_locator(
        "(el) => el.textContent",
        None,
        (crate::locator::LocatorRef::plain(".item"), Matches::One),
        goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
        World::Isolated,
    )
    .expect("plain locator validates");
    let Prepared::Isolated(locator_body) = locator else {
        panic!("expected isolated locator call");
    };
    assert!(!locator_body.contains(WALK));
    assert!(!locator_body.contains(TARGETS));
    assert!(!locator_body.contains(crate::locator::RESOLVE_JS));
    assert!(locator_body.contains("this.targets("));
    assert!(locator_body.contains("this.resolveLocator"));

    let collect = prepare_scroll_collect(
        "(row) => ({ key: row.id, value: null })",
        None,
        crate::locator::LocatorRef::plain("li"),
        goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
        World::Isolated,
    )
    .expect("plain locator validates");
    let Prepared::Isolated(collect_body) = collect else {
        panic!("expected isolated scroll_collect call");
    };
    assert!(!collect_body.contains(WALK));
    assert!(!collect_body.contains(TARGETS));
    assert!(!collect_body.contains(COLLECT));
    assert!(!collect_body.contains(crate::locator::RESOLVE_JS));
    assert!(collect_body.contains("this.collect"));
    assert!(collect_body.contains("this.resolveLocator"));
}

#[derive(Clone, Copy)]
enum IsolatedPrepKind {
    Prepare,
    PrepareOnLocator,
    PrepareScrollCollect,
    PrepareEmptyLocatorAll,
    PrepareOnElement,
}

/// B2: every `World::Isolated` wrapper uses a zero-parameter outer function
/// (`arguments[0]`) so no wrapper parameter (such as `m`) leaks into user
/// function lexical scope.
#[rstest::rstest]
#[case::prepare(IsolatedPrepKind::Prepare)]
#[case::prepare_on_locator(IsolatedPrepKind::PrepareOnLocator)]
#[case::prepare_scroll_collect(IsolatedPrepKind::PrepareScrollCollect)]
#[case::prepare_empty_locator_all(IsolatedPrepKind::PrepareEmptyLocatorAll)]
#[case::prepare_on_element(IsolatedPrepKind::PrepareOnElement)]
fn isolated_prepared_calls_use_zero_param_outer_wrapper(#[case] kind: IsolatedPrepKind) {
    let body = match kind {
        IsolatedPrepKind::Prepare => {
            let Prepared::Isolated(body) = prepare("() => 1", None, World::Isolated) else {
                panic!("expected isolated call");
            };
            body
        }
        IsolatedPrepKind::PrepareOnLocator => {
            let Prepared::Isolated(body) = prepare_on_locator(
                "(el) => el.textContent",
                None,
                (crate::locator::LocatorRef::plain(".item"), Matches::One),
                goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
                World::Isolated,
            )
            .expect("plain locator validates") else {
                panic!("expected isolated locator call");
            };
            body
        }
        IsolatedPrepKind::PrepareScrollCollect => {
            let Prepared::Isolated(body) = prepare_scroll_collect(
                "(row) => ({ key: row.id, value: null })",
                None,
                crate::locator::LocatorRef::plain("li"),
                goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE,
                World::Isolated,
            )
            .expect("plain locator validates") else {
                panic!("expected isolated scroll_collect call");
            };
            body
        }
        IsolatedPrepKind::PrepareEmptyLocatorAll => {
            let Prepared::Isolated(body) =
                prepare_empty_locator_all("(els) => els.length", None, World::Isolated)
            else {
                panic!("expected isolated empty locator_all call");
            };
            body
        }
        IsolatedPrepKind::PrepareOnElement => {
            prepare_on_element("(el) => el.id", None, World::Isolated)
        }
    };
    assert!(
        body.starts_with("function() {"),
        "isolated wrapper must use zero-param outer function to avoid lexical scope leaks: {body}"
    );
    assert!(
        body.contains("arguments[0]"),
        "isolated wrapper must read call argument via outer arguments[0]: {body}"
    );
    assert!(
        !body.contains("function(m)"),
        "isolated wrapper must not bind wrapper parameter `m` in user function scope: {body}"
    );
}
