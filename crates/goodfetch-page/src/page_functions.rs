//! Page functions (ADR 0085): JavaScript source run in a page with one
//! explicit JSON argument, its result crossing back as JSON. In the main
//! world, [`prepare`] builds a `Runtime.evaluate` expression calling the
//! walker (`walk.js`) with the program's source in a thunk of its own; in the
//! isolated world, [`prepare`] builds a `Runtime.callFunctionOn` body that
//! invokes the context's installed walker handle ([`walker_installer`])
//! without resending `walk.js`, `targets.js`, or `collect.js`, binding the
//! thunk to `globalThis` so the source sees the page's globals and its
//! argument only. The walker answers the result's JSON, the first value
//! outside JSON by its path and kind (`page_value_invalid`), or what the page
//! threw (`page_function_failed`). An init script is the source called with
//! its argument when it is a function, or the script as it is, which the
//! page's owner adds (`init_scripts`). Each Session's first main-world call
//! and first init script are marked in its Provenance (ADRs 0019 and 0021).
//! `page.wait_for_function` runs the same prepared call again at each
//! interval until its result is truthy ([`until_truthy`]). A locator's page
//! function, `locator.evaluate_all`'s and `locator.wait_for_function`'s,
//! takes the locator's matches first, found in its world by `targets.js`
//! ([`prepare_on_locator`]): every match, or the one match, a check while
//! there are none or several answering no value, which is falsy. A scroll
//! collection's step reads every match through `collect.js`, which calls the
//! program's function with each and answers the rows it kept
//! ([`prepare_scroll_collect`]).

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::functions::{
    Evaluated, LOCATOR_EVALUATE, LOCATOR_EVALUATE_ALL, LOCATOR_SCROLL_COLLECT, PAGE_EVALUATE,
    PAGE_FUNCTION_FAILED, PAGE_VALUE_INVALID, PageFunctionFailedDetails, PageValueDirection,
    PageValueInvalidDetails, PageValueKind, World,
};
use goodfetch_protocol::page::waits::{LOCATOR_WAIT_FOR_FUNCTION, PAGE_WAIT_FOR_FUNCTION};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::{connection::Form, naming};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::locator::{self, LocatorRef};
use crate::trace;

/// The walker, a function expression the engine calls with the thunk of
/// the program's source, its argument and whether one was given.
const WALK: &str = include_str!("page_functions/walk.js");

/// The finder of a locator's matches, a function the engine calls with the
/// selector, composed steps, whether the page function takes one match, and
/// `resolveLocator`, which answers the thunk the walker calls.
const TARGETS: &str = include_str!("page_functions/targets.js");

/// A scroll collection's step, a function the engine calls with the
/// program's function, which answers the page function the walker calls
/// with every match.
const COLLECT: &str = include_str!("page_functions/collect.js");

/// The Provenance action that marks a main-world injection.
const MAIN_WORLD_INJECTION: &str = "main_world_injection";

/// A page function call prepared once for its target world before
/// evaluation or polling (`wait_for_function`, `scroll_collect`).
#[derive(Clone, Debug)]
pub(crate) enum Prepared {
    /// Main-world expression evaluated via `Runtime.evaluate`.
    Main(String),
    /// Isolated-world `Runtime.callFunctionOn` body invoked on the
    /// context's installed walker handle (carries no `walk.js`, `targets.js`,
    /// or `collect.js` source).
    Isolated(String),
}

impl Prepared {
    /// The world this prepared call targets.
    pub(crate) const fn world(&self) -> World {
        match self {
            Self::Main(_) => World::Main,
            Self::Isolated(_) => World::Isolated,
        }
    }
}

