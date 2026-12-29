//! The Python layer of one SDK package (ADRs 0038 and 0095): pydantic v2
//! models from `datamodel-code-generator`, and, written here, each operation
//! as an async method and a sync one, the event registry, one exception class
//! per Error code (the seven group classes in Collie's client package, on the
//! base its hand-written `goodfetch_error` module declares), the base class
//! of the handlers of each Plugin kind, with the
//! catalog's descriptions as Google-style docstrings and its Experimental and
//! deprecated markers, and the constants a Connection opens with: the
//! protocol and Product versions `hello` names, the engine's command and
//! the variable naming its executable, Collie's handles in their ADR 0099
//! forms (`handle_classes`) and the types of its scopes' `settings`
//! (`settings`, ADR 0083), and Foxhound's those of a crawl and a Label.
//! Foxhound's layer imports what Collie's client package defines.
//!
//! Size: one concern, emitting the generated Python modules (`operations`,
//! `events`, `errors`, `plugins`, `connection`, `shared_types`) from one
//! `Layer` alongside the shared docstring and import helpers.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use anyhow::Result;
use serde_json::Value;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::cli::ATTACHED_ENGINE;
use goodfetch_protocol::formats::USER_CONFIGURATION;
use goodfetch_protocol::foxhound::crawl::ATTEMPT_ENDED;
use goodfetch_protocol::settings::{
    CHANNELS, COLLIE_ENGINE_PATH_VARIABLE, DEPLOYMENT_PREFIX, DEPLOYMENT_VARIABLES,
    FOXHOUND_ENGINE_PATH_VARIABLE, PROJECT_CONFIGURATION_FILE,
};

use super::handles;
use super::layer::{Deprecation, ErrorCode, Layer, PluginKindShape, RetryAfter, Stability};
use super::naming::{pascal, snake};
use super::open_values::{self, OpenValues};
use super::{EXPERIMENTAL, Generated, TypesFile};

/// Collie's generated layer, as Foxhound's layer imports it.
const CLIENT_PACKAGE: &str = "goodfetch_collie_client.generated";

/// The hand-written module of Collie's client package that declares what
/// sends a call and reads its result, which every layer's methods take.
const CALLER_MODULE: &str = "goodfetch_collie_client.caller";

/// The hand-written module of Collie's client package whose functions give
/// ADR 0030's run-time warning of a deprecated or Experimental member.
const MARKERS_MODULE: &str = "goodfetch_collie_client.markers";

/// The generated module of a layer's open enumerations (ADR 0079).
const OPEN_VALUES: &str = "open_values";

/// The generated package of `product`'s layer.
fn own_package(product: Product) -> &'static str {
    match product {
        Product::Collie => CLIENT_PACKAGE,
        Product::Foxhound => "goodfetch_foxhound.generated",
    }
}

/// The module of a layer's open enumerations (ADR 0079): each its known
/// values or any other string, which its models refer to, since
/// `datamodel-code-generator` writes a closed `StrEnum` for one.
fn open_values_module(layer: &Layer, open: &[(String, OpenValues)]) -> String {
    let mut text = header(&format!(
        "{}'s open enumerations: each its known values or a value a newer engine adds (ADR 0079).",
        layer.product.name()
    ));
    text.push_str("\nfrom typing import Literal, TypeAlias\n");
    for (name, values) in open {
        let _ = writeln!(
            text,
            "\n{name}: TypeAlias = Literal[{}] | str",
            values.literals().join(", ")
        );
        let stability = if layer.is_experimental_type(name) {
            Stability::Experimental
        } else {
            Stability::Stable
        };
        let mut doc_text = values.documentation();
        if stability == Stability::Experimental {
            let _ = write!(doc_text, "\n\n{EXPERIMENTAL}");
        }
        let _ = writeln!(text, "\"\"\"{}\n\"\"\"", escape(&doc_text));
    }
    text
}

/// Closed string-literal type aliases derived from the catalog's closed
/// enumerations (ADR 0085): currently `AriaRoleName` from `AriaRole` so
/// `get_by_role("button")` type-checks without hand-copying the role list.
fn closed_values_module(layer: &Layer) -> Option<String> {
    let definition = layer.definitions.get("AriaRole")?;
    let variants = definition["oneOf"].as_array()?;
    let literals: Vec<String> = variants
        .iter()
        .filter_map(|variant| variant["const"].as_str())
        .map(|value| format!("{value:?}"))
        .collect();
    if literals.is_empty() {
        return None;
    }
    let mut description = definition["description"]
        .as_str()
        .unwrap_or("WAI-ARIA 1.2 role accepted by `get_by_role` (ADR 0085).")
        .to_owned();
    if layer.is_experimental_type("AriaRole") {
        let _ = write!(description, "\n\n{EXPERIMENTAL}");
    }
    let mut text = header(&format!(
        "{}'s closed enumerations as string literal type aliases (ADR 0085).",
        layer.product.name()
    ));
    text.push_str("\nfrom typing import Literal, TypeAlias\n");
    let _ = writeln!(
        text,
        "\nAriaRoleName: TypeAlias = Literal[{}]",
        literals.join(", ")
    );
    let _ = writeln!(text, "\"\"\"{}\n\"\"\"", escape(&description));
    Some(text)
}

/// The hand-written module of Collie's client package that declares the
/// base of every exception class, which every layer's classes extend.
const GOODFETCH_ERROR_MODULE: &str = "goodfetch_collie_client.goodfetch_error";

/// The hand-written base of every open tagged union's `unknown` member
/// (ADR 0079), which `caller.py` builds a member it does not know as.
const UNKNOWN_MEMBER_BASE: &str = "goodfetch_collie_client.unknown_member.UnknownMember";

/// The hand-written base, outside `Exception`, of the one code's class that
/// a program's `except Exception:` must let through (ADR 0093).
const BASE_ERROR: &str = "BaseGoodfetchError";

/// What the docstring of `attempt_ended`'s class adds to the catalog's
/// description, which every language shares.
const ATTEMPT_ENDED_BASE: &str = "In Python it derives from `BaseException`, not `GoodfetchError`, as `asyncio.CancelledError` sits outside `Exception`, so a handler's `except Exception:` lets it through to what runs the attempt; it still carries its code and group (ADR 0093).";

/// Whether Python declares `code`'s class outside `Exception`, on
/// `BaseGoodfetchError` rather than its group's: only `attempt_ended`,
/// which ends a crawl handler's attempt (ADR 0093).
fn outside_exception(code: &ErrorCode) -> bool {
    code.name == ATTEMPT_ENDED.name
}

