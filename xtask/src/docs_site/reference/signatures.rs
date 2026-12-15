//! Schema inspection, surface eligibility, and per-surface signature formatting
//! for generated reference pages (ADRs 0079, 0097 and 0099; issue 150).

use std::collections::BTreeSet;
use std::fmt::Write as _;

use goodfetch_protocol::catalog::{
    Operation, OperationKind, Product as ProtocolProduct, Reach, SDK_ONLY, SchemaOf,
};
use goodfetch_protocol::connection::Form;
use goodfetch_protocol::mcp_projection::is_mcp_eligible;
use goodfetch_protocol::naming;
use schemars::generate::SchemaSettings;
use serde_json::{Map, Value};

use crate::products::Product;

/// Summary of an operation's parameter or result JSON Schema.
pub(super) struct SchemaSummary<'a> {
    names: ModelNames<'a>,
    pub(super) type_name: String,
    pub(super) is_empty: bool,
    pub(super) fields: Vec<SchemaField>,
}

pub(super) struct SchemaField {
    pub(super) name: String,
    pub(super) required: bool,
    pub(super) catalog_only: bool,
    pub(super) is_bool: bool,
    pub(super) ts_type: String,
    pub(super) py_type: String,
    pub(super) rust_type: String,
    pub(super) cli_hint: String,
    pub(super) description: String,
}

/// Whether an SDK may offer `op`. A handle still needs its own declaration.
pub(super) fn is_sdk_eligible(op: &Operation) -> bool {
    op.reach != Reach::PersonOnly
}

/// Whether `op` has a generated CLI command, matching
/// `goodfetch_collie::executable::catalog_commands::offer`.
pub(super) fn is_cli_eligible(op: &Operation) -> bool {
    op.reach == Reach::AllSurfaces
        && !SDK_ONLY.contains(&op.name)
        && matches!(
            op.kind,
            OperationKind::RoundTrip
                | OperationKind::Query
                | OperationKind::Opener
                | OperationKind::Followed
                | OperationKind::Sequence
        )
}

/// Whether `op` has a generated MCP tool, matching
/// `goodfetch_protocol::mcp_projection::is_mcp_eligible`.
pub(super) fn is_mcp_surface_eligible(op: &Operation) -> bool {
    is_mcp_eligible(op)
}

pub(super) fn slug_of(name: &str) -> String {
    name.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect()
}

/// Wire tables and MCP use protocol names. SDK declarations use the same
/// model namespaces as the generated handles, including inside containers.
#[derive(Clone, Copy)]
pub(super) enum ModelNames<'a> {
    Wire,
    Sdk(ProtocolProduct, &'a BTreeSet<String>),
}

impl ModelNames<'_> {
    fn model(self, name: &str, lang: TypeLang) -> String {
        match (self, lang) {
            (_, TypeLang::Cli) => format!("<{}>", slug_of(name)),
            (Self::Sdk(ProtocolProduct::Foxhound, imports), TypeLang::TypeScript)
                if imports.contains(name) =>
            {
                format!("collieTypes.{name}")
            }
            (Self::Sdk(ProtocolProduct::Foxhound, imports), TypeLang::Python)
                if imports.contains(name) =>
            {
                format!("collie_models.{name}")
            }
            (Self::Sdk(..), TypeLang::TypeScript) => format!("types.{name}"),
            (Self::Sdk(..), TypeLang::Python) => format!("models.{name}"),
            (Self::Wire, _) | (_, TypeLang::Rust) => name.to_owned(),
        }
    }
}