/// The one-time `Runtime.callFunctionOn` installer that builds and returns
/// the walker helper object (`{ walk, targets, collect, resolveLocator }`) in
/// an isolated page-functions context so every subsequent call invokes it by
/// handle. Installs the shared per-world `SHADOW_OBSERVER_JS` observer across
/// light DOM, open and registered closed shadow roots, and lazy `onRoot`
/// discovery so closed-shadow-root caches stay fresh with zero extra CDP
/// commands on static documents.
pub(crate) fn walker_installer() -> &'static str {
    static INSTALLER: LazyLock<String> = LazyLock::new(|| {
        let resolve = locator::RESOLVE_JS;
        let shadow_observer = locator::SHADOW_OBSERVER_JS;
        format!(
            "function() {{ \
                const obs = ({shadow_observer})(); \
                const rawResolve = ({resolve}); \
                const resolveLocator = (sc0, q, st, sh, by, ta) => rawResolve(sc0, q, st, sh, by, ta, obs.onRoot); \
                const rawWalk = ({WALK}); \
                const walk = async function(thunk, argument, given, targets, wrap, domMode) {{ \
                    if (domMode === 1) {{ \
                        if (obs.drain()) {{ \
                            return {{ __proto__: null, dom_mutated_before: true }}; \
                        }} \
                        if (targets !== undefined) {{ \
                            const found = targets(); \
                            if (obs.drain()) {{ \
                                return {{ __proto__: null, dom_mutated_before: true }}; \
                            }} \
                            return await rawWalk(thunk, argument, given, () => found, wrap); \
                        }} \
                    }} \
                    if (domMode === 2) {{ \
                        obs.reset(); \
                    }} \
                    return await rawWalk(thunk, argument, given, targets, wrap); \
                }}; \
                return {{ walk, targets: ({TARGETS}), collect: ({COLLECT}), resolveLocator }}; \
            }}"
        )
    });
    &INSTALLER
}

/// Prepares `function` with `arg` for `world`: in the main world, an
/// expression for `Runtime.evaluate`; in the isolated world, a compact
/// `Runtime.callFunctionOn` body invoking the context's installed walker
/// handle without resending `walk.js`.
pub(crate) fn prepare(function: &str, arg: Option<&Value>, world: World) -> Prepared {
    match world {
        World::Main => Prepared::Main(called(function, arg, "undefined")),
        World::Isolated => Prepared::Isolated(on_handle(function, arg, "undefined", "undefined")),
    }
}

/// Which matches of its locator a page function takes first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Matches {
    /// The array of every match, none included (`locator.evaluate_all`).
    All,
    /// The one match (`locator.wait_for_function`); none or several make
    /// the check answer no value.
    One,
}

/// Prepares `function` with `arg` for `world` when a frame-scoped
/// `locator.evaluate_all` resolves to no matching frames, so the user's
/// function still runs with an empty element array `[]` and its argument.
pub(crate) fn prepare_empty_locator_all(
    function: &str,
    arg: Option<&Value>,
    world: World,
) -> Prepared {
    let empty_targets = "() => ({ __proto__: null, target: [] })";
    match world {
        World::Main => Prepared::Main(called(function, arg, empty_targets)),
        World::Isolated => Prepared::Isolated(on_handle(function, arg, empty_targets, "undefined")),
    }
}

/// Prepares a `Runtime.callFunctionOn` body invoked on a resolved `Element`
/// (`this`) for `locator.evaluate` in `world`: in `World::Main`, inlines
/// `walk.js` and passes `this` without touching `Function.prototype.bind`; in
/// `World::Isolated`, expects the context's installed walker handle as
/// `arguments[0]` so no wrapper variable enters the user function's lexical
/// scope (ADR 0085).
pub(crate) fn prepare_on_element(function: &str, arg: Option<&Value>, world: World) -> String {
    let text = arg.map_or_else(|| "null".to_owned(), Value::to_string);
    let literal = Value::String(text).to_string();
    let given = arg.is_some();
    match world {
        World::Main => format!(
            "function() {{ return ({WALK})(function() {{ return (\n{function}\n); }}, JSON.parse({literal}), {given}, () => ({{ __proto__: null, target: this }})); }}"
        ),
        World::Isolated => format!(
            "function() {{ return arguments[0].walk(function() {{ return (\n{function}\n); }}.bind(globalThis), JSON.parse({literal}), {given}, () => ({{ __proto__: null, target: this }}), undefined, 0); }}"
        ),
    }
}

/// Prepares a main-world `Runtime.callFunctionOn` body invoked on the first
/// resolved element (`this`) with any remaining resolved elements passed as
/// `arguments`, keeping the user function isolated from all wrapper locals and
/// immune to `Function.prototype.bind` / `Array.prototype` numeric-setter
/// tampering (ADRs 0085 and 0121).
fn on_elements_main(function: &str, arg: Option<&Value>, wrap: &str) -> String {
    let text = arg.map_or_else(|| "null".to_owned(), Value::to_string);
    let literal = Value::String(text).to_string();
    let given = arg.is_some();
    format!(
        "function() {{ return ({WALK})(function() {{ return (\n{function}\n); }}, JSON.parse({literal}), {given}, () => {{ const a = [this]; for (let i = 0; i < arguments.length; i += 1) Object.defineProperty(a, i + 1, {{ __proto__: null, value: arguments[i], writable: true, enumerable: true, configurable: true }}); return {{ __proto__: null, target: a }}; }}, {wrap}); }}"
    )
}

