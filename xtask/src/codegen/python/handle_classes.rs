//! The handles of Collie's Python client package (ADR 0099): one async
//! class a namespace, `Async<Name>`, with its members in the form their
//! kind gives them, the values it builds without a call and its
//! sub-objects, and its sync twin `<Name>`, which repeats it under the same
//! member names without `await`.
//!
//! Size: emits the paired async and sync handle classes for every Collie
//! protocol namespace from one catalog traversal.
//!
//! - A round trip, a query and a waiter are `async def` methods, plain in
//!   the twin. A required parameter is positional in the catalog's order,
//!   but a boolean, which is keyword-only like every optional one. An
//!   optional one defaults to the `not_given` sentinel and is sent only when
//!   passed, so `None` sends null where its type admits it: no timeout,
//!   where leaving it out takes the setting's default (ADR 0080).
//! - A `new_<value>` member returns the handle it opens, and a handle the
//!   program closes is an async context manager, a context manager in the
//!   twin.
//! - A value built without a call is a sync method, or a property when it
//!   takes nothing; a sub-object is a property.
//! - A read is a property, or a sync method when it is a yes or no (`is_`)
//!   or a conversion (`as_`), the same in both classes: it answers from the
//!   answer that opened the handle, which the handle is built with, and
//!   sends nothing.
//! - A result typed by the fields its call declares (ADR 0147) is the
//!   result's model: Python's type system has no mapped types.
//! - A round trip, a query or a waiter whose result has one property
//!   answers that property's value in place of the result, `None` for an
//!   optional one that is absent, as TypeScript's and Rust's do (issue
//!   2883). One whose answer is a `PageResponse` answers the hand-written
//!   `AsyncResponse`, `Response` in the twin, built with the page's host,
//!   which reads its body (issue 3394): `goto` answers a `Response` or
//!   `None`.
//!
//! - A parameter whose model wraps one wire value, a string, number or
//!   boolean of a type of its own or a choice of strings, takes that value,
//!   a choice as its `Literal` strings, and the member wraps it.
//! - A `new_<value>` member's `settings` takes the scope's settings type,
//!   which `settings_on_wire` sends, durations in whole milliseconds
//!   (`settings`, ADR 0083).
//! - A parameter that takes a setting's value, such as `run.new_session`'s
//!   `source`, which is `session.source` for one Session, takes the
//!   settings module's `TypedDict`s, as `settings` does, which the member
//!   validates into the model.
//! - A call's own `timeout` takes a `timedelta`, never a number of
//!   milliseconds, which `timeout_of` sends in whole milliseconds, rounded
//!   up, refusing one of zero or less before it is sent; the docstring
//!   gives the default of the setting it sets for the call alone, as a
//!   `timedelta` (ADR 0080).
//!
//! - A handle's listener is its `on`, overloaded once per type its
//!   listener gets so each event's listener is typed (`listeners`, ADR
//!   0081). A Session's gets the pages it opened as page handles.
//! - A member with deprecated forms, a deprecated keyword or a deprecated
//!   value of a choice, has an `@overload` free of them, then one for each,
//!   marked with PEP 702's `@deprecated`, which takes that keyword or that
//!   value alone, so pyright and mypy report a call that uses it and no
//!   other (ADR 0099), and last one that takes every form, as the
//!   implementation does, so a call whose value only its type gives still
//!   resolves.
//!
//! Each parameter's annotation is read from its schema; one the generator
//! cannot spell fails `xtask codegen` with the operation named, and the
//! repository's type checkers check each against the model's own, which
//! the handle constructs the params with.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use anyhow::{Context as _, Result, bail};
use serde_json::{Map, Value};

use super::super::handles::{
    Builder, DEPRECATION, Form, Handle, HandleId, Member, Overload, ParamInput, Parameters, Read,
    has_page_waiters,
};
use super::super::layer::{Layer, Stability};
use super::super::naming::{pascal, snake};
use super::super::open_values::OpenValues;
use super::super::settings_tree::{SETTINGS, scope_settings};
use super::settings::{
    DEPRECATED_SETTINGS, SETTINGS_ON_WIRE, SETTINGS_ON_WIRE_MODULE, WARN_DEPRECATED_SETTINGS,
};
use super::{CALLER_MODULE, deprecated_decorator, docstring, header, markers_import, warnings};

mod answered;
mod holders;
mod listeners;
pub(in crate::codegen) use listeners::listener_declaration;
mod setting_values;

use answered::{Returned, answered, returned};
use setting_values::setting_value;

/// The hand-written module of Collie's client package that declares what a
/// generated handle reaches its engine through.
const HANDLE_MODULE: &str = "goodfetch_collie_client.handle";
/// The module of the hand-written base each handle class extends: the raw
/// call on its value (ADR 0099).
const RAW_CALL_MODULE: &str = "goodfetch_collie_client.raw_call";
/// The hand-written module of the `Response` a member answering a page's
/// response returns, which reads its body through the page (ADR 0085).
const RESPONSE_MODULE: &str = "goodfetch_collie_client.response";
const RUN_COPIES_MODULE: &str = "goodfetch_collie_client.run_copies";
const SECRETS_MODULE: &str = "goodfetch_collie_client.secrets";
const LOCATOR_MODULE: &str = "goodfetch_collie_client.locator";
const WAITERS_MODULE: &str = "goodfetch_collie_client.waiters";

/// The markers module's function a listener warns of its event's markers
/// with, read from the events module's registries.
const WARN_ENTRY: &str = "warn_entry";

/// A call's own optional parameter that bounds it (ADR 0080).
const TIMEOUT: &str = "timeout";

/// The hand-written function of [`HANDLE_MODULE`] that sends a call's own
/// `timeout`, refusing one no deadline can be before it is sent (ADR 0080).
const TIMEOUT_OF: &str = "timeout_of";

/// One of the two forms of each handle: the async class or its sync twin.
#[derive(Clone, Copy)]
struct Mode {
    /// The prefix of each class name, `Async` or nothing.
    prefix: &'static str,
    /// The host type the class takes.
    host: &'static str,
    /// The hand-written class each handle extends, which gives its raw call.
    base: &'static str,
    /// `async ` or nothing, before `def`.
    asynchronous: &'static str,
    /// `await ` or nothing, before a call.
    awaits: &'static str,
    /// The methods that make a handle the program closes a context
    /// manager, and the block that holds it.
    enter: &'static str,
    exit: &'static str,
    block: &'static str,
}

const ASYNC: Mode = Mode {
    prefix: "Async",
    host: "AsyncHandleHost",
    base: "AsyncHandle",
    asynchronous: "async ",
    awaits: "await ",
    enter: "__aenter__",
    exit: "__aexit__",
    block: "an `async with` block",
};