/// How `xtask codegen` runs `datamodel-code-generator`.
pub(super) const DATAMODEL_CODEGEN_OPTIONS: [&str; 19] = [
    "--input-file-type",
    "jsonschema",
    "--output-model-type",
    "pydantic_v2.BaseModel",
    "--target-python-version",
    "3.11",
    "--disable-timestamp",
    "--use-standard-collections",
    "--use-union-operator",
    "--use-schema-description",
    "--use-field-description",
    "--use-annotated",
    "--field-constraints",
    // An enum-typed field's default is the enum's member, which a type
    // checker accepts and which dumps as its value, never the bare string.
    "--deserialize-default-values",
    "enum",
    // Google docstrings with the summary on the first line (STYLE.md), in
    // the repository's ruff format.
    "--use-single-line-docstring",
    "--formatters",
    "ruff-format",
    "ruff-check",
];

mod durations;
mod enum_members;
mod handle_classes;
pub(super) use handle_classes::{
    explain_declaration, explain_handle_declaration, listener_declaration, member_declaration,
    open_listener_declaration, read_declaration,
};
mod mcp_tools;
pub(super) mod model_defaults;
mod points_in_time;
mod settings;

/// The layer's settings module, and the plain-data fields that declare each
/// deprecated setting there, `Class.field`, by key: the release notes' list
/// names them (ADR 0099).
pub(super) fn deprecated_fields(layer: &Layer) -> (String, BTreeMap<String, Vec<String>>) {
    let fields = match layer.product {
        Product::Collie => settings::collie_deprecated_fields(&layer.settings),
        Product::Foxhound => settings::foxhound_deprecated_fields(&layer.settings),
    };
    (format!("{}.settings", own_package(layer.product)), fields)
}

pub(super) fn generate(layer: &Layer) -> Result<Generated> {
    // Collie's client package holds the handles (ADR 0117), as in
    // TypeScript; what Foxhound's operations add to them joins with its own
    // package's ticket.
    let handles = match layer.product {
        Product::Collie => handles::handles(layer)?,
        Product::Foxhound => Vec::new(),
    };
    let (mut input, _) = layer.generator_input(&format!("{}Types", layer.product.name()), |name| {
        let client_type =
            points_in_time::client_type(name).or_else(|| durations::client_type(name));
        let path = client_type.map_or_else(
            || {
                let module = if layer.definition(name).and_then(OpenValues::of).is_some() {
                    OPEN_VALUES
                } else {
                    "models"
                };
                format!("{CLIENT_PACKAGE}.{module}.{name}")
            },
            str::to_owned,
        );
        ("customTypePath", path)
    });
    points_in_time::use_client_type(&mut input)?;
    durations::use_client_type(&mut input);
    use_json_value_type(&mut input);
    open_values::unknown_members(&mut input, Some(UNKNOWN_MEMBER_BASE))?;
    let open = open_values::python_input(
        &mut input,
        &format!("{}.{OPEN_VALUES}", own_package(layer.product)),
    );
    enum_members::with_free_member_names(&mut input);
    // The root holds no value: an empty model with a docstring, never
    // `RootModel[Any]`.
    input["type"] = Value::from("object");
    input["additionalProperties"] = Value::Bool(false);
    allow_unknown_fields(&mut input);
    subclass_kind_values(&mut input);
    mark_experimental_definitions(&mut input, &layer.experimental_types);
    let mut files = vec![
        ("connection.py", connection(layer)),
        ("operations.py", operations(layer)),
        ("events.py", events(layer)),
        ("errors.py", errors(layer)),
        ("plugins.py", plugins(layer)),
    ];
    if !layer.shared_types.is_empty() {
        files.push(("shared_types.py", shared_types(layer)));
    }
    if !open.is_empty() {
        files.push(("open_values.py", open_values_module(layer, &open)));
    }
    if let Some(closed) = closed_values_module(layer) {
        files.push(("closed_values.py", closed));
    }
    if !handles.is_empty() {
        files.push((
            "handles.py",
            handle_classes::handles_module(layer, &handles)?,
        ));
    }
    let settings_module = match layer.product {
        Product::Collie => settings::settings_module(&layer.settings)?,
        Product::Foxhound => settings::foxhound_settings_module(&layer.settings)?,
    };
    files.push(("settings.py", settings_module));
    files.push((
        "mcp_tools.py",
        match layer.product {
            Product::Collie => mcp_tools::collie_file()?,
            Product::Foxhound => mcp_tools::foxhound_file()?,
        },
    ));
    let mut submodules: BTreeSet<&str> = files
        .iter()
        .filter_map(|(name, _)| name.strip_suffix(".py"))
        .collect();
    submodules.insert("models");
    files.insert(0, ("__init__.py", init(layer, &submodules)));
    Ok(Generated {
        files,
        types: TypesFile {
            output: "models.py",
            input,
            prefix: String::new(),
            header: docstring_header(&format!(
                "The types of {}'s entries of the catalog (ADR 0038).",
                layer.product.name()
            )),
        },
    })
}

/// Types each schema object marked `"json_value": true` as the client
/// package's `JSONValue` (`pydantic.JsonValue`, ADR 0085).
fn use_json_value_type(value: &mut Value) {
    const JSON_VALUE_TYPE: &str = "goodfetch_collie_client.json_values.JSONValue";
    match value {
        Value::Object(object) => {
            if object.get(handles::JSON_VALUE) == Some(&Value::Bool(true)) {
                object.insert(
                    "customTypePath".to_owned(),
                    Value::String(JSON_VALUE_TYPE.to_owned()),
                );
            }
            object.values_mut().for_each(use_json_value_type);
        }
        Value::Array(items) => items.iter_mut().for_each(use_json_value_type),
        _ => {}
    }
}