/// Prepares a main-world `Runtime.callFunctionOn` body invoked on the first
/// resolved element (`this`) with any remaining resolved elements passed as
/// `arguments`, for `locator.evaluate_all` on documents holding closed shadow
/// roots (ADR 0121).
pub(crate) fn prepare_on_elements_main(function: &str, arg: Option<&Value>) -> String {
    on_elements_main(function, arg, "undefined")
}

/// Prepares a main-world `Runtime.callFunctionOn` body invoked on the first
/// resolved element (`this`) with any remaining resolved elements passed as
/// `arguments`, wrapped by `collect.js`, for `locator.scroll_collect` on
/// documents holding closed shadow roots (ADR 0121).
pub(crate) fn prepare_scroll_collect_on_elements_main(
    function: &str,
    arg: Option<&Value>,
) -> String {
    on_elements_main(function, arg, &format!("({COLLECT})"))
}

/// Prepares a main-world `locator.scroll_collect` step with an empty match array.
pub(crate) fn prepare_empty_scroll_collect_main(function: &str, arg: Option<&Value>) -> Prepared {
    let text = arg.map_or_else(|| "null".to_owned(), Value::to_string);
    let literal = Value::String(text).to_string();
    let given = arg.is_some();
    Prepared::Main(format!(
        "({WALK})(() => (\n{function}\n), JSON.parse({literal}), {given}, () => ({{ __proto__: null, target: [] }}), ({COLLECT}))"
    ))
}

/// Prepares `function` for `locator`, with `arg`, in `world`: the locator's
/// `matches` are found in the same world and handed to the function before its
/// argument.
///
/// # Errors
///
/// `invalid_params` when `locator` violates nesting, step-count, or regex-flag
/// bounds; `pattern_unsupported` when a regex uses unsupported syntax.
pub(crate) fn prepare_on_locator(
    function: &str,
    arg: Option<&Value>,
    (locator, matches): (LocatorRef<'_>, Matches),
    test_id_attribute: &str,
    world: World,
) -> Result<Prepared, CallError> {
    locator::validate(locator)?;
    let selector = Value::String(locator.selector.to_owned()).to_string();
    let steps_json =
        serde_json::to_string(locator.steps).expect("invariant: LocatorStep serializes to JSON");
    let steps_literal = Value::String(steps_json).to_string();
    let by_json = serde_json::to_string(&locator.by)
        .expect("invariant: Option<LocatorBy> serializes to JSON");
    let by_literal = Value::String(by_json).to_string();
    let test_id_literal = Value::String(test_id_attribute.to_owned()).to_string();
    let one = matches == Matches::One;
    Ok(match world {
        World::Main => {
            let resolve = locator::RESOLVE_JS;
            Prepared::Main(called(
                function,
                arg,
                &format!(
                    "({TARGETS})({selector}, JSON.parse({steps_literal}), {one}, {resolve}, JSON.parse({by_literal}), {test_id_literal})"
                ),
            ))
        }
        World::Isolated => Prepared::Isolated(on_handle(
            function,
            arg,
            &format!(
                "this.targets({selector}, JSON.parse({steps_literal}), {one}, this.resolveLocator, JSON.parse({by_literal}), {test_id_literal})"
            ),
            "undefined",
        )),
    })
}

/// Prepares one step of a scroll collection whose locator is `locator` in
/// `world`: the program's page function `function`, called with each match and
/// `arg`, wrapped by `collect.js`, whose rows [`collected`] reads.
///
/// # Errors
///
/// `invalid_params` when `locator` violates nesting, step-count, or regex-flag
/// bounds; `pattern_unsupported` when a regex uses unsupported syntax.
pub(crate) fn prepare_scroll_collect(
    function: &str,
    arg: Option<&Value>,
    locator: LocatorRef<'_>,
    test_id_attribute: &str,
    world: World,
) -> Result<Prepared, CallError> {
    match world {
        World::Main => prepare_on_locator(
            &format!("({COLLECT})(\n{function}\n)"),
            arg,
            (locator, Matches::All),
            test_id_attribute,
            World::Main,
        ),
        World::Isolated => {
            locator::validate(locator)?;
            let selector = Value::String(locator.selector.to_owned()).to_string();
            let steps_json = serde_json::to_string(locator.steps)
                .expect("invariant: LocatorStep serializes to JSON");
            let steps_literal = Value::String(steps_json).to_string();
            let by_json = serde_json::to_string(&locator.by)
                .expect("invariant: Option<LocatorBy> serializes to JSON");
            let by_literal = Value::String(by_json).to_string();
            let test_id_literal = Value::String(test_id_attribute.to_owned()).to_string();
            Ok(Prepared::Isolated(on_handle(
                function,
                arg,
                &format!(
                    "this.targets({selector}, JSON.parse({steps_literal}), false, this.resolveLocator, JSON.parse({by_literal}), {test_id_literal})"
                ),
                "this.collect",
            )))
        }
    }
}

/// What one step of a scroll collection read: each row the program's
/// function kept, in document order, how many elements matched, and the
/// rows the list declares.
#[derive(Debug, Deserialize)]
pub(crate) struct Collected {
    /// The rows kept, each a key and its value.
    pub(crate) rows: Vec<Row>,
    /// How many elements the locator matched.
    pub(crate) matched: u64,
    /// What the list declares: a count, `-1` for unknown, or none.
    pub(crate) declared: Option<i64>,
}

/// One row a scroll collection's step kept.
#[derive(Debug, Deserialize)]
pub(crate) struct Row {
    /// Its key.
    pub(crate) key: String,
    /// Its value, `null` when the function gave none.
    #[serde(default)]
    pub(crate) value: Value,
}

/// The rows of a scroll collection's step, from `evaluated`, the answer to
/// [`prepare_scroll_collect`].
///
/// # Errors
///
/// `internal_error` when the answer is not `collect.js`'s.
pub(crate) fn collected(evaluated: Evaluated) -> Result<Collected, CallError> {
    serde_json::from_value(evaluated.value.unwrap_or(Value::Null)).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("a scroll collection's step answered no rows: {error}"),
        )
    })
}