const SYNC: Mode = Mode {
    prefix: "",
    host: "HandleHost",
    base: "Handle",
    asynchronous: "",
    awaits: "",
    enter: "__enter__",
    exit: "__exit__",
    block: "a `with` block",
};

/// What the module imports besides its fixed lines.
#[derive(Default)]
struct Imports {
    /// Standard-library modules imported by `import <name>` (e.g. `re` for
    /// `re.Pattern[str]` in `PauseUntil` inputs).
    stdlib: BTreeSet<&'static str>,
    /// The names it imports from `collections.abc`.
    collections_abc: BTreeSet<&'static str>,
    /// The names it imports from `datetime` (`datetime`, `timedelta`).
    datetime: BTreeSet<&'static str>,
    /// The names it imports from `typing`, besides `Self`.
    typing: BTreeSet<&'static str>,
    /// Sibling generated modules referenced (`"models"`, `"open_values"`).
    generated: BTreeSet<&'static str>,
    deprecated: bool,
    /// Whether it names pydantic's `BaseModel`, as a listener's map of
    /// payloads does.
    base_model: bool,
    /// The functions of the markers module its members call: a listener's
    /// `warn_entry` reads the events' markers besides.
    markers: BTreeSet<&'static str>,
    /// The names it imports from the handle module besides the hosts: the
    /// `not_given` sentinel when a member takes an optional parameter, and
    /// [`TIMEOUT_OF`] when a member takes its own `timeout`, a `timedelta`.
    handle: BTreeSet<&'static str>,
    /// The settings types its members take, from the generated settings
    /// module, with [`SETTINGS_ON_WIRE`] when there is one.
    settings: BTreeSet<&'static str>,
    /// The settings module's classes a parameter taking a setting's value
    /// names, such as `run.new_session`'s `source`.
    setting_values: BTreeSet<String>,
    /// The classes of [`RESPONSE_MODULE`] it imports: both, when a member
    /// answers a page's response, which it wraps in the hand-written
    /// `Response`.
    response: BTreeSet<&'static str>,
    run_copies: BTreeSet<&'static str>,
    secrets: BTreeSet<&'static str>,
    locator_bases: BTreeSet<&'static str>,
    waiters: BTreeSet<&'static str>,
}

impl Imports {
    /// The model `name` as the module spells it: through its module, as
    /// TypeScript's handles reach `types`, so a model named as a handle,
    /// such as `Locator`, never shadows the handle's class.
    fn model(&mut self, name: &str) -> String {
        self.generated.insert("models");
        format!("models.{name}")
    }

    /// The definition `name` as the module spells it: through `open_values`
    /// when `name` is an open enumeration (`open_values.py`, ADR 0079), or
    /// through `models` otherwise.
    fn definition(&mut self, definitions: &Map<String, Value>, name: &str) -> String {
        if definitions.get(name).and_then(OpenValues::of).is_some() {
            self.generated.insert("open_values");
            format!("open_values.{name}")
        } else {
            self.model(name)
        }
    }
}

/// A parameter whose model wraps one wire value: a string, number or
/// boolean of a type of its own, or one of a choice of strings. The member
/// takes the wire value, as TypeScript's does, a choice as its `Literal`
/// strings (ADR 0099: enum values are data), and wraps it in the model.
struct Wrapped {
    /// The annotation of the wire value.
    annotation: String,
    /// The model that wraps it.
    model: String,
    /// Whether the parameter also admits null, which is passed unwrapped.
    nullable: bool,
}

/// The Python type of a JSON Schema primitive `type`, or `None` for
/// another.
fn primitive(kind: &str) -> Option<&'static str> {
    match kind {
        "string" => Some("str"),
        "integer" => Some("int"),
        "number" => Some("float"),
        "boolean" => Some("bool"),
        _ => None,
    }
}

/// `schema`'s wrapped value, when it is a reference, alone or beside
/// `null`, to a definition that wraps one wire value: of a choice, the
/// values `takes` keeps.
fn wrapped(
    schema: &Value,
    layer: &Layer,
    imports: &mut Imports,
    takes: impl Fn(&str) -> bool,
) -> Option<Wrapped> {
    let (reference, nullable) = match schema["anyOf"].as_array() {
        Some(variants) => {
            let mut values = variants.iter().filter(|variant| variant["type"] != "null");
            let only = values.next()?;
            let only = values.next().is_none().then_some(only)?;
            (only, variants.len() > 1)
        }
        None => (schema, false),
    };
    let model = reference["$ref"].as_str()?.strip_prefix("#/$defs/")?;
    if super::durations::client_type(model).is_some()
        || super::points_in_time::client_type(model).is_some()
    {
        return None;
    }
    let definition = layer.definitions.get(model)?;
    if definition.get("properties").is_some() {
        return None;
    }
    let choices = definition["oneOf"]
        .as_array()
        .map(|variants| {
            variants
                .iter()
                .map(|variant| variant["const"].as_str())
                .collect::<Option<Vec<_>>>()
        })
        .or_else(|| {
            definition["enum"]
                .as_array()
                .map(|values| values.iter().map(Value::as_str).collect())
        });
    let annotation = match choices {
        Some(Some(choices)) if !choices.is_empty() => {
            imports.typing.insert("Literal");
            let choices: Vec<String> = choices
                .iter()
                .filter(|choice| takes(choice))
                .map(|choice| format!("{choice:?}"))
                .collect();
            format!("Literal[{}]", choices.join(", "))
        }
        Some(_) => return None,
        None => primitive(definition["type"].as_str()?)?.to_owned(),
    };
    Some(Wrapped {
        annotation,
        model: imports.model(model),
        nullable,
    })
}

/// The keywords that describe a value without restricting it: the JSON
/// Schema annotations, and the bundle's `arrived_in`, the version that
/// added it, and `deprecation`, the deprecation it marks (ADR 0099).
const ANNOTATIONS: [&str; 9] = [
    "$comment",
    "arrived_in",
    "default",
    "deprecated",
    DEPRECATION,
    "description",
    "examples",
    "title",
    "x-goodfetch-personal",
];