pub(super) fn inspect_schema<'a>(
    schema_fn: SchemaOf,
    fallback_name: &str,
    names: ModelNames<'a>,
) -> SchemaSummary<'a> {
    let mut generator = SchemaSettings::draft2020_12().into_generator();
    let schema = schema_fn(&mut generator);
    let root = serde_json::to_value(schema).expect("invariant: catalog schema serializes to JSON");
    let defs = generator.definitions();

    let (resolved, type_name) = resolve_root(&root, defs, fallback_name);
    let Some(obj) = resolved.as_object() else {
        return SchemaSummary {
            names,
            type_name,
            is_empty: resolved.is_null() || *resolved == Value::Bool(true),
            fields: Vec::new(),
        };
    };

    let required_order: Vec<&str> = obj
        .get("required")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let required_set: BTreeSet<&str> = required_order.iter().copied().collect();

    let mut fields = Vec::new();
    if let Some(props) = obj.get("properties").and_then(Value::as_object) {
        // Emit required fields in the exact declaration order preserved by JSON
        // Schema's `required` array, then remaining optional fields in schema order.
        for &req_name in &required_order {
            if let Some(prop) = props.get(req_name) {
                fields.push(build_field(req_name, prop, true, names));
            }
        }
        for (name, prop) in props {
            if !required_set.contains(name.as_str()) {
                fields.push(build_field(name, prop, false, names));
            }
        }
    }

    // Only JSON `null` is empty; named empty-property structs (e.g. `Reached`)
    // are real types and must not be erased to `void` / `None` / `()`.
    let is_empty = obj.get("type").and_then(Value::as_str) == Some("null");

    SchemaSummary {
        names,
        type_name,
        is_empty,
        fields,
    }
}

fn build_field(name: &str, prop: &Value, required: bool, names: ModelNames<'_>) -> SchemaField {
    let description = prop
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ");
    let catalog_only = prop
        .get("catalog_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ts_type = schema_type(prop, names, TypeLang::TypeScript);
    let py_type = schema_type(prop, names, TypeLang::Python);
    let rust_type = schema_type(prop, names, TypeLang::Rust);
    let cli_hint = schema_type(prop, names, TypeLang::Cli);
    let is_bool = rust_type == "bool";
    SchemaField {
        name: name.to_owned(),
        required,
        catalog_only,
        is_bool,
        ts_type,
        py_type,
        rust_type,
        cli_hint,
        description,
    }
}

fn resolve_root<'a>(
    root: &'a Value,
    defs: &'a Map<String, Value>,
    fallback_name: &str,
) -> (&'a Value, String) {
    if let Some(reference) = root.get("$ref").and_then(Value::as_str)
        && let Some(def_name) = reference.strip_prefix("#/$defs/")
        && let Some(target) = defs.get(def_name)
    {
        return (target, def_name.to_owned());
    }
    let name = root
        .get("title")
        .and_then(Value::as_str)
        .map_or_else(|| fallback_name.to_owned(), str::to_owned);
    (root, name)
}

#[derive(Clone, Copy)]
enum TypeLang {
    TypeScript,
    Python,
    Rust,
    Cli,
}