/// The walker's call for `function` with `arg`, `targets` the expression
/// of the thunk that finds a locator's matches, or `undefined`.
fn called(function: &str, arg: Option<&Value>, targets: &str) -> String {
    let text = arg.map_or_else(|| "null".to_owned(), Value::to_string);
    let literal = Value::String(text).to_string();
    let given = arg.is_some();
    format!("({WALK})(() => (\n{function}\n), JSON.parse({literal}), {given}, {targets})")
}

/// The `Runtime.callFunctionOn` body invoking the context's installed walker
/// handle (`this`) with `function` bound to `globalThis` (so `this` inside
/// `function` is `globalThis` and no wrapper locals enter its scope). Accepts
/// an optional DOM-mutation mode argument (`0` = plain, `1` = bail before
/// running if mutated, `2` = clear prior mutation flag after sync).
fn on_handle(function: &str, arg: Option<&Value>, targets: &str, wrap: &str) -> String {
    let text = arg.map_or_else(|| "null".to_owned(), Value::to_string);
    let literal = Value::String(text).to_string();
    let given = arg.is_some();
    format!(
        "function() {{ return this.walk(function() {{ return (\n{function}\n); }}.bind(globalThis), JSON.parse({literal}), {given}, {targets}, {wrap}, arguments[0]); }}"
    )
}

/// What the walker answers.
#[derive(Deserialize)]
struct Walked {
    /// The result's JSON, `null` included; absent for `undefined`.
    #[serde(default, deserialize_with = "present")]
    value: Option<Value>,
    #[serde(default)]
    invalid: Option<Invalid>,
    #[serde(default)]
    thrown: Option<Thrown>,
    #[serde(default)]
    expression: bool,
    /// A locator's selector the page does not parse.
    #[serde(default)]
    unparsed: Option<Unparsed>,
    /// How many elements a locator matched where its page function takes
    /// one, when they were not one.
    #[serde(default)]
    missing: Option<u64>,
}

/// A locator's selector or regex pattern the page does not parse, and what it said.
#[derive(Deserialize)]
struct Unparsed {
    #[serde(default)]
    selector: Option<String>,
    message: String,
}

