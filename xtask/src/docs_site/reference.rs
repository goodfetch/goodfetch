//! Generated per-Product reference and native API pages (ADRs 0050, 0095 and
//! 0097; issue 150).
//!
//! Reads the authoritative `goodfetch_protocol::entries::MODULES` catalog and
//! emits, for each Product (`collie` and `foxhound`):
//! - `<product>/reference/index.md`: overview linking the TypeScript, Python,
//!   Rust (docs.rs), and CLI API references;
//! - `<product>/api/{typescript,python,cli}/index.md`: generated native API
//!   reference pages for TypeScript (`TypeDoc`), Python (Griffe), and CLI
//!   (`clap-markdown`);
//! - `<product>/reference/operations/<slug>.mdx`: one page per Operation carried
//!   by that Product, with `<Tabs>` / `<TabItem>` for eligible surfaces only,
//!   generated handle signatures, parameter tables, and "Added in" /
//!   "Deprecated in" badges;
//! - `<product>/reference/settings/<slug>.md`: one page per Setting honoured by
//!   that Product (Foxhound-only settings appear only in Foxhound's section),
//!   with its type, authority, per-language spellings, and default value;
//! - `<product>/reference/metrics/<slug>.md`: one page per Metric (ADR 0050)
//!   with OpenTelemetry and Prometheus names, instrument, UCUM unit, and labels.

mod signatures;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::Write as _;

use goodfetch_protocol::catalog::{
    Authority, Instrument, Metric, Operation, OperationKind, Product as ProtocolProduct, Setting,
    Stability, ValueKind,
};
use goodfetch_protocol::connection::Form;
use goodfetch_protocol::entries::MODULES;
use goodfetch_protocol::naming;
use serde_json::{Value, json};

use crate::codegen::SdkSignatures;
use crate::products::Product;

use self::signatures::{
    SchemaSummary, format_cli_signature, format_mcp_signature, format_py_signature,
    format_rust_signature, format_ts_signature, inspect_schema, is_cli_eligible,
    is_mcp_surface_eligible, is_sdk_eligible, slug_of,
};

/// Generated reference files and sidebar entries for one Product.
pub(crate) struct ProductReference {
    /// `(output_path_under_docs, markdown_text)` pairs.
    pub(crate) files: Vec<(String, String)>,
    /// Sidebar category JSON for this Product's `Reference` section.
    pub(crate) sidebar: Value,
}

/// Generates all reference pages, native API reference pages, and sidebar
/// entries for `product`.
pub(crate) fn generate(
    product: Product,
    generated: &BTreeMap<String, SdkSignatures>,
) -> ProductReference {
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

    let sdk = operations
        .values()
        .filter(|(_, op)| is_sdk_eligible(op))
        .filter_map(|(_, op)| {
            let signature = generated
                .get(op.name)
                .cloned()
                .or_else(|| other_signatures(op))?;
            Some((op.name, signature))
        })
        .collect::<BTreeMap<_, _>>();
    let mut files = Vec::with_capacity(4 + operations.len() + settings.len() + metrics.len());
    files.push((
        format!("{key}/reference/index.md"),
        render_index(product, operations.len(), settings.len(), metrics.len()),
    ));
    files.push((
        format!("{key}/api/typescript/index.md"),
        render_ts_api(product, &sdk),
    ));
    files.push((
        format!("{key}/api/python/index.md"),
        render_py_api(product, &sdk),
    ));
    files.push((
        format!("{key}/api/cli/index.md"),
        render_cli_api(product, &operations),
    ));

    let mut op_ids = Vec::with_capacity(operations.len());
    for (owner, op) in operations.values() {
        let slug = slug_of(op.name);
        let id = format!("{key}/reference/operations/{slug}");
        files.push((
            format!("{id}.mdx"),
            render_operation(product, *owner, op, sdk.get(op.name)),
        ));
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

    let sidebar = reference_sidebar(key, &op_ids, &setting_ids, &metric_ids);
    ProductReference { files, sidebar }
}

fn reference_sidebar(
    key: &str,
    op_ids: &[Value],
    setting_ids: &[Value],
    metric_ids: &[Value],
) -> Value {
    json!({
        "type": "category",
        "label": "Reference",
        "link": { "type": "doc", "id": format!("{key}/reference/index") },
        "items": [
            {
                "type": "category",
                "label": "API References",
                "items": [
                    format!("{key}/api/typescript/index"),
                    format!("{key}/api/python/index"),
                    format!("{key}/api/cli/index"),
                ],
            },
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
    })
}

fn carried_by(entry_product: ProtocolProduct, section_product: Product) -> bool {
    match section_product {
        Product::Collie => entry_product == ProtocolProduct::Collie,
        Product::Foxhound => true,
    }
}

fn owner_title(owner: ProtocolProduct) -> &'static str {
    match owner {
        ProtocolProduct::Collie => Product::Collie.names().product_full,
        ProtocolProduct::Foxhound => Product::Foxhound.names().product_full,
    }
}

fn stability_label(stability: Stability) -> &'static str {
    match stability {
        Stability::Stable => "Stable",
        Stability::Experimental => "Experimental",
    }
}