fn schema_type(schema: &Value, names: ModelNames<'_>, lang: TypeLang) -> String {
    let Some(obj) = schema.as_object() else {
        return any_type(lang).to_owned();
    };
    if let Some(reference) = obj.get("$ref").and_then(Value::as_str)
        && let Some(def_name) = reference.strip_prefix("#/$defs/")
    {
        return names.model(def_name, lang);
    }
    if let Some(enum_vals) = obj.get("enum").and_then(Value::as_array) {
        let strings: Vec<&str> = enum_vals.iter().filter_map(Value::as_str).collect();
        if !strings.is_empty() && strings.len() == enum_vals.len() {
            return match lang {
                TypeLang::TypeScript => strings
                    .iter()
                    .map(|val| format!("\"{val}\""))
                    .collect::<Vec<_>>()
                    .join(" | "),
                TypeLang::Python => format!(
                    "Literal[{}]",
                    strings
                        .iter()
                        .map(|val| format!("\"{val}\""))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                TypeLang::Rust => obj
                    .get("title")
                    .and_then(Value::as_str)
                    .map_or_else(|| "String".to_owned(), str::to_owned),
                TypeLang::Cli => format!("<{}>", strings.join("|")),
            };
        }
    }
    for combiner in ["anyOf", "oneOf"] {
        if let Some(variants) = obj.get(combiner).and_then(Value::as_array)
            && let Some(resolved) = combiner_type(variants, names, lang)
        {
            return resolved;
        }
    }
    if let Some(ty) = obj.get("type") {
        if let Some(ty_str) = ty.as_str() {
            return primitive_type(ty_str, obj, names, lang);
        }
        if let Some(ty_arr) = ty.as_array() {
            let mut non_null = Vec::new();
            let mut nullable = false;
            for item in ty_arr {
                match item.as_str() {
                    Some("null") => nullable = true,
                    Some(other) => non_null.push(primitive_type(other, obj, names, lang)),
                    None => {}
                }
            }
            if non_null.len() == 1 {
                let inner = non_null.remove(0);
                return if nullable {
                    nullable_type(&inner, lang)
                } else {
                    inner
                };
            }
        }
    }
    any_type(lang).to_owned()
}

fn combiner_type(variants: &[Value], names: ModelNames<'_>, lang: TypeLang) -> Option<String> {
    let mut non_null = Vec::new();
    let mut nullable = false;
    for variant in variants {
        if variant.get("type").and_then(Value::as_str) == Some("null") {
            nullable = true;
        } else {
            non_null.push(schema_type(variant, names, lang));
        }
    }
    if non_null.len() == 1 {
        let inner = non_null.remove(0);
        return Some(if nullable {
            nullable_type(&inner, lang)
        } else {
            inner
        });
    }
    if non_null.is_empty() {
        return None;
    }
    Some(match lang {
        TypeLang::TypeScript => {
            if nullable {
                non_null.push("null".to_owned());
            }
            non_null.join(" | ")
        }
        TypeLang::Python => {
            if nullable {
                non_null.push("None".to_owned());
            }
            non_null.join(" | ")
        }
        TypeLang::Rust => {
            if nullable {
                "Option<Value>".to_owned()
            } else {
                "Value".to_owned()
            }
        }
        TypeLang::Cli => "<json>".to_owned(),
    })
}

fn primitive_type(
    ty: &str,
    obj: &Map<String, Value>,
    names: ModelNames<'_>,
    lang: TypeLang,
) -> String {
    match ty {
        "string" => match lang {
            TypeLang::TypeScript => "string".to_owned(),
            TypeLang::Python => "str".to_owned(),
            TypeLang::Rust => "String".to_owned(),
            TypeLang::Cli => "<string>".to_owned(),
        },
        "boolean" => match lang {
            TypeLang::TypeScript => "boolean".to_owned(),
            TypeLang::Python | TypeLang::Rust => "bool".to_owned(),
            TypeLang::Cli => "<bool>".to_owned(),
        },
        "integer" => match lang {
            TypeLang::TypeScript => "number".to_owned(),
            TypeLang::Python => "int".to_owned(),
            TypeLang::Rust => rust_integer_type(obj).to_owned(),
            TypeLang::Cli => "<int>".to_owned(),
        },
        "number" => match lang {
            TypeLang::TypeScript => "number".to_owned(),
            TypeLang::Python => "float".to_owned(),
            TypeLang::Rust => "f64".to_owned(),
            TypeLang::Cli => "<number>".to_owned(),
        },
        "array" => {
            let item = obj.get("items").map_or_else(
                || any_type(lang).to_owned(),
                |i| schema_type(i, names, lang),
            );
            match lang {
                TypeLang::TypeScript => format!("Array<{item}>"),
                TypeLang::Python => format!("list[{item}]"),
                TypeLang::Rust => format!("Vec<{item}>"),
                TypeLang::Cli => format!("<{}>", item.trim_matches(['<', '>'])),
            }
        }
        "object" => match lang {
            TypeLang::TypeScript => "Record<string, unknown>".to_owned(),
            TypeLang::Python => "dict[str, Any]".to_owned(),
            TypeLang::Rust => "Map<String, Value>".to_owned(),
            TypeLang::Cli => "<json>".to_owned(),
        },
        "null" => match lang {
            TypeLang::TypeScript => "null".to_owned(),
            TypeLang::Python => "None".to_owned(),
            TypeLang::Rust => "()".to_owned(),
            TypeLang::Cli => "<null>".to_owned(),
        },
        _ => any_type(lang).to_owned(),
    }
}

fn rust_integer_type(obj: &Map<String, Value>) -> &'static str {
    match obj.get("format").and_then(Value::as_str) {
        Some("int8") => "i8",
        Some("uint8") => "u8",
        Some("int16") => "i16",
        Some("uint16") => "u16",
        Some("int32") => "i32",
        Some("uint32") => "u32",
        Some("int64") => "i64",
        Some("uint64") => "u64",
        Some("int") => "isize",
        Some("uint") => "usize",
        _ => {
            if obj
                .get("minimum")
                .and_then(Value::as_i64)
                .is_some_and(|min| min >= 0)
            {
                "u64"
            } else {
                "i64"
            }
        }
    }
}