/// A value that is there, `null` included, which `Option<Value>` alone
/// would read as absent.
fn present<'de, D: Deserializer<'de>>(value: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(value).map(Some)
}

/// The first value outside JSON the walker met.
#[derive(Deserialize)]
struct Invalid {
    path: String,
    kind: PageValueKind,
    constructor: Option<String>,
}

/// What the page threw.
#[derive(Deserialize)]
pub(crate) struct Thrown {
    /// The error's name, such as `TypeError`.
    pub(crate) name: Option<String>,
    /// Its message.
    pub(crate) message: String,
    /// Its stack, as the page describes it.
    pub(crate) stack: Option<String>,
}

/// What a page function's evaluation answered, as the CDP module reads it:
/// the walker's answer, or what the evaluation itself threw, such as the
/// source's `SyntaxError`, before the walker ran.
pub(crate) enum Returned {
    /// The walker's answer, `null` when the evaluation gave no value.
    Walked(Value),
    /// What the evaluation threw.
    NotRun(Thrown),
}

impl Returned {
    /// Whether the isolated walker bailed before running the user's callback
    /// because DOM mutations occurred since the last closed-shadow sync.
    pub(crate) fn is_dom_mutated_before(&self) -> bool {
        matches!(
            self,
            Self::Walked(Value::Object(map))
                if map
                    .get("dom_mutated_before")
                    .and_then(Value::as_bool)
                    == Some(true)
        )
    }

    /// Whether a `Matches::One` locator evaluation reported `{ missing: n }`
    /// without invoking the user's callback.
    pub(crate) fn is_missing_target(&self) -> bool {
        matches!(self, Self::Walked(Value::Object(map)) if map.contains_key("missing"))
    }

    /// Whether a `scroll_collect` step reported zero matched elements.
    pub(crate) fn is_empty_scroll_collect(&self) -> bool {
        matches!(
            self,
            Self::Walked(Value::Object(map))
                if map
                    .get("value")
                    .and_then(|value| value.get("matched"))
                    .and_then(Value::as_u64)
                    == Some(0)
        )
    }
}

/// Runs `evaluate`, which evaluates a prepared call [`prepare`] or
/// [`prepare_on_locator`] built for the operation `operation` in its page,
/// again every `interval` on `clock`, and in each new document, until its
/// result is truthy as JavaScript judges it, and answers that result; its
/// errors are spelled in `form`.
///
/// # Errors
///
/// What [`answered`] raises for a result outside JSON or a function that
/// threw, and the browser's failures as their codes.
///
/// # Cancel safety
///
/// Dropping the future runs the function no more.
pub(crate) async fn until_truthy<F>(
    evaluate: impl Fn() -> F,
    operation: &'static str,
    (interval, clock): (Duration, &Clock),
    form: Form,
) -> Result<Evaluated, CallError>
where
    F: Future<Output = Result<Returned, CallError>>,
{
    loop {
        let returns = evaluate().await?;
        let evaluated = answered(returns, (form, operation))?;
        if truthy(evaluated.value.as_ref()) {
            return Ok(evaluated);
        }
        clock.sleep(interval).await;
    }
}

/// Whether a page function's result is truthy, as JavaScript judges it:
/// not `undefined`, `null`, `false`, `0` or the empty string, which is all
/// JSON carries of the falsy values.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