/// A parameter's annotation, read from its schema, or `None` for a schema
/// it cannot spell.
fn annotation(
    schema: &Value,
    definitions: &Map<String, Value>,
    imports: &mut Imports,
) -> Option<String> {
    let object = schema.as_object()?;
    // A schema that only describes its value, such as a JSON argument's,
    // admits any JSON.
    if object
        .keys()
        .all(|keyword| ANNOTATIONS.contains(&keyword.as_str()))
    {
        imports.typing.insert("Any");
        return Some("Any".to_owned());
    }
    if let Some(name) = schema["$ref"].as_str() {
        let name = name.strip_prefix("#/$defs/")?;
        if super::durations::client_type(name).is_some() {
            imports.datetime.insert("timedelta");
            return Some("timedelta".to_owned());
        }
        if super::points_in_time::client_type(name).is_some() {
            imports.datetime.insert("datetime");
            return Some("datetime".to_owned());
        }
        return Some(imports.definition(definitions, name));
    }
    if let Some(variants) = schema["anyOf"].as_array() {
        return union(
            variants
                .iter()
                .map(|variant| annotation(variant, definitions, imports)),
        );
    }
    match &schema["type"] {
        Value::Array(types) => union(types.iter().map(|kind| {
            let mut single = schema.clone();
            single["type"] = kind.clone();
            annotation(&single, definitions, imports)
        })),
        Value::String(kind) => {
            if schema.get("enum").is_some() || schema.get("const").is_some() {
                return None;
            }
            if let Some(spelled) = primitive(kind) {
                return Some(spelled.to_owned());
            }
            match kind.as_str() {
                "null" => Some("None".to_owned()),
                "array" => match schema.get("items") {
                    None => {
                        imports.typing.insert("Any");
                        Some("list[Any]".to_owned())
                    }
                    Some(items) => Some(format!(
                        "list[{}]",
                        annotation(items, definitions, imports)?
                    )),
                },
                "object" if schema.get("properties").is_none() => {
                    match schema.get("additionalProperties") {
                        None | Some(Value::Bool(true)) => {
                            imports.typing.insert("Any");
                            Some("dict[str, Any]".to_owned())
                        }
                        Some(values @ Value::Object(_)) => Some(format!(
                            "dict[str, {}]",
                            annotation(values, definitions, imports)?
                        )),
                        Some(_) => None,
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// The union of `variants`, `None` last, each once.
fn union(variants: impl Iterator<Item = Option<String>>) -> Option<String> {
    let mut spelled = Vec::new();
    for variant in variants {
        let variant = variant?;
        if !spelled.contains(&variant) {
            spelled.push(variant);
        }
    }
    if let Some(null) = spelled.iter().position(|variant| variant == "None") {
        let null = spelled.remove(null);
        spelled.push(null);
    }
    (!spelled.is_empty()).then(|| spelled.join(" | "))
}

/// A method's parameter list after `self`, and the lines that build its
/// params as `model`: the handle's ID first, then the positional ones, then
/// the keyword-only ones. An optional parameter defaults to `not_given` and
/// is set on the model, which then sends it, only when passed: `None` is a
/// value, null on the wire, where its type admits it (ADR 0080).
struct Signature {
    declared: String,
    /// The constructor call, with every parameter but the optional ones.
    construct: String,
    /// Pairs of `(param, secret_field)` set on the model when `param` is a `SecretPlaceholder`.
    secrets: Vec<(String, String)>,
    /// The optional ones, each set on the built model when passed.
    optional: Vec<Optional>,
}

/// An optional parameter, set on the built model when passed.
struct Optional {
    name: String,
    /// The expression that passes it.
    passed: String,
    /// The statement run first when it is passed: `settings`' warning of
    /// each deprecated setting it sets (ADR 0099).
    first: Option<String>,
}

/// The optional parameters a member types from the catalog rather than the
/// bundle: `timeout` after its timeout setting (ADR 0080), and `settings`
/// as the type of the scope it opens (ADR 0083).
#[derive(Clone, Copy, Default)]
struct CatalogTyped<'a> {
    timeout_setting: Option<&'a str>,
    settings_type: Option<&'static str>,
}

/// The annotation of the parameter `name` of `owner`'s params `schema`,
/// and the expression that passes it to the model.
fn spell_parameter(
    layer: &Layer,
    owner: &str,
    schema: &Value,
    overload: Overload<'_>,
    name: &str,
    imports: &mut Imports,
) -> Result<(String, String)> {
    if snake(name) != name {
        bail!(
            "operation `{owner}`: its parameter `{name}` is not a Python name, which a handle's member takes it by (ADR 0099)"
        );
    }
    let property = &schema["properties"][name];
    if let Some(Wrapped {
        annotation,
        model,
        nullable,
    }) = wrapped(property, layer, imports, |value| {
        overload.takes(name, value)
    }) {
        // A deprecated value's overload takes that value alone.
        let nullable = nullable && !overload.chosen_value_of(name);
        return Ok(if nullable {
            (
                format!("{annotation} | None"),
                format!("None if {name} is None else {model}({name})"),
            )
        } else {
            (annotation, format!("{model}({name})"))
        });
    }
    if let Some(value) = setting_value(property, layer, imports)? {
        return Ok(value.spell(name, imports));
    }
    let Some(spelled) = annotation(property, &layer.definitions, imports) else {
        bail!(
            "operation `{owner}`: the Python handles cannot spell the type of its parameter `{name}`: give it a type of its own in the bundle (ADR 0099)"
        );
    };
    Ok((spelled, name.to_owned()))
}

fn is_nullable(schema: &Value) -> bool {
    schema["anyOf"]
        .as_array()
        .is_some_and(|variants| variants.iter().any(|variant| variant["type"] == "null"))
        || schema["type"]
            .as_array()
            .is_some_and(|types| types.iter().any(|kind| kind == "null"))
}

fn spell_param_input(
    schema: &Value,
    name: &str,
    kind: ParamInput,
    imports: &mut Imports,
) -> (String, String) {
    let (ty, converter) = match kind {
        ParamInput::UrlMatcher => ("URLMatcherInput", "url_matcher_on_wire"),
        ParamInput::Count => ("CountInput", "count_on_wire"),
    };
    imports.waiters.extend([ty, converter]);
    if is_nullable(&schema["properties"][name]) {
        (
            format!("{ty} | None"),
            format!("None if {name} is None else {converter}({name})"),
        )
    } else {
        (ty.to_owned(), format!("{converter}({name})"))
    }
}

struct SpelledOptional {
    spelled: String,
    passed: String,
    first: Option<String>,
}

fn spell_optional_parameter(
    typed: CatalogTyped<'_>,
    mode: Mode,
    name: &str,
    pause_until: bool,
    imports: &mut Imports,
    spell: impl FnOnce(&mut Imports) -> Result<(String, String)>,
) -> Result<SpelledOptional> {
    let mut first = None;
    let (spelled, passed) = match (
        typed.timeout_setting.filter(|_| name == TIMEOUT),
        typed.settings_type.filter(|_| name == SETTINGS),
        pause_until,
    ) {
        (Some(setting), _, _) => {
            imports.handle.insert(TIMEOUT_OF);
            (
                "timedelta | None".to_owned(),
                format!("{TIMEOUT_OF}({name}, {setting:?})"),
            )
        }
        (None, Some(settings), _) => {
            imports.settings.insert(settings);
            imports.markers.insert(WARN_DEPRECATED_SETTINGS);
            first = Some(format!(
                "{WARN_DEPRECATED_SETTINGS}({name}, {DEPRECATED_SETTINGS})"
            ));
            (settings.to_owned(), format!("{SETTINGS_ON_WIRE}({name})"))
        }
        (None, None, true) => {
            imports.stdlib.insert("re");
            imports.locator_bases.insert("pause_until_on_wire");
            let locator_class = format!("{}Locator", mode.prefix);
            let url_matcher = imports.model("UrlMatcher");
            let pause_until = imports.model("PauseUntil");
            (
                format!(
                    "{locator_class} | {url_matcher} | {pause_until} | str | re.Pattern[str] | None"
                ),
                format!("pause_until_on_wire({name})"),
            )
        }
        (None, None, false) => spell(imports)?,
    };
    Ok(SpelledOptional {
        spelled,
        passed,
        first,
    })
}

fn push_optional_declaration(
    declared: &mut Vec<String>,
    name: &str,
    spelled: &str,
    overload: Overload<'_>,
    imports: &mut Imports,
) {
    // A deprecated form's overload is chosen by passing it.
    if overload.chosen_by(name) {
        declared.push(format!("{name}: {spelled}"));
    } else {
        imports.handle.extend(["NotGiven", "not_given"]);
        declared.push(format!("{name}: {spelled} | NotGiven = not_given"));
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "each is one input of the one signature, which a struct would only rename"
)]
fn signature(
    layer: &Layer,
    owner: &str,
    model: &str,
    parameters: &Parameters,
    typed: CatalogTyped<'_>,
    id: &HandleId,
    mode: Mode,
    secret_params: &BTreeMap<String, String>,
    handle_params: &BTreeMap<String, &'static str>,
    param_inputs: &BTreeMap<String, ParamInput>,
    promoted_optional: Option<&str>,
    pause_until_params: &BTreeSet<String>,
    overload: Overload<'_>,
    imports: &mut Imports,
) -> Result<Signature> {
    let schema = layer
        .definitions
        .get(model)
        .with_context(|| format!("operation `{owner}`: the bundle has no type `{model}`"))?;
    let spell = |name: &str, imports: &mut Imports| {
        if let Some(&kind) = param_inputs.get(name) {
            return Ok(spell_param_input(schema, name, kind, imports));
        }
        spell_parameter(layer, owner, schema, overload, name, imports)
    };
    let mut declared = Vec::new();
    let mut entries = vec![format!("{}=self._host.id", id.param)];
    let mut secrets = Vec::new();
    for name in &parameters.positional {
        if let Some(secret_field) = secret_params.get(name) {
            imports.secrets.insert("SecretPlaceholder");
            declared.push(format!("{name}: str | SecretPlaceholder"));
            entries.push(format!(
                "{name}=\"\" if isinstance({name}, SecretPlaceholder) else {name}"
            ));
            secrets.push((name.clone(), secret_field.clone()));
        } else if let Some(&namespace) = handle_params.get(name) {
            let class = format!("{}{}", mode.prefix, pascal(namespace));
            declared.push(format!("{name}: {class}"));
            entries.push(format!("{name}={name}._host.id"));
        } else {
            let (spelled, passed) = spell(name, imports)?;
            declared.push(format!("{name}: {spelled}"));
            entries.push(format!("{name}={passed}"));
        }
    }
    let mut optional = Vec::new();
    if let Some(promoted) = promoted_optional
        && !overload.leaves_out(promoted)
    {
        let (spelled, passed) = spell(promoted, imports)?;
        push_optional_declaration(&mut declared, promoted, &spelled, overload, imports);
        optional.push(Optional {
            name: promoted.to_owned(),
            passed,
            first: None,
        });
    }
    let has_keyword_only = !parameters.named.is_empty()
        || parameters
            .optional
            .iter()
            .any(|name| promoted_optional != Some(name.as_str()) && !overload.leaves_out(name));
    if has_keyword_only {
        declared.push("*".to_owned());
    }
    for name in &parameters.named {
        let (spelled, passed) = spell(name, imports)?;
        declared.push(format!("{name}: {spelled}"));
        entries.push(format!("{name}={passed}"));
    }
    for name in &parameters.optional {
        if promoted_optional == Some(name.as_str()) || overload.leaves_out(name) {
            continue;
        }
        let item = spell_optional_parameter(
            typed,
            mode,
            name,
            pause_until_params.contains(name),
            imports,
            |imports| spell(name, imports),
        )?;
        push_optional_declaration(&mut declared, name, &item.spelled, overload, imports);
        optional.push(Optional {
            name: name.clone(),
            passed: item.passed,
            first: item.first,
        });
    }
    let model = imports.model(model);
    Ok(Signature {
        declared: declared.iter().fold(String::new(), |mut text, parameter| {
            let _ = write!(text, ", {parameter}");
            text
        }),
        construct: format!("{model}({})", entries.join(", ")),
        secrets,
        optional,
    })
}

/// The body lines that build `signature`'s params as `local`, and the
/// expression that names them: the constructor call itself when no
/// optional parameter follows.
fn build(signature: &Signature, local: &str, text: &mut String) -> String {
    if signature.optional.is_empty() && signature.secrets.is_empty() {
        return signature.construct.clone();
    }
    let local = if signature.optional.iter().any(|opt| opt.name == local)
        || signature.secrets.iter().any(|(param, _)| param == local)
    {
        format!("_{local}")
    } else {
        local.to_owned()
    };
    let _ = writeln!(text, "        {local} = {}", signature.construct);
    for (param, secret_field) in &signature.secrets {
        let _ = writeln!(text, "        if isinstance({param}, SecretPlaceholder):");
        let _ = writeln!(text, "            {local}.{secret_field} = {param}.name");
    }
    for Optional {
        name,
        passed,
        first,
    } in &signature.optional
    {
        let _ = writeln!(text, "        if not isinstance({name}, NotGiven):");
        if let Some(first) = first {
            let _ = writeln!(text, "            {first}");
        }
        let _ = writeln!(text, "            {local}.{name} = {passed}");
    }
    local
}

/// The description of `member`'s docstring: its operation's, then the
/// default its own `timeout` takes and each of its deprecated forms.
fn description(layer: &Layer, member: &Member<'_>) -> Result<String> {
    let operation = member.operation;
    let description = match &member.timeout_setting {
        Some(setting) => format!(
            "{}\n\n{}",
            operation.description,
            timeout_default(layer, &operation.name, setting)?
        ),
        None => operation.description.clone(),
    };
    Ok(member
        .deprecated_forms
        .iter()
        .fold(description, |mut text, form| {
            let used = match &form.value {
                Some(value) => format!("`{}={value:?}`", form.param),
                None => format!("`{}`", form.param),
            };
            let _ = write!(
                text,
                "\n\nDeprecated: {used}. {}",
                form.deprecation.message()
            );
            text
        }))
}

/// One member, a method of the class that holds `self._host`.
/// The `Response` class `member` answers, when it answers a page's
/// response, and what it returns: that class, or `None` beside it for an
/// optional one, in place of `returns`.
fn responded(
    member: &Member<'_>,
    prefix: &str,
    returns: String,
    imports: &mut Imports,
) -> (Option<String>, String) {
    let Some(wrapped) = member.wrapped else {
        return (None, returns);
    };
    let class = match wrapped {
        super::super::handles::Wrapped::Response => {
            imports.response.extend(["AsyncResponse", "Response"]);
            format!("{prefix}Response")
        }
        super::super::handles::Wrapped::Exchange => {
            imports.response.extend(["AsyncExchange", "Exchange"]);
            format!("{prefix}Exchange")
        }
        super::super::handles::Wrapped::Checkpoint => {
            imports.run_copies.extend(["AsyncCheckpoint", "Checkpoint"]);
            format!("{prefix}Checkpoint")
        }
        super::super::handles::Wrapped::RunTrace => {
            imports.run_copies.extend(["AsyncRunTrace", "RunTrace"]);
            format!("{prefix}RunTrace")
        }
    };
    let returns = match &member.unwrapped {
        Some(unwrapped) if !unwrapped.required => format!("{class} | None"),
        _ => class.clone(),
    };
    (Some(class), returns)
}

fn member(
    layer: &Layer,
    member: &Member<'_>,
    id: &HandleId,
    mode: Mode,
    imports: &mut Imports,
) -> Result<super::super::Method> {
    let operation = member.operation;
    let (params, result) = (&operation.params.0, &operation.result.0);
    let typed = CatalogTyped {
        timeout_setting: member.timeout_setting.as_deref(),
        settings_type: scope_settings(member)?,
    };
    let signature_of = |overload, imports: &mut Imports| {
        signature(
            layer,
            &operation.name,
            params,
            &member.parameters,
            typed,
            id,
            mode,
            &member.secret_params,
            &member.handle_params,
            &member.param_inputs,
            member.promoted_optional.as_deref(),
            &member.pause_until_params,
            overload,
            imports,
        )
    };
    let signature = signature_of(Overload::Every, imports)?;
    let answered = answered(layer, member, imports)?;
    let result = imports.model(result);
    let returns = match &member.form {
        Form::RoundTrip | Form::Query | Form::Waiter => answered
            .as_ref()
            .map_or_else(|| result.clone(), |(returns, _)| returns.clone()),
        Form::Opens(opened) => format!("{}{}", mode.prefix, pascal(opened)),
        Form::Closes => "None".to_owned(),
    };
    let (response, returns) = responded(member, mode.prefix, returns, imports);
    let mut text = String::new();
    if let Some(deprecated) = &operation.deprecated {
        imports.deprecated = true;
        text.push_str(&deprecated_decorator(deprecated));
    }
    let header = |form: &Signature| {
        format!(
            "{}def {}(self{}) -> {returns}",
            mode.asynchronous, member.name, form.declared
        )
    };
    let implementation = header(&signature);
    let public = if member.deprecated_forms.is_empty() {
        None
    } else {
        imports.typing.insert("overload");
        imports.deprecated = true;
        let current = signature_of(Overload::Current(&member.deprecated_forms), imports)?;
        let _ = writeln!(text, "    @overload\n    {}: ...\n", header(&current));
        for form in &member.deprecated_forms {
            let deprecated = signature_of(Overload::Deprecated(form), imports)?;
            let _ = writeln!(
                text,
                "    @overload\n{}    {}: ...\n",
                deprecated_decorator(&form.deprecation),
                header(&deprecated),
            );
        }
        let _ = writeln!(text, "    @overload\n    {implementation}: ...\n");
        Some(text.trim().replace("\n    ", "\n"))
    };
    let _ = writeln!(text, "    {implementation}:");
    text.push_str(&docstring(
        "        ",
        &description(layer, member)?,
        operation.stability,
        operation.deprecated.as_ref(),
    ));
    text.push_str(&warnings(
        &operation.name,
        operation.stability,
        operation.deprecated.as_ref(),
        &mut imports.markers,
    ));
    let sent = build(&signature, "params", &mut text);
    let property = answered.map(|(_, property)| property);
    text.push_str(&returned(
        member,
        Returned {
            result: &result,
            returns: &returns,
            property: property.as_deref(),
            response: response.as_deref(),
        },
        mode.awaits,
        &sent,
    ));
    Ok(super::super::Method {
        declaration: public.unwrap_or(implementation),
        source: text,
    })
}

pub(in crate::codegen) fn member_declaration(
    layer: &Layer,
    held: &Member<'_>,
    id: &HandleId,
) -> Result<String> {
    Ok(member(layer, held, id, ASYNC, &mut Imports::default())?.declaration)
}

/// The sentence that gives the default of `setting`, the Duration setting
/// a call's own `timeout` sets for the call alone, as a `timedelta`, in
/// the largest unit that keeps it whole, or as none.
fn timeout_default(layer: &Layer, owner: &str, setting: &str) -> Result<String> {
    let default = match layer
        .setting_default(setting)
        .map(|default| (default, default.as_u64()))
    {
        Some((Value::Null, _)) => "none".to_owned(),
        Some((_, Some(millis))) => {
            let (unit, size) = [
                ("days", 86_400_000),
                ("hours", 3_600_000),
                ("minutes", 60_000),
                ("seconds", 1_000),
            ]
            .into_iter()
            .find(|(_, size)| millis > 0 && millis % size == 0)
            .unwrap_or(("milliseconds", 1));
            format!("`timedelta({unit}={})`", millis / size)
        }
        _ => bail!(
            "operation `{owner}`: its `timeout` sets `{setting}`, which the catalog gives no default of whole milliseconds or null"
        ),
    };
    Ok(format!(
        "Left out, `timeout` takes the Run's `{setting}`, by default {default}."
    ))
}

/// A value `handle` builds without a call: a sync method, or a property
/// when it takes nothing.
fn builder(
    layer: &Layer,
    builder: &Builder,
    id: &HandleId,
    mode: Mode,
    imports: &mut Imports,
) -> Result<String> {
    let built = format!("{}{}", mode.prefix, pascal(&builder.builds));
    let empty_secrets = BTreeMap::new();
    let empty_handles = BTreeMap::new();
    let empty_param_inputs = BTreeMap::new();
    let empty_pause_until = BTreeSet::new();
    let signature = signature(
        layer,
        &builder.builds,
        &builder.type_name,
        &builder.parameters,
        CatalogTyped::default(),
        id,
        mode,
        &empty_secrets,
        &empty_handles,
        &empty_param_inputs,
        None,
        &empty_pause_until,
        Overload::Every,
        imports,
    )?;
    let mut text = String::new();
    if signature.declared.is_empty() {
        text.push_str("    @property\n");
    }
    let _ = writeln!(
        text,
        "    def {}(self{}) -> {built}:",
        snake(&builder.builds),
        signature.declared
    );
    text.push_str(&docstring(
        "        ",
        &format!(
            "{}\n\nBuilt without a call (ADR 0099).",
            builder.description
        ),
        Stability::Stable,
        None,
    ));
    let value = build(&signature, "value", &mut text);
    let _ = writeln!(text, "        return {built}(self._host.child({value}))");
    Ok(text)
}

pub(in crate::codegen) fn read_declaration(layer: &Layer, held: &Read<'_>) -> Result<String> {
    Ok(read(layer, held, &mut Imports::default())?.declaration)
}

/// One read, the same in both modes since it sends nothing: a property, or
/// a method for a yes or no (`is_`) or a conversion (`as_`), which
/// answers the value of the answer that opened its handle (issue 2798).
fn read(layer: &Layer, read: &Read<'_>, imports: &mut Imports) -> Result<super::super::Method> {
    let operation = read.operation;
    let property = layer
        .definitions
        .get(&operation.result.0)
        .map(|result| &result["properties"][&read.property])
        .with_context(|| format!("operation `{}` has no result type", operation.name))?;
    let Some(returns) = annotation(property, &layer.definitions, imports) else {
        bail!(
            "operation `{}`: no Python annotation for its result's `{}`",
            operation.name,
            read.property
        );
    };
    let decorator = if read.name.starts_with("is_") || read.name.starts_with("as_") {
        ""
    } else {
        "    @property\n"
    };
    let mut text = decorator.to_owned();
    if let Some(deprecated) = &operation.deprecated {
        imports.deprecated = true;
        text.push_str(&deprecated_decorator(deprecated));
    }
    let signature = format!("def {}(self) -> {returns}", read.name);
    let _ = writeln!(text, "    {signature}:");
    text.push_str(&docstring(
        "        ",
        &operation.description,
        operation.stability,
        operation.deprecated.as_ref(),
    ));
    text.push_str(&warnings(
        &operation.name,
        operation.stability,
        operation.deprecated.as_ref(),
        &mut imports.markers,
    ));
    let _ = writeln!(text, "        return self._opened.{}", read.property);
    Ok(super::super::Method {
        declaration: format!("{}{signature}", decorator.trim_start()),
        source: text,
    })
}

fn explain_signature(mode: Mode, result: &str) -> String {
    format!(
        "{}def explain_settings(self, keys: Iterable[str] | None = None) -> {result}",
        mode.asynchronous
    )
}

pub(in crate::codegen) fn explain_declaration(result: &str) -> String {
    explain_signature(ASYNC, result)
}

pub(in crate::codegen) fn explain_handle_declaration(
    operation: &super::super::layer::Operation,
    id: &HandleId,
) -> String {
    explain_member(operation, id, ASYNC, &mut Imports::default()).declaration
}

fn explain_member(
    operation: &super::super::layer::Operation,
    id: &HandleId,
    mode: Mode,
    imports: &mut Imports,
) -> super::super::Method {
    imports.collections_abc.insert("Iterable");
    let params = imports.model(&operation.params.0);
    let result = imports.model(&operation.result.0);
    let mut text = String::new();
    if let Some(deprecated) = &operation.deprecated {
        imports.deprecated = true;
        text.push_str(&deprecated_decorator(deprecated));
    }
    let declaration = explain_signature(mode, &result);
    let _ = writeln!(text, "    {declaration}:");
    text.push_str(&docstring(
        "        ",
        &operation.description,
        operation.stability,
        operation.deprecated.as_ref(),
    ));
    text.push_str(&warnings(
        &operation.name,
        operation.stability,
        operation.deprecated.as_ref(),
        &mut imports.markers,
    ));
    let _ = writeln!(
        text,
        "        params = {params}({}=self._host.id.root)",
        id.param
    );
    text.push_str("        if keys is not None:\n            params.keys = list(keys)\n");
    let _ = writeln!(
        text,
        "        return result_of({result}, {}self._host.call({:?}, params))",
        mode.awaits, operation.name
    );
    super::super::Method {
        declaration,
        source: text,
    }
}

/// One handle's classes in `mode`: its sub-objects', then its own.
fn classes(
    layer: &Layer,
    handle: &Handle<'_>,
    composed_locators: bool,
    page_waiters: bool,
    mode: Mode,
    imports: &mut Imports,
) -> Result<String> {
    let class = format!("{}{}", mode.prefix, pascal(handle.namespace));
    let host = format!("{}[{}]", mode.host, imports.model(&handle.id.type_name));
    let constructor = format!(
        "\n    def __init__(self, host: {host}) -> None:\n        \"\"\"Takes what it reaches its engine through; a program never constructs one.\"\"\"\n        self._host = host\n"
    );
    let mut text = String::new();
    text.push_str(&listeners::declarations(layer, handle, mode, imports)?);
    text.push_str(&sub_object_classes(
        layer,
        handle,
        &class,
        &constructor,
        mode,
        imports,
    )?);
    let base = if composed_locators {
        locator_base(handle.namespace, page_waiters, mode, imports)
    } else {
        mode.base
    };
    let own_constructor = holders::constructor(handle, &host, mode, imports);
    let _ = write!(
        text,
        "\n\nclass {class}({base}):\n    \"\"\"A `{}` a program holds: the members the catalog gives it (ADR 0099).\"\"\"\n{own_constructor}\n        super().__init__(host, {:?}, {:?})\n",
        handle.namespace, handle.namespace, handle.id.param
    );
    for sub_object in &handle.sub_objects {
        let _ = writeln!(
            text,
            "        self._{} = {class}{}(host)",
            sub_object.name,
            pascal(sub_object.name)
        );
    }
    for sub_object in &handle.sub_objects {
        let name = sub_object.name;
        let _ = write!(
            text,
            "\n    @property\n    def {name}(self) -> {class}{}:\n{}        return self._{name}\n",
            pascal(name),
            docstring(
                "        ",
                &format!("Its `{name}`."),
                sub_object.stability(),
                None,
            ),
        );
    }
    text.push_str(&holders::members(handle, mode, imports));
    for held in &handle.members {
        text.push('\n');
        text.push_str(&member(layer, held, &handle.id, mode, imports)?.source);
    }
    if let Some(explain) = handle.explains {
        text.push('\n');
        text.push_str(&explain_member(explain, &handle.id, mode, imports).source);
    }
    for held in handle.reads() {
        text.push('\n');
        text.push_str(&read(layer, held, imports)?.source);
    }
    if handle.listener.is_some() || handle.published_listener.is_some() {
        text.push('\n');
        text.push_str(&listeners::member(layer, handle, mode, imports)?);
    }
    for built in &handle.builders {
        text.push('\n');
        text.push_str(&builder(layer, built, &handle.id, mode, imports)?);
    }
    if composed_locators {
        text.push_str(&locator_hooks(handle.namespace, mode));
    }
    if page_waiters && handle.namespace == "page" {
        text.push_str(&page_waiter_hooks(handle, mode, imports));
    }
    if handle.closes() {
        let Mode {
            asynchronous,
            awaits,
            enter,
            exit,
            block,
            ..
        } = mode;
        let _ = write!(
            text,
            "\n    {asynchronous}def {enter}(self) -> Self:\n        \"\"\"Holds it for {block}, which closes it.\"\"\"\n        return self\n\n    {asynchronous}def {exit}(self, *_: object) -> None:\n        \"\"\"Closes it.\"\"\"\n        {awaits}self.close()\n"
        );
    }
    Ok(text)
}

fn sub_object_classes(
    layer: &Layer,
    handle: &Handle<'_>,
    class: &str,
    constructor: &str,
    mode: Mode,
    imports: &mut Imports,
) -> Result<String> {
    let mut text = String::new();
    for sub_object in &handle.sub_objects {
        let _ = write!(
            text,
            "\n\nclass {class}{}:\n{}{constructor}",
            pascal(sub_object.name),
            docstring(
                "    ",
                &format!(
                    "The `{}` of a `{}` (ADR 0099).",
                    sub_object.name, handle.namespace
                ),
                sub_object.stability(),
                None,
            ),
        );
        for held in &sub_object.members {
            text.push('\n');
            text.push_str(&member(layer, held, &handle.id, mode, imports)?.source);
        }
    }
    Ok(text)
}

/// The base class for a handle, importing the locator or page-waiter mixin for `page` and `locator`.
fn locator_base(
    namespace: &str,
    page_waiters: bool,
    mode: Mode,
    imports: &mut Imports,
) -> &'static str {
    match namespace {
        "page" if page_waiters => {
            let base = if mode.prefix == ASYNC.prefix {
                "AsyncPageWaiters"
            } else {
                "PageWaiters"
            };
            imports.waiters.insert(base);
            base
        }
        "page" => {
            let base = if mode.prefix == ASYNC.prefix {
                "AsyncPageLocators"
            } else {
                "PageLocators"
            };
            imports.locator_bases.insert(base);
            base
        }
        "locator" => {
            let base = if mode.prefix == ASYNC.prefix {
                "AsyncLocatorMethods"
            } else {
                "LocatorMethods"
            };
            imports.locator_bases.insert(base);
            base
        }
        _ => mode.base,
    }
}

/// Private hooks linking generated `page` handles to `AsyncPageWaiters` / `PageWaiters`.
fn page_waiter_hooks(handle: &Handle<'_>, mode: Mode, imports: &mut Imports) -> String {
    let is_async = mode.prefix == ASYNC.prefix;
    let opens_type = if is_async { "AsyncOpens" } else { "Opens" };
    let has_opens = handle
        .listener
        .as_ref()
        .is_some_and(super::super::handles::Listener::opens);
    imports.base_model = true;
    imports.typing.insert("Any");
    imports.handle.insert(opens_type);
    let opens_expr = if has_opens {
        let prefix = if is_async { "ASYNC_" } else { "" };
        format!("_{prefix}PAGE_EVENTS_OPENS.get(event)")
    } else {
        "None".to_owned()
    };
    format!(
        "\n    def _page_host(self) -> {}[models.PageId]:\n        return self._host\n\n    def _resolve_page_event(self, event: str) -> tuple[str, type[BaseModel], {opens_type}[Any, Any] | None]:\n        listened, payload_name = _PAGE_EVENTS[event]\n        payload: type[BaseModel] = getattr(models, payload_name)\n        return listened, payload, {opens_expr}\n",
        mode.host
    )
}

/// Private hooks linking generated `page` and `locator` handles to their hand-written mixins.
fn locator_hooks(namespace: &str, mode: Mode) -> String {
    let mut text = String::new();
    if namespace == "page" {
        let locator_class = format!("{}Locator", mode.prefix);
        let _ = write!(
            text,
            "\n    def _page_id(self) -> models.PageId:\n        return self._host.id\n\n    def _make_locator(self, value: models.Locator) -> {locator_class}:\n        return {locator_class}(self._host.child(value))\n"
        );
    } else if namespace == "locator" {
        let locator_class = format!("{}Locator", mode.prefix);
        let Mode {
            asynchronous,
            awaits,
            ..
        } = mode;
        let _ = write!(
            text,
            "\n    def _locator_id(self) -> models.Locator:\n        return self._host.id\n\n    def _make_locator(self, value: models.Locator) -> {locator_class}:\n        return {locator_class}(self._host.child(value))\n\n    {asynchronous}def _count_matches(self) -> int:\n        return {awaits}self.count()\n"
        );
    }
    text
}

/// The handles module: each handle's async classes, then their sync twins.
pub(super) fn handles_module(layer: &Layer, handles: &[Handle<'_>]) -> Result<String> {
    let composed_locators = super::super::handles::has_composed_locators(layer, handles);
    let page_waiters = has_page_waiters(layer, handles);
    let mut imports = Imports::default();
    let mut body = String::new();
    for mode in [ASYNC, SYNC] {
        for handle in handles {
            body.push_str(&classes(
                layer,
                handle,
                composed_locators,
                page_waiters,
                mode,
                &mut imports,
            )?);
        }
    }
    let mut text = header(&format!(
        "The handles a program holds of {}'s values (ADR 0099), each an async class and its sync twin.",
        layer.product.name()
    ));
    text.push('\n');
    for module in &imports.stdlib {
        let _ = writeln!(text, "import {module}");
    }
    if !imports.collections_abc.is_empty() {
        let names: Vec<&str> = imports.collections_abc.iter().copied().collect();
        let _ = writeln!(text, "from collections.abc import {}", names.join(", "));
    }
    if imports.handle.contains(TIMEOUT_OF) {
        imports.datetime.insert("timedelta");
    }
    if !imports.datetime.is_empty() {
        let names: Vec<&str> = imports.datetime.iter().copied().collect();
        let _ = writeln!(text, "from datetime import {}", names.join(", "));
    }
    imports.typing.insert("Self");
    let uses_models = imports.generated.contains("models");
    if uses_models {
        imports.typing.insert("Any");
    }
    if !imports.generated.is_empty() {
        imports.typing.insert("TYPE_CHECKING");
    }
    let typing: Vec<&str> = imports.typing.iter().copied().collect();
    let _ = writeln!(text, "from typing import {}", typing.join(", "));
    if imports.deprecated || imports.base_model {
        text.push('\n');
    }
    if imports.base_model {
        text.push_str("from pydantic import BaseModel\n");
    }
    if imports.deprecated {
        text.push_str("from typing_extensions import deprecated\n");
    }
    push_client_imports(&mut text, &imports);
    let events = imports.markers.contains(WARN_ENTRY);
    if !imports.generated.is_empty() || events || !imports.settings.is_empty() {
        text.push('\n');
    }
    if events {
        text.push_str("from .events import DEPRECATED_EVENTS, EXPERIMENTAL_EVENTS\n");
    }
    if !(imports.settings.is_empty() && imports.setting_values.is_empty()) {
        let deprecated = (!imports.settings.is_empty()).then_some(DEPRECATED_SETTINGS);
        let types: BTreeSet<&str> = imports
            .settings
            .iter()
            .copied()
            .chain(imports.setting_values.iter().map(String::as_str))
            .collect();
        let names: Vec<&str> = deprecated.into_iter().chain(types).collect();
        let _ = writeln!(text, "from .settings import {}", names.join(", "));
    }
    if !imports.generated.is_empty() {
        push_generated_imports(&mut text, &imports.generated);
    }
    text.push_str(&body);
    Ok(text)
}

fn push_client_imports(text: &mut String, imports: &Imports) {
    let handle = imports
        .handle
        .iter()
        .fold(String::new(), |names, name| names + ", " + name);
    let _ = writeln!(
        text,
        "\nfrom {CALLER_MODULE} import result_of\nfrom {HANDLE_MODULE} import AsyncHandleHost, HandleHost{handle}"
    );
    text.push_str(&markers_import(&imports.markers));
    let _ = writeln!(text, "from {RAW_CALL_MODULE} import AsyncHandle, Handle");
    if !imports.response.is_empty() {
        let classes = imports.response.iter().copied().collect::<Vec<_>>();
        let _ = writeln!(text, "from {RESPONSE_MODULE} import {}", classes.join(", "));
    }
    if !imports.run_copies.is_empty() {
        let classes = imports.run_copies.iter().copied().collect::<Vec<_>>();
        let _ = writeln!(
            text,
            "from {RUN_COPIES_MODULE} import {}",
            classes.join(", ")
        );
    }
    if !imports.secrets.is_empty() {
        let classes = imports.secrets.iter().copied().collect::<Vec<_>>();
        let _ = writeln!(text, "from {SECRETS_MODULE} import {}", classes.join(", "));
    }
    if !imports.locator_bases.is_empty() {
        let bases = imports.locator_bases.iter().copied().collect::<Vec<_>>();
        let _ = writeln!(text, "from {LOCATOR_MODULE} import {}", bases.join(", "));
    }
    if !imports.waiters.is_empty() {
        let items = imports.waiters.iter().copied().collect::<Vec<_>>();
        let _ = writeln!(text, "from {WAITERS_MODULE} import {}", items.join(", "));
    }
    if !imports.settings.is_empty() {
        let _ = writeln!(
            text,
            "from {SETTINGS_ON_WIRE_MODULE} import {SETTINGS_ON_WIRE}"
        );
    }
}

fn push_generated_imports(text: &mut String, modules: &BTreeSet<&'static str>) {
    let joined = modules.iter().copied().collect::<Vec<_>>().join(", ");
    let _ = writeln!(text, "\nif TYPE_CHECKING:\n    from . import {joined}");
    if modules.contains("models") {
        text.push_str(
            "else:\n    class _LazyModels:\n        \"\"\"Defers importing `.models` until an attribute is accessed at runtime.\"\"\"\n\n        def __getattr__(self, name: str) -> Any:\n            from importlib import import_module\n\n            loaded = import_module(\".models\", __package__)\n            globals()[\"models\"] = loaded\n            return getattr(loaded, name)\n\n    models = _LazyModels()\n",
        );
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, json};

    use super::{Imports, annotation};

    /// A schema annotated only with `"x-goodfetch-personal": true` still maps
    /// to Python `Any` rather than failing annotation lookup (ADR 0016, ticket 673).
    ///
    /// Covers: story:4-78
    #[test]
    fn annotation_accepts_personal_data_keyword() {
        let mut imports = Imports::default();
        let schema = json!({ "description": "personal field", "x-goodfetch-personal": true });
        assert_eq!(
            annotation(&schema, &Map::new(), &mut imports).as_deref(),
            Some("Any")
        );
    }

    /// An open enumeration `$ref` in a handle parameter (such as
    /// `list[TimelineKind]`) spells `open_values.<Name>` instead of
    /// `models.<Name>` so pyright's `reportPrivateImportUsage` stays clean
    /// (ADR 0079, ticket 1026).
    #[test]
    fn annotation_routes_open_values_to_open_values_module() {
        let mut imports = Imports::default();
        let mut definitions = Map::new();
        definitions.insert(
            "TimelineKind".to_owned(),
            json!({
                "open": true,
                "oneOf": [{ "const": "action", "description": "An action." }]
            }),
        );
        let schema = json!({
            "type": "array",
            "items": { "$ref": "#/$defs/TimelineKind" }
        });
        assert_eq!(
            annotation(&schema, &definitions, &mut imports).as_deref(),
            Some("list[open_values.TimelineKind]")
        );
        assert!(imports.generated.contains("open_values"));
        assert!(!imports.generated.contains("models"));
    }
}