fn nullable_type(inner: &str, lang: TypeLang) -> String {
    match lang {
        TypeLang::TypeScript => format!("{inner} | null"),
        TypeLang::Python => format!("{inner} | None"),
        TypeLang::Rust => format!("Option<{inner}>"),
        TypeLang::Cli => inner.to_owned(),
    }
}

fn any_type(lang: TypeLang) -> &'static str {
    match lang {
        TypeLang::TypeScript => "unknown",
        TypeLang::Python => "Any",
        TypeLang::Rust => "Value",
        TypeLang::Cli => "<value>",
    }
}

fn with_ts_undefined(ty: &str) -> String {
    if ty == "undefined" || ty.ends_with(" | undefined") {
        ty.to_owned()
    } else {
        format!("{ty} | undefined")
    }
}

fn with_py_none(ty: &str) -> String {
    if ty == "None" || ty.ends_with(" | None") {
        ty.to_owned()
    } else {
        format!("{ty} | None")
    }
}

fn with_rust_option(ty: &str) -> String {
    if ty.starts_with("Option<") && ty.ends_with('>') {
        ty.to_owned()
    } else {
        format!("Option<{ty}>")
    }
}

/// Resolved receiver and method binding for an operation on SDK handles.
struct OpBinding {
    namespace: String,
    member: String,
    sub_objects: Vec<String>,
    handle_id_param: Option<String>,
}

fn bind_operation(op: &Operation, params: &SchemaSummary<'_>) -> OpBinding {
    let parts: Vec<&str> = op.name.split('.').collect();
    let namespace = parts.first().copied().unwrap_or(op.name).to_owned();
    let member = parts.last().copied().unwrap_or(op.name).to_owned();
    let sub_objects: Vec<String> = if parts.len() > 2 {
        parts[1..parts.len() - 1]
            .iter()
            .map(|&segment| segment.to_owned())
            .collect()
    } else {
        Vec::new()
    };
    let expected_id = if namespace == "locator" {
        "locator".to_owned()
    } else {
        format!("{namespace}_id")
    };
    let handle_id_param = params
        .fields
        .iter()
        .find(|field| field.required && field.name == expected_id)
        .map(|field| field.name.clone());
    OpBinding {
        namespace,
        member,
        sub_objects,
        handle_id_param,
    }
}

impl OpBinding {
    fn receiver(&self, form: Form) -> String {
        if self.handle_id_param.is_some() {
            let base = match form {
                Form::Rust => naming::rust_type(&self.namespace)
                    .unwrap_or_else(|| naming::pascal(&self.namespace)),
                _ => naming::pascal(&self.namespace),
            };
            if self.sub_objects.is_empty() {
                base
            } else {
                let subs: Vec<String> = self
                    .sub_objects
                    .iter()
                    .map(|sub| naming::parameter(form, sub))
                    .collect();
                match form {
                    Form::Rust => format!("{base}::{}()", subs.join("().")),
                    _ => format!("{base}.{}", subs.join(".")),
                }
            }
        } else {
            "Connection".to_owned()
        }
    }

    fn method(&self, form: Form) -> String {
        naming::parameter(form, &self.member)
    }
}

fn unwrapped_result(op: &Operation, result: &SchemaSummary<'_>, lang: TypeLang) -> String {
    if matches!(
        op.kind,
        OperationKind::RoundTrip | OperationKind::Query | OperationKind::Waiter
    ) && result.fields.len() == 1
    {
        let field = &result.fields[0];
        return match lang {
            TypeLang::TypeScript => {
                if field.required {
                    field.ts_type.clone()
                } else {
                    with_ts_undefined(&field.ts_type)
                }
            }
            TypeLang::Python => {
                if field.required {
                    field.py_type.clone()
                } else {
                    with_py_none(&field.py_type)
                }
            }
            TypeLang::Rust => {
                if field.required {
                    field.rust_type.clone()
                } else {
                    with_rust_option(&field.rust_type)
                }
            }
            TypeLang::Cli => field.cli_hint.clone(),
        };
    }
    if result.is_empty {
        return match lang {
            TypeLang::TypeScript => "void".to_owned(),
            TypeLang::Python => "None".to_owned(),
            TypeLang::Rust => "()".to_owned(),
            TypeLang::Cli => "<null>".to_owned(),
        };
    }
    result.names.model(&result.type_name, lang)
}