/// The answer to a page function run as [`prepare`] or
/// [`prepare_on_locator`] built it for the operation `operation`, its errors
/// spelled in `form`.
pub(crate) fn answered(
    returns: Returned,
    spelled: (Form, &'static str),
) -> Result<Evaluated, CallError> {
    let answer = match returns {
        Returned::Walked(answer) => answer,
        Returned::NotRun(thrown) => return Err(failed(thrown, spelled)),
    };
    let walked: Walked = serde_json::from_value(answer).map_err(|error| {
        failed(
            Thrown {
                name: None,
                message: format!("the page's answer was not the walker's: {error}"),
                stack: None,
            },
            spelled,
        )
    })?;
    if let Some(Unparsed { selector, message }) = walked.unparsed {
        return Err(locator::unparsed(selector.as_deref(), &message));
    }
    if walked.missing.is_some() {
        return Ok(Evaluated { value: None });
    }
    if let Some(invalid) = walked.invalid {
        return Err(value_invalid(invalid));
    }
    if let Some(thrown) = walked.thrown {
        return Err(failed(thrown, spelled));
    }
    if walked.expression {
        return Err(argument_to_expression());
    }
    Ok(Evaluated {
        value: walked.value,
    })
}

/// An error's message from its V8 description, `<name>: <message>` then
/// its stack: the first line, past its name `name` when it starts so, or
/// none when it is the name alone.
pub(crate) fn error_message(name: Option<&str>, description: &str) -> String {
    let first = description.lines().next().unwrap_or_default();
    name.and_then(|name| first.strip_prefix(name))
        .and_then(|rest| {
            rest.strip_prefix(": ")
                .or_else(|| rest.is_empty().then_some(""))
        })
        .unwrap_or(first)
        .to_owned()
}

/// The call of the operation `operation` that passes `missing` as its
/// argument, spelled in `form`: a locator's page function takes its
/// matches first and the argument second.
fn passing(missing: &str, (form, operation): (Form, &'static str)) -> String {
    let (operation, matches) = match operation {
        name if name == LOCATOR_EVALUATE.name => (name, Some("element")),
        name if name == LOCATOR_EVALUATE_ALL.name => (name, Some("elements")),
        name if name == LOCATOR_WAIT_FOR_FUNCTION.name => (name, Some("element")),
        name if name == LOCATOR_SCROLL_COLLECT.name => (name, Some("row")),
        name if name == PAGE_WAIT_FOR_FUNCTION.name => (name, None),
        _ => (PAGE_EVALUATE.name, None),
    };
    let parameters = matches.map_or_else(
        || missing.to_owned(),
        |matches| format!("{matches}, {missing}"),
    );
    let call = naming::operation(form, operation);
    match form {
        Form::Typescript => format!("{call}(({parameters}) => …, {missing})"),
        Form::Python | Form::Rust | Form::Cli | Form::Tool | Form::Catalog => {
            format!("{call}(\"({parameters}) => …\", {missing})")
        }
    }
}

/// `page_function_failed` for what the page threw in the operation
/// `operation`; a `ReferenceError`'s fix names the argument, its call
/// spelled in `form`.
fn failed(thrown: Thrown, (form, operation): (Form, &'static str)) -> CallError {
    let fix = (thrown.name.as_deref() == Some("ReferenceError"))
        .then(|| thrown.message.strip_suffix(" is not defined"))
        .flatten()
        .map(|missing| {
            let call = passing(missing, (form, operation));
            format!(
                "A page function sees only the page and its one argument, never the program's variables: pass `{missing}` as the argument, as `{call}` does."
            )
        });
    let name = thrown.name.as_deref().unwrap_or("a value");
    CallError::new(
        &PAGE_FUNCTION_FAILED,
        format!(
            "the page function threw {name} in the page: {}",
            thrown.message
        ),
        &PageFunctionFailedDetails {
            name: thrown.name,
            message: thrown.message,
            stack: thrown.stack,
            fix,
        },
    )
}

/// `page_function_failed` for an expression given an argument, which only a
/// function takes.
fn argument_to_expression() -> CallError {
    let message = "the page function is an expression, which takes no argument: only a function, such as `(arg) => …`, is called with one";
    CallError::new(
        &PAGE_FUNCTION_FAILED,
        message,
        &PageFunctionFailedDetails {
            name: None,
            message: message.to_owned(),
            stack: None,
            fix: Some(
                "Pass a function that takes the argument, or leave the argument out.".to_owned(),
            ),
        },
    )
}

/// `page_value_invalid` for the result's first value outside JSON.
fn value_invalid(invalid: Invalid) -> CallError {
    let fix = match invalid.kind {
        PageValueKind::Node | PageValueKind::Window => {
            "Return what the program needs of it as JSON, such as an element's `textContent` or an attribute, instead of the object itself."
        }
        PageValueKind::NotANumber | PageValueKind::Infinity => {
            "Return a finite number, or `null` or a string where the value is no number."
        }
        PageValueKind::Bigint => "Return it as a string, or as a number when it fits.",
        PageValueKind::Symbol => "Return its `description`, a string.",
        PageValueKind::Function => "Call it in the page and return its result.",
        PageValueKind::Cycle => "Return a copy without the reference back to the object.",
        PageValueKind::Map => "Return `Object.fromEntries(map)` or `[...map]`.",
        PageValueKind::Set => "Return `[...set]`.",
        PageValueKind::Date => "Return `date.toISOString()` or `date.getTime()`.",
        PageValueKind::Regexp => "Return its `source`, a string.",
        PageValueKind::Error => "Return its `message`, a string, or throw it.",
        PageValueKind::Object => "Return a plain object or an array of the fields it holds.",
    };
    let kind = serde_json::to_value(invalid.kind)
        .ok()
        .and_then(|kind| kind.as_str().map(str::to_owned))
        .unwrap_or_default();
    CallError::new(
        &PAGE_VALUE_INVALID,
        format!(
            "the page function's result holds a value outside JSON at `{}`: {kind}",
            invalid.path
        ),
        &PageValueInvalidDetails {
            direction: PageValueDirection::Result,
            path: invalid.path,
            kind: invalid.kind,
            constructor: invalid.constructor,
            fix: fix.to_owned(),
        },
    )
}

/// The init script's source for `function` with `arg`: a function called
/// with its argument, or the script as it is; a script given an argument
/// is refused before anything is sent.
pub(crate) fn init_script(function: &str, arg: Option<&Value>) -> Result<String, CallError> {
    if let Some(function) = only_function(function) {
        let text = arg.map_or_else(|| "null".to_owned(), Value::to_string);
        let literal = Value::String(text).to_string();
        return Ok(format!(
            "(() => {{ const goodfetchInit = (\n{function}\n); if (typeof goodfetchInit === \"function\") {{ goodfetchInit(JSON.parse({literal})); }} }})();"
        ));
    }
    if arg.is_some() {
        return Err(argument_to_expression());
    }
    Ok(function.to_owned())
}

/// The function `source` is, when it is one function and nothing else:
/// `function …` or an arrow function, either maybe `async`, comments around
/// it and a closing `;` allowed, which the function answered leaves out. A
/// statement before or after it makes the source a script, such as a
/// declaration followed by its call.
fn only_function(source: &str) -> Option<&str> {
    let source = after_trivia(source);
    let after_async = source
        .strip_prefix("async")
        .filter(|rest| rest.starts_with(|c: char| c.is_whitespace() || c == '(' || c == '/'))
        .map_or(source, after_trivia);
    let rest = match after_async.strip_prefix("function") {
        Some(rest) => function_end(rest)?,
        None => arrow_end(after_async)?,
    };
    let after = after_trivia(rest);
    after_trivia(after.strip_prefix(';').unwrap_or(after))
        .is_empty()
        .then(|| &source[..source.len() - rest.len()])
}

/// What follows the function whose `function` keyword `rest` follows, when
/// it reads as one: an optional `*` and name, its parameters, its body.
fn function_end(rest: &str) -> Option<&str> {
    if !rest.starts_with(|c: char| c.is_whitespace() || c == '(' || c == '*' || c == '/') {
        return None;
    }
    let rest = &rest[rest.find('(')?..];
    let rest = after_trivia(&rest[closing(rest)?..]);
    if !rest.starts_with('{') {
        return None;
    }
    Some(&rest[closing(rest)?..])
}

/// What follows the arrow function `source` starts with, when it is one:
/// its parameters, `=>`, and its body, a block or an expression running to
/// the first `;` outside brackets, strings and comments.
fn arrow_end(source: &str) -> Option<&str> {
    let rest = if source.starts_with('(') {
        &source[closing(source)?..]
    } else {
        let end = source
            .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
            .unwrap_or(source.len());
        if end == 0 {
            return None;
        }
        &source[end..]
    };
    let body = after_trivia(after_trivia(rest).strip_prefix("=>")?);
    if body.starts_with('{') {
        return Some(&body[closing(body)?..]);
    }
    let mut depth = 0_usize;
    for (at, c) in code(body) {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.checked_sub(1)?,
            ';' if depth == 0 => return Some(&body[at..]),
            _ => {}
        }
    }
    Some(&body[body.trim_end().len()..])
}

/// `source` past its leading white space and comments.
fn after_trivia(source: &str) -> &str {
    let mut rest = source.trim_start();
    loop {
        if let Some(comment) = rest.strip_prefix("//") {
            rest = comment
                .find('\n')
                .map_or("", |end| &comment[end..])
                .trim_start();
        } else if let Some(comment) = rest.strip_prefix("/*") {
            rest = comment
                .find("*/")
                .map_or("", |end| &comment[end + 2..])
                .trim_start();
        } else {
            return rest;
        }
    }
}

/// The byte offset just past the bracket that closes the one `source`
/// starts with, strings, template literals and comments skipped.
fn closing(source: &str) -> Option<usize> {
    let mut depth = 0_usize;
    for (at, c) in code(source) {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(at + c.len_utf8());
                }
            }
            _ => {}
        }
    }
    None
}

