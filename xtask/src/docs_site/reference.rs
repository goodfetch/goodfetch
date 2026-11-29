//! Generated per-Product reference pages (ADRs 0050, 0095 and 0097; issue 150).
//!
//! Reads the authoritative `goodfetch_protocol::entries::MODULES` catalog and
//! emits, for each Product (`collie` and `foxhound`):
//! - `<product>/reference/index.md`: overview linking `TypeDoc`, Griffe, docs.rs,
//!   and `clap-markdown` API references;
//! - `<product>/reference/operations/<slug>.mdx`: one page per Operation carried
//!   by that Product, with `<Tabs>` / `<TabItem>` for TypeScript, Python, Rust,
//!   CLI, and MCP where `Reach` applies, real schema-derived signatures,
//!   parameter tables, and "Added in" / "Deprecated in" badges;
//! - `<product>/reference/settings/<slug>.md`: one page per Setting honoured by
//!   that Product (Foxhound-only settings appear only in Foxhound's section),
//!   with its type, authority, and default value;
//! - `<product>/reference/metrics/<slug>.md`: one page per Metric (ADR 0050)
//!   with instrument, UCUM unit, and bounded labels.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use goodfetch_protocol::catalog::{
    Authority, Metric, Operation, OperationKind, Product as ProtocolProduct, Reach, SchemaOf,
    Setting, Stability, ValueKind,
};
use goodfetch_protocol::connection::Form;
use goodfetch_protocol::entries::MODULES;
use goodfetch_protocol::naming;
use schemars::generate::SchemaSettings;
use serde_json::{Map, Value, json};

use crate::products::Product;

/// Generated reference files and sidebar entries for one Product.
pub(crate) struct ProductReference {
    /// `(output_path_under_docs, markdown_text)` pairs.
    pub(crate) files: Vec<(String, String)>,
    /// Sidebar category JSON for this Product's `Reference` section.
    pub(crate) sidebar: Value,
}