fn sdk_params<'a>(
    binding: &OpBinding,
    params: &'a SchemaSummary<'_>,
) -> (Vec<&'a SchemaField>, Vec<&'a SchemaField>) {
    let mut positional = Vec::new();
    let mut options = Vec::new();
    for field in &params.fields {
        if binding.handle_id_param.as_deref() == Some(field.name.as_str()) {
            continue;
        }
        if field.catalog_only {
            continue;
        }
        if field.required && !field.is_bool {
            positional.push(field);
        } else {
            options.push(field);
        }
    }
    (positional, options)
}

pub(super) fn format_ts_signature(
    op: &Operation,
    params: &SchemaSummary<'_>,
    result: &SchemaSummary<'_>,
) -> String {
    let binding = bind_operation(op, params);
    let receiver = binding.receiver(Form::Typescript);
    let header = format!("// Protocol projection of {} on {receiver}", op.name);

    let method = binding.method(Form::Typescript);
    let ret = unwrapped_result(op, result, TypeLang::TypeScript);
    let (async_kw, ret_type) =
        if matches!(op.kind, OperationKind::Sequence | OperationKind::Followed) {
            ("", format!("AsyncIterable<{ret}>"))
        } else {
            ("async ", format!("Promise<{ret}>"))
        };

    if params.is_empty {
        return format!("{header}\n{async_kw}{method}(): {ret_type}");
    }
    if params.fields.is_empty() {
        return format!(
            "{header}\n{async_kw}{method}(params: {}): {ret_type}",
            params.names.model(&params.type_name, TypeLang::TypeScript)
        );
    }

    let (positional, options) = sdk_params(&binding, params);
    let mut arg_parts: Vec<String> = positional
        .iter()
        .map(|field| {
            let name = naming::parameter(Form::Typescript, &field.name);
            format!("{name}: {}", field.ts_type)
        })
        .collect();

    if !options.is_empty() {
        let any_required = options.iter().any(|field| field.required);
        let opt_q = if any_required { "" } else { "?" };
        let mut opts = format!("options{opt_q}: {{\n");
        for field in &options {
            let name = naming::parameter(Form::Typescript, &field.name);
            if field.required {
                let _ = writeln!(opts, "  readonly {name}: {};", field.ts_type);
            } else {
                let _ = writeln!(
                    opts,
                    "  readonly {name}?: {};",
                    with_ts_undefined(&field.ts_type)
                );
            }
        }
        opts.push('}');
        arg_parts.push(opts);
    }

    format!(
        "{header}\n{async_kw}{method}({}): {ret_type}",
        arg_parts.join(", ")
    )
}

pub(super) fn format_py_signature(
    op: &Operation,
    params: &SchemaSummary<'_>,
    result: &SchemaSummary<'_>,
) -> String {
    let binding = bind_operation(op, params);
    let receiver = binding.receiver(Form::Python);
    let header = format!("# Protocol projection of {} on {receiver}", op.name);

    let method = binding.method(Form::Python);
    let ret = unwrapped_result(op, result, TypeLang::Python);
    let (def_kw, ret_type) = if matches!(op.kind, OperationKind::Sequence | OperationKind::Followed)
    {
        ("def", format!("AsyncIterator[{ret}]"))
    } else {
        ("async def", ret)
    };

    if params.is_empty {
        return format!("{header}\n{def_kw} {method}(self) -> {ret_type}");
    }
    if params.fields.is_empty() {
        return format!(
            "{header}\n{def_kw} {method}(self, params: {}) -> {ret_type}",
            params.names.model(&params.type_name, TypeLang::Python)
        );
    }

    let (positional, options) = sdk_params(&binding, params);
    if positional.is_empty() && options.is_empty() {
        return format!("{header}\n{def_kw} {method}(self) -> {ret_type}");
    }

    let mut out = format!("{header}\n{def_kw} {method}(\n    self,\n");
    for field in &positional {
        let name = naming::parameter(Form::Python, &field.name);
        let _ = writeln!(out, "    {name}: {},", field.py_type);
    }
    if !options.is_empty() {
        let _ = writeln!(out, "    *,");
        for field in &options {
            let name = naming::parameter(Form::Python, &field.name);
            if field.required {
                let _ = writeln!(out, "    {name}: {},", field.py_type);
            } else {
                let _ = writeln!(out, "    {name}: {} = None,", with_py_none(&field.py_type));
            }
        }
    }
    let _ = write!(out, ") -> {ret_type}");
    out
}