fn render_index(product: Product, ops: usize, settings: usize, metrics: usize) -> String {
    let names = product.names();
    let title = names.product_full;
    let crate_name = names.executable;
    let npm_pkg = names.npm;
    let py_pkg = names.executable;
    format!(
        "---\ntitle: \"{title} Reference\"\n---\n\n\
         # {title} Reference\n\n\
         Generated from the committed Operation catalog and settings schema for **{title}**.\n\n\
         - **Operations:** {ops}\n\
         - **Settings:** {settings}\n\
         - **Metrics:** {metrics}\n\n\
         ## Language and CLI API References\n\n\
         - **TypeScript (TypeDoc):** [`{npm_pkg}`](../api/typescript/index.md)\n\
         - **Python (Griffe):** [`{py_pkg}`](../api/python/index.md)\n\
         - **Rust (docs.rs):** [`{crate_name}`](https://docs.rs/{crate_name})\n\
         - **CLI (`clap-markdown`):** [`{crate_name}`](../api/cli/index.md)\n"
    )
}

/// Connection operations and streams have their own surface forms.
/// A local read or event listener needs a generated handle declaration.
fn other_signatures(op: &Operation) -> Option<SdkSignatures> {
    if matches!(op.kind, OperationKind::Read | OperationKind::Event) {
        return None;
    }
    let base_pascal = naming::pascal(&op.name.replace('.', "_"));
    let params = inspect_schema(op.params, &format!("{base_pascal}Params"));
    let result = inspect_schema(op.result, &format!("{base_pascal}Result"));
    Some(SdkSignatures {
        typescript: format_ts_signature(op, &params, &result),
        python: format_py_signature(op, &params, &result),
        rust: format_rust_signature(op, &params, &result),
    })
}

fn render_ts_api(product: Product, signatures: &BTreeMap<&str, SdkSignatures>) -> String {
    let names = product.names();
    let mut out = String::new();
    let _ = writeln!(out, "---");
    let _ = writeln!(out, "title: \"{} TypeScript API\"", names.product_full);
    let _ = writeln!(out, "---\n");
    let _ = writeln!(out, "# `{}` TypeScript API Reference\n", names.npm);
    let _ = writeln!(
        out,
        "TypeDoc-aligned API reference for **`{}`** (`{}`).\n",
        names.npm, names.product_full
    );
    for (name, signature) in signatures {
        let slug = slug_of(name);
        let _ = writeln!(
            out,
            "## [`{name}`](../../reference/operations/{slug}.mdx)\n\n```text\n{}\n```\n",
            signature.typescript
        );
    }
    out
}

fn render_py_api(product: Product, signatures: &BTreeMap<&str, SdkSignatures>) -> String {
    let names = product.names();
    let mut out = String::new();
    let _ = writeln!(out, "---");
    let _ = writeln!(out, "title: \"{} Python API\"", names.product_full);
    let _ = writeln!(out, "---\n");
    let _ = writeln!(out, "# `{}` Python API Reference\n", names.import);
    let _ = writeln!(
        out,
        "Griffe-aligned API reference for **`{}`** (package `{}`).\n",
        names.import, names.executable
    );
    for (name, signature) in signatures {
        let slug = slug_of(name);
        let _ = writeln!(
            out,
            "## [`{name}`](../../reference/operations/{slug}.mdx)\n\n```text\n{}\n```\n",
            signature.python
        );
    }
    out
}