/// States JSON Schema's own default, that an object without
/// `additionalProperties` allows unknown fields, on every such object, so
/// `datamodel-code-generator` writes `extra='allow'` for it: the types the
/// engine sends keep what the SDK does not know in `model_extra`, while
/// those a program sends say `false` and forbid it (ADR 0082).
fn allow_unknown_fields(schema: &mut Value) {
    match schema {
        Value::Object(object) => {
            if object.get("type").and_then(Value::as_str) == Some("object")
                && !object.contains_key("additionalProperties")
            {
                object.insert("additionalProperties".to_owned(), Value::Bool(true));
            }
            for child in object.values_mut() {
                allow_unknown_fields(child);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(allow_unknown_fields),
        _ => {}
    }
}

/// A kind of Run's value of an entry every Run answers (ADR 0102), with
/// Collie's type of that entry: every Run's parts with the kind's own.
const KIND_VALUES: [(&str, &str); 2] = [
    ("CrawlRunProgress", "RunProgress"),
    ("CrawlRunReport", "RunReport"),
];

/// Makes each of [`KIND_VALUES`] the layer defines a subclass of Collie's
/// type, so a crawl's Run answers it where every Run answers Collie's, as
/// the narrower type of the same member.
fn subclass_kind_values(input: &mut Value) {
    for (kind, every) in KIND_VALUES {
        if let Some(definition) = input.pointer_mut(&format!("/$defs/{kind}")) {
            definition["customBasePath"] = Value::from(format!("{CLIENT_PACKAGE}.models.{every}"));
        }
    }
}

/// Appends [`EXPERIMENTAL`] to every `$defs` entry in `experimental` and to
/// every inline sub-schema inside it that `datamodel-code-generator` emits as
/// its own class (variant objects in `oneOf`/`anyOf`/`allOf` and inline
/// objects or enumerations), without crossing `$ref` or `customTypePath`
/// references to other definitions (ADRs 0030 and 0099).
fn mark_experimental_definitions(input: &mut Value, experimental: &BTreeSet<String>) {
    let Some(definitions) = input.get_mut("$defs").and_then(Value::as_object_mut) else {
        return;
    };
    for name in experimental {
        if let Some(schema) = definitions.get_mut(name) {
            mark_experimental_schema(schema, true);
        }
    }
}

fn mark_experimental_schema(schema: &mut Value, is_class: bool) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    let has_inline_def = object.contains_key("properties")
        || object.contains_key("enum")
        || object.contains_key("oneOf")
        || object.contains_key("anyOf");
    if !has_inline_def && (object.contains_key("$ref") || object.contains_key("customTypePath")) {
        return;
    }
    let emits_class = is_class || has_inline_def;
    if emits_class {
        let description = object
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim_end();
        if !description.lines().any(|line| line.trim() == EXPERIMENTAL) {
            let marked = if description.is_empty() {
                EXPERIMENTAL.to_owned()
            } else {
                format!("{description}\n\n{EXPERIMENTAL}")
            };
            object.insert("description".to_owned(), Value::String(marked));
        }
    }
    for combiner in ["oneOf", "anyOf", "allOf"] {
        if let Some(branches) = object.get_mut(combiner).and_then(Value::as_array_mut) {
            for branch in branches {
                let branch_is_class = combiner != "allOf"
                    && branch.as_object().is_some_and(|branch_obj| {
                        !branch_obj.contains_key("const")
                            && branch_obj.get("type").and_then(Value::as_str) != Some("null")
                    });
                mark_experimental_schema(branch, branch_is_class);
            }
        }
    }
    if let Some(properties) = object.get_mut("properties").and_then(Value::as_object_mut) {
        for property in properties.values_mut() {
            mark_experimental_schema(property, false);
        }
    }
    if let Some(items) = object.get_mut("items") {
        mark_experimental_schema(items, false);
    }
    if let Some(additional @ Value::Object(_)) = object.get_mut("additionalProperties") {
        mark_experimental_schema(additional, false);
    }
}

/// A module docstring.
fn docstring_header(summary: &str) -> String {
    format!(
        "\"\"\"{summary}\n\nGenerated by `xtask codegen` from the catalog; never edit by hand.\n\"\"\""
    )
}

/// A module docstring and the imports every module opens with.
fn header(summary: &str) -> String {
    format!(
        "{}\n\nfrom __future__ import annotations\n",
        docstring_header(summary)
    )
}

/// The import lines of the models `names`, indented by `indent`: the layer's
/// own from `.models`, Collie's from the client package.
fn model_imports_indented(layer: &Layer, names: &BTreeSet<String>, indent: &str) -> String {
    let (collie, own): (Vec<&String>, Vec<&String>) =
        names.iter().partition(|name| layer.is_collie_type(name));
    let mut text = String::new();
    if !collie.is_empty() {
        let _ = writeln!(
            text,
            "{indent}from {CLIENT_PACKAGE}.models import {}",
            join(&collie)
        );
    }
    if !own.is_empty() {
        let _ = writeln!(text, "{indent}from .models import {}", join(&own));
    }
    text
}

/// The lazy runtime import line for one model `name`, indented by `indent`.
fn single_model_import(layer: &Layer, name: &str, indent: &str) -> String {
    if layer.is_collie_type(name) {
        format!("{indent}from {CLIENT_PACKAGE}.models import {name}\n")
    } else {
        format!("{indent}from .models import {name}\n")
    }
}

/// The Python module path that defines `name` for `layer`.
fn model_module(layer: &Layer, name: &str) -> String {
    if layer.is_collie_type(name) {
        format!("{CLIENT_PACKAGE}.models")
    } else {
        format!("{}.models", own_package(layer.product))
    }
}

fn join(names: &[&String]) -> String {
    names
        .iter()
        .map(|name| name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace("\"\"\"", "\\\"\\\"\\\"")
}

/// A docstring, indented by `indent`.
fn docstring(
    indent: &str,
    description: &str,
    stability: Stability,
    deprecated: Option<&Deprecation>,
) -> String {
    let mut paragraphs = vec![escape(description)];
    if stability == Stability::Experimental {
        paragraphs.push(EXPERIMENTAL.to_owned());
    }
    if let Some(deprecated) = deprecated {
        paragraphs.push(format!("Deprecated. {}", escape(&deprecated.message())));
    }
    if let [one] = paragraphs.as_slice()
        && !one.contains('\n')
    {
        return format!("{indent}\"\"\"{one}\"\"\"\n");
    }
    // The summary opens the docstring; every other line of the
    // description follows, indented, then each marker's paragraph.
    let mut description = paragraphs[0].lines();
    let mut text = format!("{indent}\"\"\"{}\n", description.next().unwrap_or_default());
    // A blank line takes no indent, which would be trailing whitespace.
    let line = |text: &mut String, line: &str| {
        let indent = if line.is_empty() { "" } else { indent };
        let _ = writeln!(text, "{indent}{line}");
    };
    for each in description {
        line(&mut text, each);
    }
    for paragraph in &paragraphs[1..] {
        let _ = writeln!(text);
        for each in paragraph.lines() {
            line(&mut text, each);
        }
    }
    let _ = writeln!(text, "{indent}\"\"\"");
    text
}

/// PEP 702's marker of a deprecated member: with no category, so it warns
/// nothing at run time and the member's [`warnings`] warn once per process.
fn deprecated_decorator(deprecated: &Deprecation) -> String {
    format!(
        "    @deprecated({:?}, category=None)\n",
        deprecated.message()
    )
}

/// The lines a member of the entry `name` opens its body with: ADR 0030's
/// run-time warning of each marker it carries, once per process. Each name
/// it calls joins `imported`, which [`markers_import`] imports.
fn warnings(
    name: &str,
    stability: Stability,
    deprecated: Option<&Deprecation>,
    imported: &mut BTreeSet<&'static str>,
) -> String {
    let mut text = String::new();
    if stability == Stability::Experimental {
        imported.insert("warn_experimental");
        let _ = writeln!(text, "        warn_experimental({name:?})");
    }
    if let Some(deprecated) = deprecated {
        imported.insert("warn_deprecated");
        let _ = writeln!(
            text,
            "        warn_deprecated({name:?}, {:?})",
            deprecated.message()
        );
    }
    text
}

/// The import of the [`warnings`] a module calls, or nothing.
fn markers_import(imported: &BTreeSet<&'static str>) -> String {
    if imported.is_empty() {
        return String::new();
    }
    let names: Vec<&str> = imported.iter().copied().collect();
    format!("from {MARKERS_MODULE} import {}\n", names.join(", "))
}

/// Each type both Products share that the layer adds values to (ADR 0095),
/// as its values' `Literal` open to any other string, which the package
/// keeps as received (ADR 0079); Foxhound's adds its values to Collie's.
fn shared_types(layer: &Layer) -> String {
    let mut text = docstring_header(&format!(
        "The values {} adds to the types both Products share (ADR 0095).",
        layer.product.name()
    ));
    text.push_str(
        "\n\nfrom __future__ import annotations\n\nfrom typing import Literal, TypeAlias\n",
    );
    let extended: Vec<String> = layer
        .shared_types
        .iter()
        .filter(|shared| shared.extends_collie)
        .map(|shared| {
            let name = pascal(&shared.name);
            format!("{name} as Collie{name}")
        })
        .collect();
    if !extended.is_empty() {
        let _ = writeln!(
            text,
            "\nfrom {CLIENT_PACKAGE}.shared_types import {}",
            extended.join(", ")
        );
    }
    for shared in &layer.shared_types {
        let name = pascal(&shared.name);
        let literals: Vec<String> = shared
            .values
            .iter()
            .map(|(value, _)| format!("{value:?}"))
            .collect();
        let literal = format!("Literal[{}]", literals.join(", "));
        if shared.extends_collie {
            let _ = writeln!(text, "\n{name}: TypeAlias = Collie{name} | {literal}");
        } else {
            let _ = writeln!(text, "\n{name}: TypeAlias = {literal} | str");
        }
        let mut description = if shared.extends_collie {
            format!(
                "A `{}`, a type both Products share (ADR 0095).\n\nCollie's values and {}'s own below; a value this package does not know is\nkept as received (ADR 0079).\n",
                shared.name,
                layer.product.name()
            )
        } else {
            format!(
                "A `{}`, a type both Products share (ADR 0095).\n\n{}'s values below; a value this package does not know is kept as\nreceived (ADR 0079).\n",
                shared.name,
                layer.product.name()
            )
        };
        for (value, value_description) in &shared.values {
            let _ = write!(description, "\n- `{value}`: {value_description}");
        }
        let _ = writeln!(text, "\"\"\"{}\n\"\"\"", escape(&description));
    }
    text
}

fn init(layer: &Layer, submodules: &BTreeSet<&str>) -> String {
    let mut text = header(&format!(
        "The layer generated from {}'s entries of the catalog (ADR 0095).",
        layer.product.name()
    ));
    text.push_str("\nfrom typing import TYPE_CHECKING, Final\n");
    if !submodules.is_empty() {
        text.push_str("\nif TYPE_CHECKING:\n    from . import (\n");
        for name in submodules {
            let _ = writeln!(text, "        {name} as {name},");
        }
        text.push_str("    )\n");
    }
    text.push_str("\n_SUBMODULES: Final[frozenset[str]] = frozenset({\n");
    for name in submodules {
        let _ = writeln!(text, "    {name:?},");
    }
    text.push_str("})\n\n\nif not TYPE_CHECKING:\n\n    def __getattr__(name: str) -> object:\n        \"\"\"Lazily loads a generated submodule on attribute access.\"\"\"\n        if name in _SUBMODULES:\n            import importlib\n\n            module = importlib.import_module(f\"{__name__}.{name}\")\n            globals()[name] = module\n            return module\n        message = f\"module {__name__!r} has no attribute {name!r}\"\n        raise AttributeError(message)\n");
    text
}

/// What a package's runtime opens a Connection with. Collie's client
/// package holds what both Products' Connections share: the protocol version
/// its `hello` names (ADRs 0024 and 0066), the Product version the package
/// carries (ADRs 0090 and 0095) and the hidden command that serves one
/// Connection. Each Product's layer holds how its own engine is found: its
/// executable and its engine-path variable (ADR 0090).
fn connection(layer: &Layer) -> String {
    let (shared, name, constant, variable) = match layer.product {
        Product::Collie => (
            format!(
                "\nPROTOCOL_VERSION: Final = {:?}\n\"\"\"The protocol version `major.minor` this package's `hello` names (ADRs 0024 and 0066).\"\"\"\n\nWEBSOCKET_SUBPROTOCOL: Final = {:?}\n\"\"\"The WebSocket subprotocol a Client offers an Exposed Daemon, `goodfetch.v<major>` of the protocol version (ADR 0049).\"\"\"\n\nPRODUCT_VERSION: Final = {:?}\n\"\"\"The Product version this package carries, `hello`'s `product_version` (ADRs 0090 and 0095).\"\"\"\n\nATTACHED_ENGINE_COMMAND: Final = {:?}\n\"\"\"The executable's hidden command that serves one Connection over stdio.\"\"\"\n\nDEPLOYMENT_PREFIX: Final = {DEPLOYMENT_PREFIX:?}\n\"\"\"The prefix every deployment variable has, which ADR 0034 reserves.\"\"\"\n\nDEPLOYMENT_VARIABLES: Final = (\n{}\n)\n\"\"\"The deployment variables, the closed list of `GOODFETCH_` variables `connect()` takes from its environment map (ADR 0083).\"\"\"\n\nCHANNELS: Final = (\n{}\n)\n\"\"\"The channels an executable can come from, the names `GOODFETCH_CHANNEL` takes (ADR 0090).\"\"\"\n\nPROJECT_FILE: Final = {PROJECT_CONFIGURATION_FILE:?}\n\"\"\"The project configuration's file `connect()` reads, found in the working directory or the nearest folder above it (ADR 0083).\"\"\"\n\nPROJECT_FORMAT: Final = {:?}\n\"\"\"The format a project configuration's file is written in, which an unreadable version names (ADR 0030).\"\"\"\n\nPROJECT_FORMAT_VERSION: Final = {:?}\n\"\"\"The version `major.minor` of that format this package reads (ADR 0030).\"\"\"\n",
                layer.protocol_version.to_string(),
                layer.protocol_version.websocket_subprotocol(),
                layer.product_version,
                ATTACHED_ENGINE,
                DEPLOYMENT_VARIABLES
                    .iter()
                    .map(|variable| format!("    {variable:?},"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                CHANNELS
                    .iter()
                    .map(|channel| format!("    {channel:?},"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                USER_CONFIGURATION.name,
                USER_CONFIGURATION.version.to_string(),
            ),
            "Collie",
            "COLLIE",
            COLLIE_ENGINE_PATH_VARIABLE,
        ),
        Product::Foxhound => (
            String::new(),
            "Foxhound",
            "FOXHOUND",
            FOXHOUND_ENGINE_PATH_VARIABLE,
        ),
    };
    let mut text = header(&format!(
        "What {name}'s runtime opens a Connection with (ADR 0090)."
    ));
    text.push_str("\nfrom typing import Final\n");
    text.push_str(&shared);
    if layer.product == Product::Collie {
        let _ = write!(
            text,
            "\nDEFAULT_MAX_PENDING_CALLS: Final = {}\n\"\"\"Calls the Client holds waiting for answers (ADR 0081).\"\"\"\n\nDEFAULT_MAX_QUEUED_WRITE_BYTES: Final = {}\n\"\"\"Bytes the Client holds waiting to write (ADR 0081).\"\"\"\n\nDEFAULT_MAX_LISTENER_QUEUE: Final = {}\n\"\"\"Events queued for one listener (ADR 0081).\"\"\"\n",
            (goodfetch_protocol::connection::CONNECTION_MAX_PENDING_CALLS.default)(),
            (goodfetch_protocol::connection::CONNECTION_MAX_QUEUED_WRITE_BYTES.default)(),
            (goodfetch_protocol::connection::CONNECTION_MAX_LISTENER_QUEUE.default)(),
        );
    }
    let _ = write!(
        text,
        "\n{constant}_ENGINE_PATH_VARIABLE: Final = {variable:?}\n\"\"\"The variable naming {name}'s executable (ADR 0090).\"\"\"\n\n{constant}_EXECUTABLE: Final = {:?}\n\"\"\"The name of {name}'s executable (ADR 0090).\"\"\"\n",
        layer.product.executable_name(),
    );
    text
}

fn operations(layer: &Layer) -> String {
    let product = layer.product.name();
    let types: BTreeSet<String> = layer
        .sending_operations()
        .flat_map(|operation| [operation.params.0.clone(), operation.result.0.clone()])
        .collect();
    let deprecates = layer
        .sending_operations()
        .any(|operation| operation.deprecated.is_some());
    let mut text = header(&format!(
        "{product}'s operations, each an async method and a sync one (ADR 0038)."
    ));
    text.push_str(
        "\nfrom collections.abc import Mapping\nfrom typing import TYPE_CHECKING, Final, Literal\n\n",
    );
    let returns = layer.sending_operations().next().is_some();
    if deprecates {
        text.push_str("from typing_extensions import deprecated\n\n");
    }
    let _ = writeln!(
        text,
        "from {CALLER_MODULE} import AsyncCaller, Caller{}",
        if returns { ", result_of" } else { "" }
    );
    let mut warned = BTreeSet::new();
    let mut body = String::new();
    for (prefix, caller, asynchronous) in [("Async", "AsyncCaller", true), ("", "Caller", false)] {
        let mode = if asynchronous { "async" } else { "sync" };
        let _ = write!(
            body,
            "\n\nclass {prefix}{product}Operations:\n    \"\"\"{product}'s operations, each a{} {mode} method.\"\"\"\n\n    def __init__(self, caller: {caller}) -> None:\n        \"\"\"Takes the runtime that sends each call.\"\"\"\n        self._caller = caller\n",
            if asynchronous { "n" } else { "" }
        );
        for operation in layer.sending_operations() {
            body.push('\n');
            if let Some(deprecated) = &operation.deprecated {
                body.push_str(&deprecated_decorator(deprecated));
            }
            let (params, result) = (&operation.params.0, &operation.result.0);
            let _ = writeln!(
                body,
                "    {}def {}(self, params: {params}) -> {result}:",
                if asynchronous { "async " } else { "" },
                snake(&operation.name)
            );
            body.push_str(&docstring(
                "        ",
                &operation.description,
                operation.stability,
                operation.deprecated.as_ref(),
            ));
            body.push_str(&warnings(
                &operation.name,
                operation.stability,
                operation.deprecated.as_ref(),
                &mut warned,
            ));
            // A run layer taken as raw JSON is checked for deprecated keys
            // as a typed member's settings are (ADR 0099).
            if layer.takes_raw_settings(operation) {
                warned.insert(settings::WARN_DEPRECATED_SETTINGS);
                body.push_str(&settings::raw_settings_check());
            }
            body.push_str(&single_model_import(layer, result, "        "));
            let _ = writeln!(
                body,
                "        return result_of({result}, {}self._caller.call({:?}, params))",
                if asynchronous { "await " } else { "" },
                operation.name
            );
        }
    }
    text.push_str(&markers_import(&warned));
    if warned.contains(settings::WARN_DEPRECATED_SETTINGS) {
        let _ = writeln!(
            text,
            "from .settings import {}",
            settings::DEPRECATED_SETTINGS
        );
    }
    let imports = model_imports_indented(layer, &types, "    ");
    if !imports.is_empty() {
        text.push_str("\nif TYPE_CHECKING:\n");
        text.push_str(&imports);
    }
    text.push_str(&body);
    text.push_str(&registries(
        "operations",
        layer.operations().map(|operation| {
            (
                operation.name.as_str(),
                operation.stability,
                operation.deprecated.as_ref(),
            )
        }),
    ));
    operation_classes(&mut text, layer);
    text
}

/// The map from each operation's catalog name to its class (ADR 0011),
/// which says whether a call in flight is sent again after a reconnect
/// (ADR 0079): TypeScript's `<product>OperationClasses`.
fn operation_classes(text: &mut String, layer: &Layer) {
    text.push_str(
        "\nOPERATION_CLASSES: Final[Mapping[str, Literal[\"read\", \"idempotent_write\", \"effect\"]]] = {\n",
    );
    for (name, class) in layer.operation_classes() {
        let _ = writeln!(text, "    {:?}: {:?},", name, class.as_str());
    }
    text.push_str(
        "}\n\"\"\"The class of each operation (ADR 0011): after a reconnect, a call in flight is sent again only when it is a read or an idempotent write (ADR 0079).\"\"\"\n",
    );
}

/// The registries of a section's markers, `EXPERIMENTAL_<SECTION>` and
/// `DEPRECATED_<SECTION>`, which a hand-written member serving an entry, or
/// a listener of an event, warns of through `warn_entry` (ADR 0099).
fn registries<'a>(
    section: &str,
    entries: impl Iterator<Item = (&'a str, Stability, Option<&'a Deprecation>)> + Clone,
) -> String {
    let upper = section.to_uppercase();
    let mut text = format!("\nEXPERIMENTAL_{upper}: Final[frozenset[str]] = frozenset({{\n");
    for (name, stability, _) in entries.clone() {
        if stability == Stability::Experimental {
            let _ = writeln!(text, "    {name:?},");
        }
    }
    let _ = write!(
        text,
        "}})\n\"\"\"The {section} outside semver until they are promoted (ADR 0030).\"\"\"\n\nDEPRECATED_{upper}: Final[Mapping[str, str]] = {{\n"
    );
    for (name, _, deprecated) in entries {
        if let Some(deprecated) = deprecated {
            let _ = writeln!(text, "    {name:?}: {:?},", deprecated.message());
        }
    }
    let singular = section.trim_end_matches('s');
    let _ = writeln!(
        text,
        "}}\n\"\"\"Each deprecated {singular}, with its deprecation's one text.\"\"\""
    );
    text
}

fn events(layer: &Layer) -> String {
    let product = layer.product.name();
    let mut text = header(&format!("The registry of {product}'s events (ADR 0038)."));
    if layer.events.is_empty() {
        text.push_str("\nfrom collections.abc import Mapping\nfrom typing import Final\n\nfrom pydantic import BaseModel\n\nEVENTS: Final[Mapping[str, type[BaseModel]]] = {}\n\"\"\"The payload type of each event.\"\"\"\n");
    } else {
        text.push_str(
            "\nfrom collections.abc import Iterator, Mapping\nfrom typing import Final, cast\n\nfrom pydantic import BaseModel\n\n\nclass _LazyEventModels(Mapping[str, type[BaseModel]]):\n    \"\"\"Defers importing generated models until an event payload class is looked up.\"\"\"\n\n    def __init__(self, entries: Mapping[str, tuple[str, str]]) -> None:\n        self._entries = entries\n        self._cache: dict[str, type[BaseModel]] = {}\n\n    def __getitem__(self, key: str) -> type[BaseModel]:\n        cached = self._cache.get(key)\n        if cached is not None:\n            return cached\n        module_name, attr_name = self._entries[key]\n        import importlib\n\n        module = importlib.import_module(module_name)\n        model = cast(\"type[BaseModel]\", getattr(module, attr_name))\n        self._cache[key] = model\n        return model\n\n    def __iter__(self) -> Iterator[str]:\n        return iter(self._entries)\n\n    def __len__(self) -> int:\n        return len(self._entries)\n\n\nEVENTS: Final[Mapping[str, type[BaseModel]]] = _LazyEventModels({\n",
        );
        for event in &layer.events {
            let module = model_module(layer, &event.payload.0);
            let _ = writeln!(
                text,
                "    {:?}: ({module:?}, {:?}),",
                event.name, event.payload.0
            );
        }
        text.push_str("})\n\"\"\"The payload type of each event:\n\n");
        for event in &layer.events {
            let _ = writeln!(
                text,
                "- `{}`: {}",
                event.name,
                escape(&event.description).replace('\n', " ")
            );
        }
        text.push_str("\"\"\"\n");
    }
    text.push_str(&registries(
        "events",
        layer.events.iter().map(|event| {
            (
                event.name.as_str(),
                event.stability,
                event.deprecated.as_ref(),
            )
        }),
    ));
    text
}

fn group_class(group: &str) -> String {
    format!("{}Error", pascal(group))
}

/// The rest of the import lines of Foxhound's `errors` module: the group
/// classes from Collie's, and the base outside `Exception` when a code's
/// class derives from it.
fn foxhound_error_imports(layer: &Layer) -> String {
    let imported: BTreeSet<String> = layer
        .error_codes
        .iter()
        .filter(|code| !outside_exception(code))
        .map(|code| group_class(&code.group))
        .collect();
    let names: Vec<&String> = imported.iter().collect();
    let base = if layer.error_codes.iter().any(outside_exception) {
        format!("{BASE_ERROR}, ")
    } else {
        String::new()
    };
    let helper = retry_after_helpers(layer);
    format!(
        ", Unpack\n\nfrom {CLIENT_PACKAGE}.errors import {}\nfrom {GOODFETCH_ERROR_MODULE} import {base}ErrorClass, ErrorFields{helper}\n",
        join(&names)
    )
}

/// The docstring of `retry_after` on the class of a code whose details
/// name it as a point in time (ADRs 0092 and 0118).
const RETRY_AFTER_DOC: &str = "When the site's `Retry-After` asks to be tried again: a point in time in UTC, not a duration; `None` when it asks for none. The details keep it as sent.";

/// The docstring of `retry_after` on the class of a code whose details
/// name it as a duration (ADR 0101).
const RETRY_AFTER_DURATION_DOC: &str = "How long the Model provider asks to wait before trying again: a duration, not a point in time; `None` when it asks for no wait. The details keep it as sent, in milliseconds.";

/// The helpers `layer`'s errors module imports to read its codes'
/// `retry_after`, as the tail of an import list.
fn retry_after_helpers(layer: &Layer) -> String {
    let mut helpers = String::new();
    if layer.reads_retry_after(RetryAfter::Duration) {
        helpers.push_str(", retry_after_duration_of");
    }
    if layer.reads_retry_after(RetryAfter::PointInTime) {
        helpers.push_str(", retry_after_of");
    }
    helpers
}

/// What `layer`'s errors module imports from `datetime` for its codes'
/// `retry_after`, if anything.
fn retry_after_types(layer: &Layer) -> String {
    let types: Vec<&str> = [
        (RetryAfter::PointInTime, "datetime"),
        (RetryAfter::Duration, "timedelta"),
    ]
    .into_iter()
    .filter(|(kind, _)| layer.reads_retry_after(*kind))
    .map(|(_, name)| name)
    .collect();
    if types.is_empty() {
        String::new()
    } else {
        format!("from datetime import {}\n", types.join(", "))
    }
}

/// The docstring of `typed_details` on the class of a code whose details
/// the SDK reads typed (ADR 0079).
const TYPED_DETAILS_DOC: &str = "The code's details, typed; `None` when they lack a field the model requires, as those of an error a program builds without details do.";

/// The class `class` of one Error code, which reads its `retry_after`
/// when its details name one, as a point in time or a duration, and its
/// `typed_details`
/// when the catalog names their type.
fn error_class(layer: &Layer, code: &ErrorCode, class: &str) -> String {
    let (base, description) = if outside_exception(code) {
        (
            BASE_ERROR.to_owned(),
            format!("{}\n\n{ATTEMPT_ENDED_BASE}", code.description),
        )
    } else {
        (group_class(&code.group), code.description.clone())
    };
    let mut text = format!("\n\nclass {class}({base}):\n");
    text.push_str(&docstring("    ", &description, Stability::Stable, None));
    let mut field = String::new();
    let mut set = String::new();
    match code.retry_after() {
        Some(RetryAfter::PointInTime) => {
            let _ = write!(
                field,
                "\n    retry_after: datetime | None\n    \"\"\"{RETRY_AFTER_DOC}\"\"\"\n"
            );
            set.push_str("        self.retry_after = retry_after_of(self.details)\n");
        }
        Some(RetryAfter::Duration) => {
            let _ = write!(
                field,
                "\n    retry_after: timedelta | None\n    \"\"\"{RETRY_AFTER_DURATION_DOC}\"\"\"\n"
            );
            set.push_str("        self.retry_after = retry_after_duration_of(self.details)\n");
        }
        None => {}
    }
    if let Some(details) = code.class_details() {
        let name = &details.0;
        let _ = write!(
            field,
            "\n    typed_details: {name} | None\n    \"\"\"{TYPED_DETAILS_DOC}\"\"\"\n"
        );
        set.push_str(&single_model_import(layer, name, "        "));
        let _ = writeln!(
            set,
            "        self.typed_details = details_of({name}, self.details)"
        );
    }
    let _ = write!(
        text,
        "{field}\n    def __init__(self, message: str, **fields: Unpack[ErrorFields]) -> None:\n        \"\"\"Takes the message the engine rendered, and what it carries.\"\"\"\n        super().__init__(message, code={:?}, group={:?}, retryable={}, **fields)\n{set}",
        code.name,
        code.group,
        if code.retryable { "True" } else { "False" }
    );
    text
}

fn errors(layer: &Layer) -> String {
    let product = layer.product.name();
    let mut text = header(&format!(
        "The exception class of each of {product}'s Error codes (ADR 0079)."
    ));
    text.push_str("\nfrom collections.abc import Mapping\n");
    text.push_str(&retry_after_types(layer));
    let detail_types: BTreeSet<String> = layer
        .error_codes
        .iter()
        .filter_map(|code| code.class_details().map(|name| name.0.clone()))
        .collect();
    if detail_types.is_empty() {
        text.push_str("from typing import Final");
    } else {
        text.push_str("from typing import TYPE_CHECKING, Final");
    }
    let (details_helper, details_models) = if detail_types.is_empty() {
        (String::new(), String::new())
    } else {
        (
            format!("from {CALLER_MODULE} import details_of\n"),
            format!(
                "\nif TYPE_CHECKING:\n{}",
                model_imports_indented(layer, &detail_types, "    ")
            ),
        )
    };
    match layer.product {
        Product::Collie => {
            let helper = retry_after_helpers(layer);
            let _ = write!(
                text,
                ", Literal, Unpack\n\n{details_helper}from {GOODFETCH_ERROR_MODULE} import ErrorClass, ErrorFields, GoodfetchError{helper}\n{details_models}\nErrorGroup = Literal["
            );
            text.push_str(
                &layer
                    .error_groups
                    .iter()
                    .map(|group| format!("{:?}", group.name))
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            text.push_str(
                "]\n\"\"\"The seven groups of Error codes, named for their remedy.\"\"\"\n",
            );
            for group in &layer.error_groups {
                let _ = write!(
                    text,
                    "\n\nclass {}(GoodfetchError):\n",
                    group_class(&group.name)
                );
                text.push_str(&docstring(
                    "    ",
                    &group.description,
                    Stability::Stable,
                    None,
                ));
            }
        }
        Product::Foxhound => {
            text.push_str(&foxhound_error_imports(layer));
            text.push_str(&details_helper);
            text.push_str(&details_models);
        }
    }
    let mut registry = Vec::new();
    for code in &layer.error_codes {
        // A code named like its group is raised as its group's class,
        // which every code the registry lacks falls back to, as in
        // TypeScript: the group's class takes the code's fields.
        if code.name == code.group {
            continue;
        }
        let class = format!("{}Error", pascal(&code.name));
        text.push_str(&error_class(layer, code, &class));
        registry.push((code.name.clone(), class));
    }
    if layer.product == Product::Collie {
        text.push_str("\n\nERROR_GROUP_OF_WIRE_CLASS: Final[Mapping[int, ErrorGroup]] = {\n");
        for group in &layer.error_groups {
            let _ = writeln!(text, "    {}: {:?},", group.json_rpc_class, group.name);
        }
        text.push_str("}\n\"\"\"The group of each JSON-RPC error code the engine answers with, its wire class (ADR 0038).\"\"\"\n");
        text.push_str("\nERROR_GROUP_OF_PROTOCOL_FAILURE: Final[Mapping[int, ErrorGroup]] = {\n");
        for (code, group) in &layer.protocol_failure_groups {
            let _ = writeln!(text, "    {code}: {group:?},");
        }
        text.push_str("}\n\"\"\"The group of each JSON-RPC code a failure of the protocol itself takes, which JSON-RPC 2.0 predefines (ADRs 0038 and 0079).\"\"\"\n");
        text.push_str(
            "\nERROR_GROUP_CLASSES: Final[Mapping[ErrorGroup, type[GoodfetchError]]] = {\n",
        );
        for group in &layer.error_groups {
            let _ = writeln!(text, "    {:?}: {},", group.name, group_class(&group.name));
        }
        text.push_str("}\n\"\"\"The class of each group, which raises a code the SDK does not know, keeping the code (ADR 0079).\"\"\"\n");
    }
    text.push_str("\n\nERROR_CLASSES: Final[Mapping[str, ErrorClass]] = {\n");
    for (code, class) in registry {
        let _ = writeln!(text, "    {code:?}: {class},");
    }
    text.push_str("}\n\"\"\"The exception class of each Error code.\"\"\"\n");
    text
}

pub(super) fn plugins(layer: &Layer) -> String {
    let product = layer.product.name();
    let types: BTreeSet<String> = layer
        .plugin_kinds
        .iter()
        .filter_map(|kind| match kind.shape() {
            PluginKindShape::Single(method) => Some(method),
            PluginKindShape::Multi(_) => None,
        })
        .flat_map(|method| [method.params.0.clone(), method.result.0.clone()])
        .collect();
    let mut text = header(&format!(
        "Generated SDK handler types, `connect()` options and dispatch metadata for each of {product}'s Plugin kinds (ADRs 0033 and 0104)."
    ));
    if layer.plugin_kinds.is_empty() {
        return text;
    }
    if layer.product == Product::Collie {
        text.push_str(
            "\nfrom collections.abc import Awaitable, Callable, Mapping\nfrom dataclasses import dataclass\nfrom typing import TYPE_CHECKING, Final, TypeAlias, TypedDict, cast\n\nfrom pydantic import BaseModel\n",
        );
    } else {
        text.push_str(
            "\nfrom collections.abc import Awaitable, Callable, Mapping\nfrom typing import TYPE_CHECKING, Final, TypeAlias\n",
        );
        let _ = writeln!(
            text,
            "\nfrom {CLIENT_PACKAGE}.plugins import AsyncSdkHandlerOptions, SdkHandlerOptions, SdkHandlerSpec"
        );
    }
    if layer.product == Product::Collie {
        text.push_str(
            "\n\ndef _load_model(module_name: str, attr_name: str) -> type[BaseModel]:\n    import importlib\n\n    module = importlib.import_module(module_name)\n    return cast(\"type[BaseModel]\", getattr(module, attr_name))\n\n\n@dataclass(frozen=True, slots=True)\nclass SdkHandlerSpec:\n    \"\"\"Generated dispatch metadata for one Plugin kind's SDK handler option.\"\"\"\n\n    option: str\n    kind: str\n    method: str\n    wire_method: str\n    params_type_name: str\n    result_type_name: str\n    handler_failed_code: str\n    unavailable_code: str\n    none_means_delivered: bool = False\n    params_module: str = \"goodfetch_collie_client.generated.models\"\n    result_module: str = \"goodfetch_collie_client.generated.models\"\n\n    @property\n    def params_type(self) -> type[BaseModel]:\n        \"\"\"The generated Pydantic model for this handler's request params.\"\"\"\n        return _load_model(self.params_module, self.params_type_name)\n\n    @property\n    def result_type(self) -> type[BaseModel]:\n        \"\"\"The generated Pydantic model for this handler's result.\"\"\"\n        return _load_model(self.result_module, self.result_type_name)\n",
        );
    }
    let imports = model_imports_indented(layer, &types, "    ");
    if !imports.is_empty() {
        text.push_str("\nif TYPE_CHECKING:\n");
        text.push_str(&imports);
        for kind in &layer.plugin_kinds {
            let stem = pascal(&kind.name);
            if let PluginKindShape::Single(method) = kind.shape() {
                let result_ann = if kind.name == "notification" {
                    format!("{} | None", method.result.0)
                } else {
                    method.result.0.clone()
                };
                let _ = write!(
                    text,
                    "\n    Async{stem}Handler: TypeAlias = Callable[[{}], Awaitable[{result_ann}]]\n",
                    method.params.0,
                );
                text.push_str(&docstring("    ", &kind.description, kind.stability, None));
                let _ = write!(
                    text,
                    "\n    {stem}Handler: TypeAlias = Callable[[{}], {result_ann}]\n",
                    method.params.0,
                );
                text.push_str(&docstring("    ", &kind.description, kind.stability, None));
            }
        }
    }
    push_plugin_lazy_aliases(&mut text, layer);
    push_plugin_options_and_specs(&mut text, layer, product);
    text
}

fn push_plugin_lazy_aliases(text: &mut String, layer: &Layer) {
    let mut rows = String::new();
    for kind in &layer.plugin_kinds {
        if let PluginKindShape::Single(method) = kind.shape() {
            let stem = pascal(&kind.name);
            let params_mod = model_module(layer, &method.params.0);
            let result_mod = model_module(layer, &method.result.0);
            let optional_none = if kind.name == "notification" {
                "True"
            } else {
                "False"
            };
            let _ = writeln!(
                rows,
                "    \"Async{stem}Handler\": ({params_mod:?}, {:?}, {result_mod:?}, {:?}, True, {optional_none}),",
                method.params.0, method.result.0
            );
            let _ = writeln!(
                rows,
                "    \"{stem}Handler\": ({params_mod:?}, {:?}, {result_mod:?}, {:?}, False, {optional_none}),",
                method.params.0, method.result.0
            );
        }
    }
    if rows.is_empty() {
        return;
    }
    text.push_str(
        "\n_HANDLER_ALIAS_SPECS: Final[Mapping[str, tuple[str, str, str, str, bool, bool]]] = {\n",
    );
    text.push_str(&rows);
    text.push_str(
        "}\n\n\nif not TYPE_CHECKING:\n\n    def __getattr__(name: str) -> object:\n        \"\"\"Lazily resolves handler `TypeAlias` objects without eager `models` import.\"\"\"\n        spec = _HANDLER_ALIAS_SPECS.get(name)\n        if spec is None:\n            message = f\"module {__name__!r} has no attribute {name!r}\"\n            raise AttributeError(message)\n        params_mod, params_name, result_mod, result_name, is_async, optional_none = spec\n        import collections.abc\n        import importlib\n\n        params_type = getattr(importlib.import_module(params_mod), params_name)\n        result_type = getattr(importlib.import_module(result_mod), result_name)\n        return_type = result_type | None if optional_none else result_type\n        callable_cls = collections.abc.__dict__[\"Callable\"]\n        awaitable_cls = collections.abc.__dict__[\"Awaitable\"]\n        alias: object = (\n            callable_cls[[params_type], awaitable_cls[return_type]]\n            if is_async\n            else callable_cls[[params_type], return_type]\n        )\n        globals()[name] = alias\n        return alias\n",
    );
}

fn push_plugin_options_and_specs(text: &mut String, layer: &Layer, product: &str) {
    let (async_opts, sync_opts, async_base, sync_base) = match layer.product {
        Product::Collie => (
            "AsyncSdkHandlerOptions",
            "SdkHandlerOptions",
            "TypedDict, total=False",
            "TypedDict, total=False",
        ),
        Product::Foxhound => (
            "FoxhoundAsyncSdkHandlerOptions",
            "FoxhoundSdkHandlerOptions",
            "AsyncSdkHandlerOptions, total=False",
            "SdkHandlerOptions, total=False",
        ),
    };
    let _ = write!(
        text,
        "\n\nclass {async_opts}({async_base}):\n    \"\"\"Generated `connect()` keyword options for {product}'s async SDK handlers (ADR 0104).\"\"\"\n\n"
    );
    for kind in &layer.plugin_kinds {
        if matches!(kind.shape(), PluginKindShape::Single(_)) {
            let stem = pascal(&kind.name);
            let _ = writeln!(
                text,
                "    {}: Mapping[str, Async{stem}Handler] | None",
                kind.option_snake()
            );
            text.push_str(&docstring("    ", &kind.description, kind.stability, None));
        }
    }
    let _ = write!(
        text,
        "\n\nclass {sync_opts}({sync_base}):\n    \"\"\"Generated `connect()` keyword options for {product}'s sync SDK handlers (ADR 0104).\"\"\"\n\n"
    );
    for kind in &layer.plugin_kinds {
        if matches!(kind.shape(), PluginKindShape::Single(_)) {
            let stem = pascal(&kind.name);
            let _ = writeln!(
                text,
                "    {}: Mapping[str, {stem}Handler] | None",
                kind.option_snake()
            );
            text.push_str(&docstring("    ", &kind.description, kind.stability, None));
        }
    }
    let specs_name = match layer.product {
        Product::Collie => "SDK_HANDLER_SPECS",
        Product::Foxhound => "FOXHOUND_SDK_HANDLER_SPECS",
    };
    let _ = write!(
        text,
        "\n\n{specs_name}: Final[tuple[SdkHandlerSpec, ...]] = (\n"
    );
    for kind in &layer.plugin_kinds {
        if let PluginKindShape::Single(method) = kind.shape() {
            let wire_method = format!("{}.{}", kind.name, method.name);
            let none_means_delivered = if kind.name == "notification" {
                "True"
            } else {
                "False"
            };
            let params_mod = model_module(layer, &method.params.0);
            let result_mod = model_module(layer, &method.result.0);
            let _ = writeln!(
                text,
                "    SdkHandlerSpec(\n        option={:?},\n        kind={:?},\n        method={:?},\n        wire_method={wire_method:?},\n        params_type_name={:?},\n        result_type_name={:?},\n        handler_failed_code={:?},\n        unavailable_code={:?},\n        none_means_delivered={none_means_delivered},\n        params_module={params_mod:?},\n        result_module={result_mod:?},\n    ),",
                kind.option_snake(),
                kind.name,
                snake(&method.name),
                method.params.0,
                method.result.0,
                kind.handler_failed_code(),
                kind.unavailable_code(),
            );
        }
    }
    text.push_str(")\n");
}