pub(super) fn format_rust_signature(
    op: &Operation,
    params: &SchemaSummary<'_>,
    result: &SchemaSummary<'_>,
) -> String {
    let binding = bind_operation(op, params);
    let receiver = binding.receiver(Form::Rust);
    let header = format!("// Protocol projection of {} on {receiver}", op.name);

    let method = binding.method(Form::Rust);
    let inner_type = unwrapped_result(op, result, TypeLang::Rust);
    let return_type = match op.kind {
        OperationKind::Sequence | OperationKind::Followed => format!("EventStream<{inner_type}>"),
        OperationKind::Query => format!("Query<Answer<{inner_type}>, {}>", params.type_name),
        _ => format!("Call<Answer<{inner_type}>, {}>", params.type_name),
    };

    let (positional, options) = sdk_params(&binding, params);
    let pos_args: Vec<String> = positional
        .iter()
        .map(|field| {
            let name = naming::parameter(Form::Rust, &field.name);
            format!("{name}: {}", field.rust_type)
        })
        .collect();
    let opt_methods: Vec<String> = options
        .iter()
        .map(|field| {
            let name = naming::parameter(Form::Rust, &field.name);
            format!(".{name}({})", field.rust_type)
        })
        .collect();

    let mut sig = if pos_args.is_empty() {
        format!("{header}\npub fn {method}(&self) -> {return_type}")
    } else {
        format!(
            "{header}\npub fn {method}(&self, {}) -> {return_type}",
            pos_args.join(", ")
        )
    };
    if !opt_methods.is_empty() {
        let _ = write!(sig, "\n// builder options: {}", opt_methods.join(" "));
    }
    sig
}

pub(super) fn format_cli_signature(
    section: Product,
    op: &Operation,
    params: &SchemaSummary<'_>,
) -> String {
    let cli_bin = section.names().executable;
    let binding = bind_operation(op, params);
    let cli_cmd: Vec<String> = op
        .name
        .split('.')
        .map(|part| part.replace('_', "-"))
        .collect();
    let mut parts = vec![cli_bin.to_owned(), cli_cmd.join(" ")];
    if let Some(id_param) = &binding.handle_id_param {
        parts.push(format!("<{}>", id_param.replace('_', "-")));
    }
    for field in &params.fields {
        if binding.handle_id_param.as_deref() == Some(field.name.as_str()) {
            continue;
        }
        if field.name == "settings" {
            parts.push("[--set <key=value>] [--settings <path>]".to_owned());
            continue;
        }
        if field.name == "limits" {
            parts.push("[--limit <kind=amount>]".to_owned());
            continue;
        }
        let flag = format!("--{}", field.name.replace('_', "-"));
        let token = if field.required {
            format!("{flag} {}", field.cli_hint)
        } else {
            format!("[{flag} {}]", field.cli_hint)
        };
        parts.push(token);
    }
    if op.kind == OperationKind::Sequence && op.bound.is_none() && op.input.is_none() {
        parts.push("--follow".to_owned());
    }
    parts.join(" ")
}

pub(super) fn format_mcp_signature(
    op: &Operation,
    params: &SchemaSummary<'_>,
    result: &SchemaSummary<'_>,
) -> String {
    let mcp_tool = op.name.replace('.', "_");
    let ret = if result.is_empty {
        "null".to_owned()
    } else {
        result.type_name.clone()
    };
    if params.fields.is_empty() {
        return format!("tool: {mcp_tool}\narguments: {{}}\nresult: {ret}");
    }
    let mut out = format!("tool: {mcp_tool}\narguments: {{\n");
    for field in &params.fields {
        let q = if field.required { "" } else { "?" };
        let _ = writeln!(out, "  {}{q}: {};", field.name, field.ts_type);
    }
    let _ = write!(out, "}}\nresult: {ret}");
    out
}