/// The characters of `source` outside its strings, template literals and
/// comments, with their byte offsets. A regular expression literal is read
/// as code, so one holding an unbalanced bracket misreads the source.
fn code(source: &str) -> impl Iterator<Item = (usize, char)> + '_ {
    let mut characters = source.char_indices().peekable();
    std::iter::from_fn(move || {
        while let Some((at, c)) = characters.next() {
            let next = characters.peek().map(|(_, next)| *next);
            match (c, next) {
                ('\'' | '"' | '`', _) => {
                    let mut escaped = false;
                    for (_, inner) in characters.by_ref() {
                        if escaped {
                            escaped = false;
                        } else if inner == '\\' {
                            escaped = true;
                        } else if inner == c {
                            break;
                        }
                    }
                }
                ('/', Some('/')) => {
                    let _ = characters.by_ref().find(|(_, inner)| *inner == '\n');
                }
                ('/', Some('*')) => {
                    characters.next();
                    let mut star = false;
                    for (_, inner) in characters.by_ref() {
                        if star && inner == '/' {
                            break;
                        }
                        star = inner == '*';
                    }
                }
                _ => return Some((at, c)),
            }
        }
        None
    })
}

/// What marked a Session as departing from the no-injection identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Injection {
    /// A main-world `page.evaluate`.
    Evaluate,
    /// An init script.
    InitScript,
    /// A main-world `page.wait_for_function`.
    WaitForFunction,
    /// A main-world `locator.evaluate`.
    EvaluateLocator,
    /// A main-world `locator.evaluate_all`.
    EvaluateAll,
    /// A main-world `locator.wait_for_function`.
    LocatorWaitForFunction,
    /// A main-world `locator.scroll_collect`.
    ScrollCollect,
    /// The `js_injection` Fingerprint method's script (ADR 0035).
    FingerprintMethod,
}