fn render_cli_api(
    product: Product,
    operations: &BTreeMap<String, (ProtocolProduct, &'static Operation)>,
) -> String {
    let names = product.names();
    let mut out = String::new();
    let _ = writeln!(out, "---");
    let _ = writeln!(out, "title: \"{} CLI Reference\"", names.product_full);
    let _ = writeln!(out, "---\n");
    let _ = writeln!(out, "# `{}` CLI Reference\n", names.executable);
    let _ = writeln!(
        out,
        "`clap-markdown` command reference for **`{}`** ({}).\n",
        names.executable, names.product_full
    );
    for (_, op) in operations.values() {
        if !is_cli_eligible(op) {
            continue;
        }
        let base_pascal = naming::pascal(&op.name.replace('.', "_"));
        let params = inspect_schema(op.params, &format!("{base_pascal}Params"));
        let slug = slug_of(op.name);
        let _ = writeln!(
            out,
            "## [`{}`](../../reference/operations/{slug}.mdx)\n",
            op.name
        );
        let _ = writeln!(
            out,
            "```text\n{}\n```\n",
            format_cli_signature(product, op, &params)
        );
    }
    out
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

/// Formats an inline-code Markdown table cell without HTML entity escaping,
/// escaping only table pipes (`|`).
fn code_table_cell(text: &str) -> String {
    let escaped = text.replace('|', "\\|");
    if escaped.contains('`') {
        format!("`` {escaped} ``")
    } else {
        format!("`{escaped}`")
    }
}

fn render_operation(
    section: Product,
    owner: ProtocolProduct,
    op: &Operation,
    sdk: Option<&SdkSignatures>,
) -> String {
    let base_pascal = naming::pascal(&op.name.replace('.', "_"));
    let params = inspect_schema(op.params, &format!("{base_pascal}Params"));
    let result = inspect_schema(op.result, &format!("{base_pascal}Result"));
    let field_minors = op.param_field_minors();
    let has_tabs = sdk.is_some() || is_cli_eligible(op) || is_mcp_surface_eligible(op);

    let mut out = String::new();
    let _ = writeln!(out, "---");
    let _ = writeln!(out, "title: \"{}\"", op.name);
    let _ = writeln!(out, "---\n");
    if has_tabs {
        let _ = writeln!(out, "import Tabs from \"@theme/Tabs\";");
        let _ = writeln!(out, "import TabItem from \"@theme/TabItem\";\n");
    }
    let _ = writeln!(out, "# `{}`\n", op.name);
    let _ = writeln!(
        out,
        "**Product:** {} · **Stability:** {} · **Added in:** `{}`",
        owner_title(owner),
        stability_label(op.stability),
        op.arrived_in,
    );
    if let Some(dep) = op.deprecated {
        let _ = writeln!(
            out,
            "\n:::warning[Deprecated in {}]\n{}\n:::",
            dep.since,
            mdx_escape(&dep.message()),
        );
    }
    let _ = writeln!(out, "\n{}\n", mdx_escape(op.description));

    write_surface_tabs(&mut out, section, op, &params, &result, sdk);
    write_operation_tables(&mut out, op, &params, &result, &field_minors);

    out
}

fn write_surface_tabs(
    out: &mut String,
    section: Product,
    op: &Operation,
    params: &SchemaSummary,
    result: &SchemaSummary,
    sdk: Option<&SdkSignatures>,
) {
    let _ = writeln!(out, "## Surfaces\n");
    if sdk.is_none() && !is_cli_eligible(op) && !is_mcp_surface_eligible(op) {
        let message = if is_sdk_eligible(op) {
            "The SDKs do not generate a handle member for this operation."
        } else {
            "Only a person can answer this request. It has no generated SDK method, CLI command or MCP tool."
        };
        let _ = writeln!(out, "{message}\n");
        return;
    }

    let _ = writeln!(out, "<Tabs groupId=\"surface\">");
    if let Some(signature) = sdk {
        let _ = writeln!(out, "<TabItem value=\"typescript\" label=\"TypeScript\">\n");
        let _ = writeln!(out, "```text\n{}\n```\n", signature.typescript);
        let _ = writeln!(out, "</TabItem>");

        let _ = writeln!(out, "<TabItem value=\"python\" label=\"Python\">\n");
        let _ = writeln!(out, "```text\n{}\n```\n", signature.python);
        let _ = writeln!(out, "</TabItem>");

        let _ = writeln!(out, "<TabItem value=\"rust\" label=\"Rust\">\n");
        let _ = writeln!(out, "```text\n{}\n```\n", signature.rust);
        let _ = writeln!(out, "</TabItem>");
    }

    if is_cli_eligible(op) {
        let _ = writeln!(out, "<TabItem value=\"cli\" label=\"CLI\">\n");
        let _ = writeln!(
            out,
            "```text\n{}\n```\n",
            format_cli_signature(section, op, params)
        );
        let _ = writeln!(out, "</TabItem>");
    }

    if is_mcp_surface_eligible(op) {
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
                "| `{}` | {} | {} | `{}` | {} |",
                field.name,
                code_table_cell(&field.ts_type),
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
                    "| `{}` | {} | {} | {} |",
                    field.name,
                    code_table_cell(&field.ts_type),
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

fn authority_label(authority: &Authority) -> Cow<'static, str> {
    match authority {
        Authority::Every => Cow::Borrowed("Every layer"),
        Authority::Narrowed => Cow::Borrowed("Every layer (Recipe and run may only narrow)"),
        Authority::Configuration => {
            Cow::Borrowed("Configuration layers (Operator policy, user, project)")
        }
        Authority::ConfigurationExcept(_) => {
            Cow::Borrowed("Configuration layers (Recipe and run allowed for permitted values)")
        }
        Authority::ConfigurationProjectLimited(_) => {
            Cow::Borrowed("Configuration layers (project limited to permitted values)")
        }
        Authority::OperatorPolicy => Cow::Borrowed("Operator policy only"),
        Authority::OperatorPolicyAlone => {
            Cow::Borrowed("Operator policy only (not applicable elsewhere)")
        }
        Authority::Machine => {
            Cow::Borrowed("Machine layers only (Operator policy and user configuration)")
        }
        Authority::ProjectFileAlone => Cow::Borrowed("Project configuration file only"),
        Authority::ConnectionAlone => Cow::Borrowed("Connection `settings` only"),
        Authority::NotByRecipe => Cow::Borrowed("Every layer except Recipes"),
        Authority::NotByRecipeOrModel => {
            Cow::Borrowed("Every layer except Recipes and model-acting Clients")
        }
        Authority::NotByModel => Cow::Borrowed("Every layer except model-acting Clients"),
        Authority::NotByModelRecipeAllowedBy(key) => Cow::Owned(format!(
            "Every layer except model-acting Clients (Recipes require Operator policy `{key}` = `true`)"
        )),
        Authority::HostsNarrowedByRecipeOrModel(_) => {
            Cow::Borrowed("Every layer (Recipes and model-acting Clients may only narrow hosts)")
        }
        Authority::NotWeakenedByRecipeOrModel => {
            Cow::Borrowed("Every layer (Recipes and model-acting Clients may not weaken)")
        }
        Authority::NotWeakenedByModel(_) => {
            Cow::Borrowed("Every layer (model-acting Clients may not weaken)")
        }
        Authority::Fixed => Cow::Borrowed("Fixed (built-in guarantee; no layer may change it)"),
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
        let _ = writeln!(
            out,
            "\n:::warning[Deprecated in {}]\n{}\n:::",
            dep.since,
            dep.message(),
        );
    }
    let _ = writeln!(out, "\n{}\n", setting.description);
    let _ = writeln!(out, "## Spellings\n");
    let _ = writeln!(out, "| Surface | Key |");
    let _ = writeln!(out, "| --- | --- |");
    let _ = writeln!(out, "| Canonical / CLI / MCP | `{}` |", setting.name);
    let _ = writeln!(
        out,
        "| TypeScript | `{}` |",
        naming::setting(Form::Typescript, setting.name)
    );
    let _ = writeln!(
        out,
        "| Python | `{}` |",
        naming::setting(Form::Python, setting.name)
    );
    let _ = writeln!(
        out,
        "| Rust | `{}` |\n",
        naming::setting(Form::Rust, setting.name)
    );
    let default_json = serde_json::to_string(&(setting.default)())
        .expect("invariant: catalog default serializes to JSON");
    let _ = writeln!(out, "## Default\n");
    let _ = writeln!(out, "```json\n{default_json}\n```\n");
    out
}

/// Prometheus metric name derived from an OpenTelemetry `Metric`, mirroring
/// `opentelemetry-prometheus` (ADR 0050).
fn prometheus_name(metric: &Metric) -> String {
    let mut name = metric.name.replace('.', "_");
    match metric.unit {
        "By" if !name.ends_with("_bytes") => name.push_str("_bytes"),
        "s" if !name.ends_with("_seconds") => name.push_str("_seconds"),
        _ => {}
    }
    if matches!(metric.instrument, Instrument::Counter) && !name.ends_with("_total") {
        name.push_str("_total");
    }
    name
}

fn render_metric(owner: ProtocolProduct, metric: &Metric) -> String {
    let prom_name = prometheus_name(metric);
    let mut out = String::new();
    let _ = writeln!(out, "---");
    let _ = writeln!(out, "title: \"{}\"", metric.name);
    let _ = writeln!(out, "---\n");
    let _ = writeln!(out, "# `{}`\n", metric.name);
    let _ = writeln!(
        out,
        "**Product:** {} · **Stability:** {} · **Added in:** `{}` · **Prometheus:** `{prom_name}` · **Instrument:** `{:?}` · **Unit:** `{}`",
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
            let values = goodfetch_protocol::entries::metric_label_values(label).join("`, `");
            let _ = writeln!(out, "- `{}`: `{values}`", label.name);
        }
    }
    out
}