/// Generates all reference pages and sidebar entries for `product`.
pub(crate) fn generate(product: Product) -> ProductReference {
    let key = product.key();
    let mut operations: BTreeMap<String, (ProtocolProduct, &'static Operation)> = BTreeMap::new();
    let mut settings: BTreeMap<String, (ProtocolProduct, &'static Setting)> = BTreeMap::new();
    let mut metrics: BTreeMap<String, (ProtocolProduct, &'static Metric)> = BTreeMap::new();

    for module in MODULES {
        let entry_product = ProtocolProduct::of_module(module.defined_in);
        if !carried_by(entry_product, product) {
            continue;
        }
        for op in module.operations {
            operations.insert(op.name.to_owned(), (entry_product, op));
        }
        for setting in module.settings {
            settings.insert(setting.name.to_owned(), (entry_product, setting));
        }
        for metric in module.metrics {
            metrics.insert(metric.name.to_owned(), (entry_product, metric));
        }
    }

    let mut files = Vec::with_capacity(1 + operations.len() + settings.len() + metrics.len());
    files.push((
        format!("{key}/reference/index.md"),
        render_index(product, operations.len(), settings.len(), metrics.len()),
    ));

    let mut op_ids = Vec::with_capacity(operations.len());
    for (owner, op) in operations.values() {
        let slug = slug_of(op.name);
        let id = format!("{key}/reference/operations/{slug}");
        files.push((format!("{id}.mdx"), render_operation(product, *owner, op)));
        op_ids.push(Value::String(id));
    }

    let mut setting_ids = Vec::with_capacity(settings.len());
    for (owner, setting) in settings.values() {
        let slug = slug_of(setting.name);
        let id = format!("{key}/reference/settings/{slug}");
        files.push((format!("{id}.md"), render_setting(*owner, setting)));
        setting_ids.push(Value::String(id));
    }

    let mut metric_ids = Vec::with_capacity(metrics.len());
    for (owner, metric) in metrics.values() {
        let slug = slug_of(metric.name);
        let id = format!("{key}/reference/metrics/{slug}");
        files.push((format!("{id}.md"), render_metric(*owner, metric)));
        metric_ids.push(Value::String(id));
    }

    let sidebar = json!({
        "type": "category",
        "label": "Reference",
        "link": { "type": "doc", "id": format!("{key}/reference/index") },
        "items": [
            {
                "type": "category",
                "label": "Operations",
                "items": op_ids,
            },
            {
                "type": "category",
                "label": "Settings",
                "items": setting_ids,
            },
            {
                "type": "category",
                "label": "Metrics",
                "items": metric_ids,
            },
        ],
    });

    ProductReference { files, sidebar }
}

fn carried_by(entry_product: ProtocolProduct, section_product: Product) -> bool {
    match section_product {
        Product::Collie => entry_product == ProtocolProduct::Collie,
        Product::Foxhound => true,
    }
}

fn slug_of(name: &str) -> String {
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

fn product_title(product: Product) -> &'static str {
    match product {
        Product::Collie => "Goodfetch Collie",
        Product::Foxhound => "Goodfetch Foxhound",
    }
}

fn owner_title(owner: ProtocolProduct) -> &'static str {
    match owner {
        ProtocolProduct::Collie => "Goodfetch Collie",
        ProtocolProduct::Foxhound => "Goodfetch Foxhound",
    }
}

fn stability_label(stability: Stability) -> &'static str {
    match stability {
        Stability::Stable => "Stable",
        Stability::Experimental => "Experimental",
    }
}

fn render_index(product: Product, ops: usize, settings: usize, metrics: usize) -> String {
    let title = product_title(product);
    let key = product.key();
    let crate_name = match product {
        Product::Collie => "goodfetch-collie",
        Product::Foxhound => "goodfetch-foxhound",
    };
    let npm_pkg = match product {
        Product::Collie => "@goodfetch/collie",
        Product::Foxhound => "@goodfetch/foxhound",
    };
    let py_pkg = crate_name;
    format!(
        "---\ntitle: \"{title} Reference\"\n---\n\n\
         # {title} Reference\n\n\
         Generated from the committed Operation catalog and settings schema for **{title}**.\n\n\
         - **Operations:** {ops}\n\
         - **Settings:** {settings}\n\
         - **Metrics:** {metrics}\n\n\
         ## Language and CLI API References\n\n\
         - **TypeScript (TypeDoc):** [`{npm_pkg}`](https://goodfetch.dev/docs/{key}/api/typescript/)\n\
         - **Python (Griffe):** [`{py_pkg}`](https://goodfetch.dev/docs/{key}/api/python/)\n\
         - **Rust (docs.rs):** [`{crate_name}`](https://docs.rs/{crate_name})\n\
         - **CLI (`clap-markdown`):** [`{crate_name}`](https://goodfetch.dev/docs/{key}/api/cli/)\n"
    )
}

/// Summary of an operation's parameter or result JSON Schema.
struct SchemaSummary {
    type_name: String,
    is_empty: bool,
    fields: Vec<SchemaField>,
}

struct SchemaField {
    name: String,
    required: bool,
    ts_type: String,
    py_type: String,
    rust_type: String,
    cli_hint: String,
    description: String,
}

fn inspect_schema(schema_fn: SchemaOf, fallback_name: &str) -> SchemaSummary {
    let mut generator = SchemaSettings::draft2020_12().into_generator();
    let schema = schema_fn(&mut generator);
    let root = serde_json::to_value(schema).unwrap_or_default();
    let defs = generator.definitions();

    let (resolved, type_name) = resolve_root(&root, defs, fallback_name);
    let Some(obj) = resolved.as_object() else {
        return SchemaSummary {
            type_name,
            is_empty: resolved.is_null() || *resolved == Value::Bool(true),
            fields: Vec::new(),
        };
    };

    let required_set: BTreeSet<&str> = obj
        .get("required")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let mut fields = Vec::new();
    if let Some(props) = obj.get("properties").and_then(Value::as_object) {
        let sorted: BTreeMap<&String, &Value> = props.iter().collect();
        for (name, prop) in sorted {
            let required = required_set.contains(name.as_str());
            let description = prop
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .lines()
                .map(str::trim)
                .collect::<Vec<_>>()
                .join(" ");
            fields.push(SchemaField {
                name: name.clone(),
                required,
                ts_type: schema_type(prop, defs, TypeLang::TypeScript),
                py_type: schema_type(prop, defs, TypeLang::Python),
                rust_type: schema_type(prop, defs, TypeLang::Rust),
                cli_hint: schema_type(prop, defs, TypeLang::Cli),
                description,
            });
        }
    }

    let is_null_type = obj.get("type").and_then(Value::as_str) == Some("null");
    let is_empty = is_null_type
        || (fields.is_empty()
            && obj.get("oneOf").is_none()
            && obj.get("anyOf").is_none()
            && obj.get("allOf").is_none()
            && obj.get("type").and_then(Value::as_str) == Some("object"));

    SchemaSummary {
        type_name,
        is_empty,
        fields,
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

fn schema_type(schema: &Value, defs: &Map<String, Value>, lang: TypeLang) -> String {
    let Some(obj) = schema.as_object() else {
        return any_type(lang).to_owned();
    };
    if let Some(reference) = obj.get("$ref").and_then(Value::as_str)
        && let Some(def_name) = reference.strip_prefix("#/$defs/")
    {
        return match lang {
            TypeLang::Cli => format!("<{}>", slug_of(def_name)),
            TypeLang::TypeScript | TypeLang::Python | TypeLang::Rust => def_name.to_owned(),
        };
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
                TypeLang::Rust => "String".to_owned(),
                TypeLang::Cli => format!("<{}>", strings.join("|")),
            };
        }
    }
    for combiner in ["anyOf", "oneOf"] {
        if let Some(variants) = obj.get(combiner).and_then(Value::as_array)
            && let Some(resolved) = combiner_type(variants, defs, lang)
        {
            return resolved;
        }
    }
    if let Some(ty) = obj.get("type") {
        if let Some(ty_str) = ty.as_str() {
            return primitive_type(ty_str, obj, defs, lang);
        }
        if let Some(ty_arr) = ty.as_array() {
            let mut non_null = Vec::new();
            let mut nullable = false;
            for item in ty_arr {
                match item.as_str() {
                    Some("null") => nullable = true,
                    Some(other) => non_null.push(primitive_type(other, obj, defs, lang)),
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

fn combiner_type(variants: &[Value], defs: &Map<String, Value>, lang: TypeLang) -> Option<String> {
    let mut non_null = Vec::new();
    let mut nullable = false;
    for variant in variants {
        if variant.get("type").and_then(Value::as_str) == Some("null") {
            nullable = true;
        } else {
            non_null.push(schema_type(variant, defs, lang));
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
    defs: &Map<String, Value>,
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
            TypeLang::Rust => "u64".to_owned(),
            TypeLang::Cli => "<int>".to_owned(),
        },
        "number" => match lang {
            TypeLang::TypeScript => "number".to_owned(),
            TypeLang::Python => "float".to_owned(),
            TypeLang::Rust => "f64".to_owned(),
            TypeLang::Cli => "<number>".to_owned(),
        },
        "array" => {
            let item = obj
                .get("items")
                .map_or_else(|| any_type(lang).to_owned(), |i| schema_type(i, defs, lang));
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

/// Escapes MDX-significant delimiters outside inline code spans so catalog
/// prose (e.g. `{request}` or `<url>`) never fails MDX parsing.
fn mdx_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_code = false;
    for ch in text.chars() {
        if ch == '`' {
            in_code = !in_code;
            out.push(ch);
            continue;
        }
        if in_code {
            out.push(ch);
            continue;
        }
        match ch {
            '{' => out.push_str("\\{"),
            '}' => out.push_str("\\}"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
    out
}

fn table_cell(text: &str) -> String {
    mdx_escape(text).replace('|', "\\|")
}

fn format_ts_signature(op: &Operation, params: &SchemaSummary, result: &SchemaSummary) -> String {
    let method = naming::operation(Form::Typescript, op.name);
    let ret = if result.is_empty {
        "void".to_owned()
    } else {
        result.type_name.clone()
    };
    let ret_type = match op.kind {
        OperationKind::Read => ret,
        OperationKind::Sequence | OperationKind::Followed => format!("AsyncIterable<{ret}>"),
        OperationKind::RoundTrip
        | OperationKind::Query
        | OperationKind::Opener
        | OperationKind::Waiter
        | OperationKind::Event => format!("Promise<{ret}>"),
    };
    let async_kw = if matches!(op.kind, OperationKind::Read) {
        ""
    } else {
        "async "
    };
    if params.is_empty {
        return format!("{async_kw}{method}(): {ret_type}");
    }
    if params.fields.is_empty() {
        return format!(
            "{async_kw}{method}(params: {}): {ret_type}",
            params.type_name
        );
    }
    let all_optional = params.fields.iter().all(|field| !field.required);
    let opt = if all_optional { "?" } else { "" };
    let mut out = format!("{async_kw}{method}(params{opt}: {{\n");
    for field in &params.fields {
        let name = naming::parameter(Form::Typescript, &field.name);
        let q = if field.required { "" } else { "?" };
        let _ = writeln!(out, "  {name}{q}: {};", field.ts_type);
    }
    let _ = write!(out, "}}): {ret_type}");
    out
}

fn format_py_signature(op: &Operation, params: &SchemaSummary, result: &SchemaSummary) -> String {
    let method = naming::operation(Form::Python, op.name);
    let ret = if result.is_empty {
        "None".to_owned()
    } else {
        result.type_name.clone()
    };
    let ret_type = match op.kind {
        OperationKind::Sequence | OperationKind::Followed => format!("AsyncIterator[{ret}]"),
        OperationKind::Read
        | OperationKind::RoundTrip
        | OperationKind::Query
        | OperationKind::Opener
        | OperationKind::Waiter
        | OperationKind::Event => ret,
    };
    let def_kw = if matches!(op.kind, OperationKind::Read) {
        "def"
    } else {
        "async def"
    };
    if params.is_empty {
        return format!("{def_kw} {method}(self) -> {ret_type}");
    }
    if params.fields.is_empty() {
        return format!(
            "{def_kw} {method}(self, params: {}) -> {ret_type}",
            params.type_name
        );
    }
    let mut out = format!("{def_kw} {method}(\n    self,\n    *,\n");
    for field in &params.fields {
        let name = naming::parameter(Form::Python, &field.name);
        if field.required {
            let _ = writeln!(out, "    {name}: {},", field.py_type);
        } else {
            let _ = writeln!(out, "    {name}: {} | None = None,", field.py_type);
        }
    }
    let _ = write!(out, ") -> {ret_type}");
    out
}

fn format_rust_signature(op: &Operation, params: &SchemaSummary, result: &SchemaSummary) -> String {
    let method = naming::operation(Form::Rust, op.name);
    let res_ty = if result.is_empty {
        "()".to_owned()
    } else {
        result.type_name.clone()
    };
    let builder_ty = match op.kind {
        OperationKind::Query => format!("Query<{res_ty}, {}>", params.type_name),
        OperationKind::Read => res_ty,
        OperationKind::RoundTrip
        | OperationKind::Opener
        | OperationKind::Sequence
        | OperationKind::Followed
        | OperationKind::Waiter
        | OperationKind::Event => format!("Call<{res_ty}, {}>", params.type_name),
    };
    let positional: Vec<String> = params
        .fields
        .iter()
        .filter(|field| field.required && field.rust_type != "bool")
        .map(|field| {
            let name = naming::parameter(Form::Rust, &field.name);
            format!("{name}: {}", field.rust_type)
        })
        .collect();
    let optional: Vec<String> = params
        .fields
        .iter()
        .filter(|field| !field.required || field.rust_type == "bool")
        .map(|field| {
            let name = naming::parameter(Form::Rust, &field.name);
            format!(".{name}({})", field.rust_type)
        })
        .collect();
    let mut sig = if positional.is_empty() {
        format!("pub fn {method}(&self) -> {builder_ty}")
    } else {
        format!(
            "pub fn {method}(&self, {}) -> {builder_ty}",
            positional.join(", ")
        )
    };
    if !optional.is_empty() {
        let _ = write!(sig, "\n// builder options: {}", optional.join(" "));
    }
    sig
}

fn format_cli_signature(section: Product, op: &Operation, params: &SchemaSummary) -> String {
    let cli_bin = match section {
        Product::Collie => "goodfetch-collie",
        Product::Foxhound => "goodfetch-foxhound",
    };
    let cli_cmd: Vec<String> = op
        .name
        .split('.')
        .map(|part| part.replace('_', "-"))
        .collect();
    let mut parts = vec![cli_bin.to_owned(), cli_cmd.join(" ")];
    for field in &params.fields {
        let flag = format!("--{}", field.name.replace('_', "-"));
        let token = if field.required {
            format!("{flag} {}", field.cli_hint)
        } else {
            format!("[{flag} {}]", field.cli_hint)
        };
        parts.push(token);
    }
    parts.join(" ")
}

fn format_mcp_signature(op: &Operation, params: &SchemaSummary, result: &SchemaSummary) -> String {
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

fn render_operation(section: Product, owner: ProtocolProduct, op: &Operation) -> String {
    let base_pascal = naming::pascal(&op.name.replace('.', "_"));
    let params = inspect_schema(op.params, &format!("{base_pascal}Params"));
    let result = inspect_schema(op.result, &format!("{base_pascal}Result"));
    let field_minors = op.param_field_minors();

    let mut out = String::new();
    let _ = writeln!(out, "---");
    let _ = writeln!(out, "title: \"{}\"", op.name);
    let _ = writeln!(out, "---\n");
    let _ = writeln!(out, "import Tabs from \"@theme/Tabs\";");
    let _ = writeln!(out, "import TabItem from \"@theme/TabItem\";\n");
    let _ = writeln!(out, "# `{}`\n", op.name);
    let _ = writeln!(
        out,
        "**Product:** {} · **Stability:** {} · **Added in:** `{}`",
        owner_title(owner),
        stability_label(op.stability),
        op.arrived_in,
    );
    if let Some(dep) = op.deprecated {
        let note = dep
            .replacement
            .map_or_else(String::new, |rep| format!("Replacement: `{rep}`.\n"));
        let _ = writeln!(out, "\n:::warning[Deprecated in {}]\n{note}:::", dep.since);
    }
    let _ = writeln!(out, "\n{}\n", mdx_escape(op.description));

    write_surface_tabs(&mut out, section, op, &params, &result);
    write_operation_tables(&mut out, op, &params, &result, &field_minors);

    out
}

fn write_surface_tabs(
    out: &mut String,
    section: Product,
    op: &Operation,
    params: &SchemaSummary,
    result: &SchemaSummary,
) {
    let _ = writeln!(out, "## Surfaces\n");
    let _ = writeln!(out, "<Tabs groupId=\"surface\">");
    if op.reach != Reach::PersonOnly {
        let _ = writeln!(out, "<TabItem value=\"typescript\" label=\"TypeScript\">\n");
        let _ = writeln!(
            out,
            "```text\n{}\n```\n",
            format_ts_signature(op, params, result)
        );
        let _ = writeln!(out, "</TabItem>");

        let _ = writeln!(out, "<TabItem value=\"python\" label=\"Python\">\n");
        let _ = writeln!(
            out,
            "```text\n{}\n```\n",
            format_py_signature(op, params, result)
        );
        let _ = writeln!(out, "</TabItem>");

        let _ = writeln!(out, "<TabItem value=\"rust\" label=\"Rust\">\n");
        let _ = writeln!(
            out,
            "```text\n{}\n```\n",
            format_rust_signature(op, params, result)
        );
        let _ = writeln!(out, "</TabItem>");
    }

    if op.reach == Reach::AllSurfaces || op.reach == Reach::PersonOnly {
        let _ = writeln!(out, "<TabItem value=\"cli\" label=\"CLI\">\n");
        let _ = writeln!(
            out,
            "```text\n{}\n```\n",
            format_cli_signature(section, op, params)
        );
        let _ = writeln!(out, "</TabItem>");
    }

    if op.reach == Reach::AllSurfaces {
        let _ = writeln!(out, "<TabItem value=\"mcp\" label=\"MCP\">\n");
        let _ = writeln!(
            out,
            "```text\n{}\n```\n",
            format_mcp_signature(op, params, result)
        );
        let _ = writeln!(out, "</TabItem>");
    }
    let _ = writeln!(out, "</Tabs>\n");
}

fn write_operation_tables(
    out: &mut String,
    op: &Operation,
    params: &SchemaSummary,
    result: &SchemaSummary,
    field_minors: &BTreeMap<String, goodfetch_protocol::catalog::ProtocolVersion>,
) {
    if !params.fields.is_empty() {
        let _ = writeln!(out, "## Parameters\n");
        let _ = writeln!(out, "| Name | Type | Required | Added in | Description |");
        let _ = writeln!(out, "| --- | --- | --- | --- | --- |");
        for field in &params.fields {
            let added = field_minors
                .get(&field.name)
                .map_or_else(|| op.arrived_in.to_string(), ToString::to_string);
            let req = if field.required { "Yes" } else { "No" };
            let _ = writeln!(
                out,
                "| `{}` | `{}` | {} | `{}` | {} |",
                field.name,
                table_cell(&field.ts_type),
                req,
                added,
                table_cell(&field.description),
            );
        }
        let _ = writeln!(out);
    }

    if !result.is_empty {
        let _ = writeln!(out, "## Result\n");
        let _ = writeln!(out, "Returns `{}`.\n", result.type_name);
        if !result.fields.is_empty() {
            let _ = writeln!(out, "| Field | Type | Required | Description |");
            let _ = writeln!(out, "| --- | --- | --- | --- |");
            for field in &result.fields {
                let req = if field.required { "Yes" } else { "No" };
                let _ = writeln!(
                    out,
                    "| `{}` | `{}` | {} | {} |",
                    field.name,
                    table_cell(&field.ts_type),
                    req,
                    table_cell(&field.description),
                );
            }
            let _ = writeln!(out);
        }
    }
}

fn value_kind_label(kind: &ValueKind) -> String {
    match kind {
        ValueKind::Boolean => "boolean".to_owned(),
        ValueKind::Count => "count (>= 0)".to_owned(),
        ValueKind::CountUpTo(max) => format!("count (0..={max})"),
        ValueKind::CountFromOne => "count (>= 1)".to_owned(),
        ValueKind::Duration => "duration (ms)".to_owned(),
        ValueKind::Text => "string".to_owned(),
        ValueKind::Choice(words) => words
            .iter()
            .map(|word| format!("\"{word}\""))
            .collect::<Vec<_>>()
            .join(" | "),
        ValueKind::Price => "price (<amount> <ISO 4217>)".to_owned(),
        ValueKind::Address => "IP address".to_owned(),
        ValueKind::List(inner) => format!("list<{}>", value_kind_label(inner)),
        ValueKind::Map(inner) => format!("map<string, {}>", value_kind_label(inner)),
        ValueKind::Optional(inner) => format!("optional<{}>", value_kind_label(inner)),
        ValueKind::SecretReference => "secret reference (provider:name)".to_owned(),
        ValueKind::Shape(shape) => shape.name.to_owned(),
    }
}

fn authority_label(authority: &Authority) -> &'static str {
    match authority {
        Authority::Every => "Every layer",
        Authority::Narrowed => "Every layer (Recipe and run may only narrow)",
        Authority::Configuration => "Configuration layers (Operator policy, user, project)",
        Authority::ConfigurationExcept(_) => {
            "Configuration layers (Recipe and run allowed for permitted values)"
        }
        Authority::ConfigurationProjectLimited(_) => {
            "Configuration layers (project limited to permitted values)"
        }
        Authority::OperatorPolicy => "Operator policy only",
        Authority::OperatorPolicyAlone => "Operator policy only (not applicable elsewhere)",
        Authority::Machine => "Machine layers only (Operator policy and user configuration)",
        Authority::ProjectFileAlone => "Project configuration file only",
        Authority::ConnectionAlone => "Connection `settings` only",
        Authority::NotByRecipe => "Every layer except Recipes",
        Authority::NotByRecipeOrModel => "Every layer except Recipes and model-acting Clients",
        Authority::NotByModel => "Every layer except model-acting Clients",
        Authority::NotByModelRecipeAllowedBy(_) => {
            "Every layer except model-acting Clients (Recipes require Operator policy)"
        }
        Authority::HostsNarrowedByRecipeOrModel(_) => {
            "Every layer (Recipes and model-acting Clients may only narrow hosts)"
        }
        Authority::NotWeakenedByRecipeOrModel => {
            "Every layer (Recipes and model-acting Clients may not weaken)"
        }
        Authority::NotWeakenedByModel(_) => "Every layer (model-acting Clients may not weaken)",
        Authority::Fixed => "Fixed (built-in guarantee; no layer may change it)",
    }
}

fn render_setting(owner: ProtocolProduct, setting: &Setting) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "---");
    let _ = writeln!(out, "title: \"{}\"", setting.name);
    let _ = writeln!(out, "---\n");
    let _ = writeln!(out, "# `{}`\n", setting.name);
    let _ = writeln!(
        out,
        "**Product:** {} · **Type:** `{}` · **Authority:** {} · **Added in:** `{}` · **Clearable:** `{}` · **Fixed for run:** `{}`",
        owner_title(owner),
        value_kind_label(&setting.kind),
        authority_label(&setting.authority),
        setting.arrived_in,
        setting.clearable,
        setting.fixed_for_run,
    );
    if let Some(dep) = setting.deprecated {
        let note = dep
            .replacement
            .map_or_else(String::new, |rep| format!("Replacement: `{rep}`.\n"));
        let _ = writeln!(out, "\n:::warning[Deprecated in {}]\n{note}:::", dep.since);
    }
    let _ = writeln!(out, "\n{}\n", setting.description);
    let default_json = serde_json::to_string(&(setting.default)()).unwrap_or_default();
    let _ = writeln!(out, "## Default\n");
    let _ = writeln!(out, "```json\n{default_json}\n```\n");
    out
}

fn render_metric(owner: ProtocolProduct, metric: &Metric) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "---");
    let _ = writeln!(out, "title: \"goodfetch.{}\"", metric.name);
    let _ = writeln!(out, "---\n");
    let _ = writeln!(out, "# `goodfetch.{}`\n", metric.name);
    let _ = writeln!(
        out,
        "**Product:** {} · **Stability:** {} · **Added in:** `{}` · **Instrument:** `{:?}` · **Unit:** `{}`",
        owner_title(owner),
        stability_label(metric.stability),
        metric.arrived_in,
        metric.instrument,
        metric.unit,
    );
    let _ = writeln!(out, "\n{}\n", metric.description);
    if !metric.labels.is_empty() {
        let _ = writeln!(out, "## Labels\n");
        for label in metric.labels {
            let values = (label.values)().join("`, `");
            let _ = writeln!(out, "- `{}`: `{values}`", label.name);
        }
    }
    out
}