impl Injection {
    /// The operation that injected, as Provenance names it, or the setting
    /// when the engine injected on its own.
    fn by(self) -> &'static str {
        match self {
            Self::Evaluate => PAGE_EVALUATE.name,
            Self::InitScript => goodfetch_protocol::page::functions::PAGE_ADD_INIT_SCRIPT.name,
            Self::WaitForFunction => PAGE_WAIT_FOR_FUNCTION.name,
            Self::EvaluateLocator => LOCATOR_EVALUATE.name,
            Self::EvaluateAll => LOCATOR_EVALUATE_ALL.name,
            Self::LocatorWaitForFunction => LOCATOR_WAIT_FOR_FUNCTION.name,
            Self::ScrollCollect => LOCATOR_SCROLL_COLLECT.name,
            Self::FingerprintMethod => {
                goodfetch_protocol::page::access_mode::STEALTH_FINGERPRINT_METHOD.name
            }
        }
    }
}

/// The kinds of injection a Session already marked in Provenance, each
/// once; it lives as long as the Session. Clones share them.
#[derive(Clone)]
pub(crate) struct Injections {
    marked: Arc<watch::Sender<HashSet<Injection>>>,
}

impl Default for Injections {
    fn default() -> Self {
        Self {
            marked: Arc::new(watch::Sender::new(HashSet::new())),
        }
    }
}

impl Injections {
    /// Records in `trace`, its Run's, that the page `page_id` of the
    /// Session `session`, whose marks these are, made a main-world
    /// injection by `injection`, the first time its Session does.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may lose the entry.
    pub(crate) async fn mark(
        &self,
        trace: &RunTrace,
        session: &SessionId,
        page_id: &PageId,
        injection: Injection,
    ) {
        let first = self
            .marked
            .send_if_modified(|marked| marked.insert(injection));
        if first {
            trace::provenance(
                trace,
                json!({
                    "action": MAIN_WORLD_INJECTION,
                    "page_id": page_id,
                    "session_id": session,
                    "by": injection.by(),
                }),
            )
            .await;
        }
    }
}

#[cfg(test)]
mod tests;
