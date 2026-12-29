//! Canonical MCP tool projection and profile selection (ADRs 0011, 0065,
//! 0070, 0090, 0095, 0099; spec #608).
//!
//! Shared by `goodfetch-mcp` (runtime MCP server) and `xtask codegen`
//! (generated TypeScript and Python framework adapter tool tables), so every
//! agent surface exposes the exact same tool names, descriptions, input
//! schemas, operation classes, and profile membership.

use schemars::generate::SchemaSettings;
use serde_json::{Map, Value};
use thiserror::Error;

mod cycles;
mod dedup;
mod hoist;
mod nullable;
mod schema;
pub use schema::input_schema_for;

use crate::catalog::{Operation, OperationClass, OperationKind, Product, Reach, SDK_ONLY};
use crate::entries::{MODULES, operations_of};

/// Maximum length of an MCP tool name (ADR 0099, spec #608).
pub const MAX_TOOL_NAME_CHARS: usize = 39;

/// Maximum length of an MCP tool description (ADR 0065, spec #608).
pub const MAX_DESCRIPTION_CHARS: usize = 2048;

/// Parameter omitted from `run_start` and `recipe_start` input schemas on MCP
/// and Framework adapter surfaces because accepting a plugin change is a
/// granting operation (ADR 0011, ADR 0033, spec #608).
pub const OMITTED_GRANTING_PARAMS: &[(&str, &str)] = &[
    ("run.start", "accept_plugin_change"),
    ("recipe.start", "accept_plugin_change"),
];

/// Handler-bearing parameters omitted from `crawl_start`'s MCP input schema
/// because no SDK handler or Hook in code crosses MCP (ADR 0104, spec #611,
/// issue 1516).
pub const OMITTED_HANDLER_PARAMS: &[(&str, &str)] = &[
    ("crawl.start", "hooks"),
    ("crawl.start", "labels"),
    ("crawl.start", "datasets"),
    ("batch.start", "hooks"),
    ("batch.start", "labels"),
    ("batch.start", "datasets"),
];

/// Operations kept off every MCP profile and Framework adapter regardless of
/// Product (ADRs 0011, 0029, 0041, 0042, 0089, 0092, 0099, 0101, 0106;
/// specs #608 and #611).
pub const KEPT_OFF_OPERATIONS: &[&str] = &[
    // Foxhound person-only erasures and stream inputs (issue 1516)
    "run.erase",
    "dataset.erase",
    "run.add_seeds",
    // Granting operations (plugin management & index import)
    "plugin.add",
    "plugin.update",
    "plugin.remove",
    "plugin.setup",
    "plugin.index_import",
    // Limit raises
    "usage.raise",
    // Plan approvals
    "plan.accept",
    "plan.reject",
    // Page lending & raw storage/cookies
    "page.lend",
    "cdp_endpoint.close",
    "session.cookies",
    "session.add_cookies",
    "session.clear_cookies",
    "page.local_storage",
    "page.session_storage",
    // Effect journal boundaries
    "effect.open",
    "effect.close",
    // Notification subscriptions (HTTP listener & CLI only)
    "notification.subscribe",
    "notification.unsubscribe",
    "notifications.subscribe",
    "notifications.unsubscribe",
    // Account, token & step-up writes
    "account.create",
    "account.delete",
    "account.update",
    "token.create",
    "token.revoke",
    "token.rotate",
    "step_up.start",
    "step_up.verify",
    // Live view grants (#1014) and headful desktop window focus (#974)
    "live_view.grant",
    "live_view.revoke",
    "session.grant_live_view",
    "session.revoke_live_view",
    "session.focus_window",
    // Config & policy writes, certs, consent/wall/pay widening, prices
    "config.user_write",
    "config.policy_write",
    "cert.accept",
    "cert.forget",
    "certs.accept",
    "certs.forget",
    "needs_you.accept_consent_wall",
    "needs_you.accept_wall",
    "needs_you.accept_pay",
    "needs_you.allow_consent_domain",
    "needs_you.deny_wall_domain",
    "needs_you.reconcile",
    "model.set_price",
    "model.write_prices",
];

/// Why a catalog operation cannot be projected onto the MCP surface (ADRs 0065,
/// 0070, 0099; issues 1360 and 1014).
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ProjectionViolation {
    /// The projected tool name is empty, longer than [`MAX_TOOL_NAME_CHARS`],
    /// or contains characters outside `[a-z0-9_]`.
    #[error(
        "MCP tool name `{tool_name}` (from `{operation}`) must be 1..={MAX_TOOL_NAME_CHARS} chars in [a-z0-9_]"
    )]
    InvalidToolName {
        /// Canonical catalog operation name.
        operation: String,
        /// Projected MCP tool name.
        tool_name: String,
    },
    /// The catalog description is empty.
    #[error("MCP tool description for `{operation}` must not be empty")]
    EmptyDescription {
        /// Canonical catalog operation name.
        operation: String,
    },
    /// The projected description exceeds [`MAX_DESCRIPTION_CHARS`].
    #[error(
        "MCP tool description for `{operation}` is {chars} chars (max {MAX_DESCRIPTION_CHARS})"
    )]
    DescriptionTooLong {
        /// Canonical catalog operation name.
        operation: String,
        /// Character count of the projected description.
        chars: usize,
    },
    /// Live view grant entries are refused on the MCP surface (issue 1014).
    #[error("Live view grant operation `{operation}` is not allowed on the MCP surface")]
    LiveViewGrantNotAllowed {
        /// Canonical catalog operation name.
        operation: String,
    },
}

/// MCP profiles across Collie and Foxhound (specs #608 and #611).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ProfileName {
    /// Collie's default: Run lifecycle/progress/report, Session and page
    /// opening/closing, navigation and reading, locator actions, Saved
    /// identity list (and AI verbs / `ai` snapshot / `expect` as they land).
    #[default]
    Browser,
    /// `browser` plus `page_agent`.
    Agent,
    /// Runs, Run reports, `recipe_start`, `catalog_run_start`, `schedule_*`,
    /// `usage_*`, Run index reads; no page tools.
    Run,
    /// `code_mode_run` alone plus docs resources; no per-operation tools.
    Code,
    /// Every agent-surface operation of the Product.
    Full,
    /// Foxhound's default: Collie's `browser` plus code-free crawl starts,
    /// outcomes, failed requests, retries, Records, rejected/missing Records,
    /// Exports, single-seed addition and Run reports (issue 1516).
    Crawl,
    /// Foxhound's read-only data profile: Records, rejected/missing Records,
    /// Exports, `dataset_query`, and Run index / Dataset reads (issue 1516).
    Data,
}

impl ProfileName {
    /// All five Collie profiles in declaration order.
    pub const ALL: [Self; 5] = [
        Self::Browser,
        Self::Agent,
        Self::Run,
        Self::Code,
        Self::Full,
    ];

    /// All seven profiles available in Foxhound (`crawl` and `data` plus
    /// Collie's five) in declaration order.
    pub const FOXHOUND_ALL: [Self; 7] = [
        Self::Crawl,
        Self::Data,
        Self::Browser,
        Self::Agent,
        Self::Run,
        Self::Code,
        Self::Full,
    ];

    /// Every profile supported by `product`.
    #[must_use]
    pub const fn for_product(product: Product) -> &'static [Self] {
        match product {
            Product::Collie => &Self::ALL,
            Product::Foxhound => &Self::FOXHOUND_ALL,
        }
    }

    /// Default MCP profile for `product` (`browser` for Collie, `crawl` for
    /// Foxhound; ADR 0095, issues 1363 and 1516).
    #[must_use]
    pub const fn default_for(product: Product) -> Self {
        match product {
            Product::Collie => Self::Browser,
            Product::Foxhound => Self::Crawl,
        }
    }

    /// The smallest [`Product`] that carries this profile.
    #[must_use]
    pub const fn product(self) -> Product {
        match self {
            Self::Crawl | Self::Data => Product::Foxhound,
            Self::Browser | Self::Agent | Self::Run | Self::Code | Self::Full => Product::Collie,
        }
    }

    /// Its canonical wire/flag spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Browser => "browser",
            Self::Agent => "agent",
            Self::Run => "run",
            Self::Code => "code",
            Self::Full => "full",
            Self::Crawl => "crawl",
            Self::Data => "data",
        }
    }

    /// Parses a profile name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "browser" => Some(Self::Browser),
            "agent" => Some(Self::Agent),
            "run" => Some(Self::Run),
            "code" => Some(Self::Code),
            "full" => Some(Self::Full),
            "crawl" => Some(Self::Crawl),
            "data" => Some(Self::Data),
            _ => None,
        }
    }
}

/// A catalog operation projected onto its transport-neutral MCP tool spec.
#[derive(Clone, Debug)]
pub struct McpToolSpec {
    /// Projected MCP tool name (`namespace_member`).
    pub name: String,
    /// Canonical catalog operation name (`namespace.member`).
    pub operation: &'static str,
    /// Projected tool description (with deprecation prefix when deprecated).
    pub description: String,
    /// The operation's class (read, idempotent write or Effect).
    pub class: OperationClass,
    /// Whether the tool reaches external sites, search providers, or models.
    pub open_world: bool,
    /// Whether the engine cancels an in-flight call on `$/cancel`.
    pub cancellable: bool,
    /// The Duration setting key governing this call's own wait timeout (for
    /// example `"timeout.navigation"`), or `None` when the operation takes no
    /// call-wait timeout or is a Run-lifetime opener (`OperationKind::Opener`,
    /// ADR 0080).
    pub timeout_setting: Option<&'static str>,
    /// The tool's JSON Schema object (`"type": "object"`).
    pub input_schema: Map<String, Value>,
}

impl McpToolSpec {
    /// Whether the tool is read-only.
    #[must_use]
    pub const fn read_only(&self) -> bool {
        matches!(self.class, OperationClass::Read)
    }

    /// Whether the tool is destructive (Effects).
    #[must_use]
    pub const fn destructive(&self) -> bool {
        matches!(self.class, OperationClass::Effect)
    }

    /// Whether the tool is idempotent (idempotent writes).
    #[must_use]
    pub const fn idempotent(&self) -> bool {
        matches!(self.class, OperationClass::IdempotentWrite)
    }
}

/// Whether `canonical_name` is a Live view grant entry refused on agent
/// surfaces (issue 1014, ADR 0070).
#[must_use]
pub fn is_live_view_grant(canonical_name: &str) -> bool {
    canonical_name.starts_with("live_view.")
        || matches!(
            canonical_name,
            "session.grant_live_view" | "session.revoke_live_view"
        )
}

/// Converts a canonical catalog operation name (`namespace.member`) to its MCP
/// tool name (`namespace_member`).
#[must_use]
pub fn tool_name(canonical: &str) -> String {
    canonical.replace('.', "_")
}

/// Whether `name` satisfies the MCP tool-name rule: non-empty, at most
/// [`MAX_TOOL_NAME_CHARS`] characters, and every character in `[a-z0-9_]`.
#[must_use]
pub fn is_valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= MAX_TOOL_NAME_CHARS
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

/// Validates that `operation` obeys every MCP projection rule: tool name in
/// `[a-z0-9_]` of at most [`MAX_TOOL_NAME_CHARS`] characters, non-empty
/// description of at most [`MAX_DESCRIPTION_CHARS`] characters, and never a
/// Live view grant entry (ADRs 0065, 0070, 0099; issues 1360 and 1014).
///
/// # Errors
///
/// Returns a [`ProjectionViolation`] naming the rule `operation` breaks.
pub fn validate_operation(operation: &Operation) -> Result<(), ProjectionViolation> {
    if is_live_view_grant(operation.name) {
        return Err(ProjectionViolation::LiveViewGrantNotAllowed {
            operation: operation.name.to_owned(),
        });
    }
    let name = tool_name(operation.name);
    if !is_valid_tool_name(&name) {
        return Err(ProjectionViolation::InvalidToolName {
            operation: operation.name.to_owned(),
            tool_name: name,
        });
    }
    let description = description_for(operation);
    let chars = description.chars().count();
    if chars == 0 {
        return Err(ProjectionViolation::EmptyDescription {
            operation: operation.name.to_owned(),
        });
    }
    if chars > MAX_DESCRIPTION_CHARS {
        return Err(ProjectionViolation::DescriptionTooLong {
            operation: operation.name.to_owned(),
            chars,
        });
    }
    Ok(())
}

/// Whether `operation` reaches a site, a search provider or a model, so its
/// MCP `openWorldHint` annotation is `true` (spec #608).
#[must_use]
pub fn is_open_world(operation: &Operation) -> bool {
    let name = operation.name;
    let namespace = name.split('.').next().unwrap_or_default();
    if matches!(namespace, "search" | "fetch" | "crawl" | "model") {
        return true;
    }
    if namespace == "sink" && name != "sink.list" {
        return true;
    }
    if name == "run.research"
        || name == "catalog_run.start"
        || name == "recipe.start"
        || name == "batch.start"
        || name == "batch.retry"
    {
        return true;
    }
    if namespace == "page" {
        return matches!(
            name,
            "page.goto"
                | "page.reload"
                | "page.go_back"
                | "page.go_forward"
                | "page.click"
                | "page.fill"
                | "page.press"
                | "page.type"
                | "page.check"
                | "page.uncheck"
                | "page.select_option"
                | "page.hover"
                | "page.focus"
                | "page.evaluate"
                | "page.act"
                | "page.observe"
                | "page.extract"
                | "page.agent"
                | "page.invoke_site_tool"
                | "page.site_tools"
                | "page.cancel_site_tool"
                | "page.wait_for_navigation"
                | "page.wait_for_response"
                | "page.wait_for_request"
        );
    }
    if namespace == "locator" {
        return operation.class == OperationClass::Effect;
    }
    false
}

/// Builds the MCP tool description from the catalog operation's one text,
/// prepending the standard deprecation line when deprecated (ADR 0099, #1360).
#[must_use]
pub fn description_for(operation: &Operation) -> String {
    match &operation.deprecated {
        Some(deprecation) => {
            let major = deprecation.earliest_removal.major;
            let prefix = match deprecation.replacement {
                Some(replacement) => {
                    format!(
                        "Deprecated: use `{}`, removed in {major}",
                        tool_name(replacement)
                    )
                }
                None => format!("Deprecated: removed in {major}"),
            };
            format!("{prefix}. {}", operation.description.trim())
        }
        None => operation.description.trim().to_owned(),
    }
}

/// Whether `operation` is eligible to appear on any MCP profile or adapter.
#[must_use]
pub fn is_mcp_eligible(operation: &Operation) -> bool {
    if operation.reach != Reach::AllSurfaces {
        return false;
    }
    if SDK_ONLY.contains(&operation.name)
        || KEPT_OFF_OPERATIONS.contains(&operation.name)
        || is_live_view_grant(operation.name)
    {
        return false;
    }
    operation.name == "run.records"
        || matches!(
            operation.kind,
            OperationKind::RoundTrip
                | OperationKind::Query
                | OperationKind::Opener
                | OperationKind::Followed
        )
}

/// Whether `operation` belongs to Collie's `browser` profile.
#[must_use]
fn in_browser_profile(operation: &Operation) -> bool {
    let name = operation.name;
    let namespace = name.split('.').next().unwrap_or_default();
    match namespace {
        "run" => matches!(
            name,
            "run.start"
                | "run.finish"
                | "run.stop"
                | "run.progress"
                | "run.report"
                | "run.new_session"
        ),
        "session" => matches!(name, "session.close" | "session.new_page" | "session.pages"),
        "page" => {
            name != "page.agent"
                && name != "page.site_tools"
                && name != "page.invoke_site_tool"
                && name != "page.cancel_site_tool"
        }
        "locator" | "expect" => true,
        "identity" | "identities" => name
            .split_once('.')
            .is_some_and(|(_, member)| member == "list"),
        "success_check" => name == "success_check.evaluate",
        _ => false,
    }
}

/// Whether `operation` belongs to Collie's `run` profile (no page tools).
#[must_use]
fn in_run_profile(operation: &Operation) -> bool {
    let name = operation.name;
    let namespace = name.split('.').next().unwrap_or_default();
    matches!(
        namespace,
        "run" | "runs" | "recipe" | "catalog_run" | "schedule" | "usage"
    ) && name != "run.new_session"
        && name != "run.new_page"
        && name != "run.research"
}

/// Whether `operation` belongs to Foxhound's `crawl` profile (spec #611,
/// issue 1516): Collie's `browser` plus code-free crawl starts, outcomes,
/// failed requests, retries, Records, rejected Records, Exports,
/// single-seed addition and Run reports.
#[must_use]
fn in_crawl_profile(operation: &Operation) -> bool {
    in_browser_profile(operation)
        || matches!(
            operation.name,
            "crawl.start"
                | "crawl.read"
                | "crawl.map"
                | "run.outcomes"
                | "run.failed_requests"
                | "run.retry_failed"
                | "run.records"
                | "run.rejected_records"
                | "run.export"
                | "run.export_static"
                | "run.add_seed"
                | "run.report"
        )
}

/// Whether `operation` belongs to Foxhound's read-only `data` profile (spec
/// #611, issue 1516): Records, rejected Records, Exports,
/// `dataset.query`, and the Run index and Dataset reads that find a Run.
#[must_use]
fn in_data_profile(operation: &Operation) -> bool {
    matches!(
        operation.name,
        "run.records"
            | "run.rejected_records"
            | "run.export"
            | "run.export_static"
            | "dataset.query"
            | "run.list"
            | "run.report"
            | "dataset.list"
            | "dataset.page"
            | "dataset.search"
            | "record.search"
    )
}

/// Returns the Duration setting key governing `operation`'s own call-wait
/// timeout, or `None` when the operation takes no call-wait timeout or is a
/// Run-lifetime opener (`OperationKind::Opener`, ADR 0080).
#[must_use]
pub fn timeout_setting_for(operation: &Operation) -> Option<&'static str> {
    if operation.kind == OperationKind::Opener {
        return None;
    }
    let mut generator = SchemaSettings::draft2020_12().into_generator();
    let root = (operation.params)(&mut generator).to_value();
    let defs = generator.definitions();
    let object = root.as_object().and_then(|map| {
        map.get("$ref")
            .and_then(Value::as_str)
            .and_then(|reference| reference.strip_prefix("#/$defs/"))
            .and_then(|def_name| defs.get(def_name))
            .and_then(Value::as_object)
            .or(Some(map))
    })?;
    let setting = object
        .get("properties")
        .and_then(Value::as_object)?
        .get("timeout")
        .and_then(Value::as_object)?
        .get("setting")
        .and_then(Value::as_str)?;
    MODULES
        .into_iter()
        .flat_map(|entries| entries.settings)
        .find(|entry| entry.name == setting)
        .map(|entry| entry.name)
}

/// Projects a single catalog [`Operation`] onto its [`McpToolSpec`].
#[must_use]
pub fn project_operation(operation: &'static Operation) -> McpToolSpec {
    McpToolSpec {
        name: tool_name(operation.name),
        operation: operation.name,
        description: description_for(operation),
        class: operation.class,
        open_world: is_open_world(operation),
        cancellable: operation.cancellable,
        timeout_setting: timeout_setting_for(operation),
        input_schema: input_schema_for(operation),
    }
}

/// Returns the sorted catalog operations selected by `profile` for `product`.
#[must_use]
pub fn profile_operations(product: Product, profile: ProfileName) -> Vec<&'static Operation> {
    if !product.contains(profile.product()) {
        return Vec::new();
    }
    let catalog_product = match profile {
        ProfileName::Full | ProfileName::Crawl | ProfileName::Data => product,
        ProfileName::Browser | ProfileName::Agent | ProfileName::Run | ProfileName::Code => {
            Product::Collie
        }
    };
    let mut ops: Vec<&'static Operation> = operations_of(catalog_product)
        .filter(|op| is_mcp_eligible(op))
        .filter(|op| match profile {
            ProfileName::Browser => in_browser_profile(op),
            ProfileName::Agent => in_browser_profile(op) || op.name == "page.agent",
            ProfileName::Run => in_run_profile(op),
            ProfileName::Code => false,
            ProfileName::Full => true,
            ProfileName::Crawl => in_crawl_profile(op),
            ProfileName::Data => in_data_profile(op),
        })
        .collect();
    ops.sort_by_key(|op| tool_name(op.name));
    ops
}

/// Returns the projected [`McpToolSpec`] list for `profile` and `product`,
/// sorted by MCP tool name.
#[must_use]
pub fn profile_tools(product: Product, profile: ProfileName) -> Vec<McpToolSpec> {
    profile_operations(product, profile)
        .into_iter()
        .map(project_operation)
        .collect()
}

/// Returns the operations exposed to Code mode globals for `(product, profile)`:
/// the `code` profile exposes every agent-surface operation of `product` (`full`),
/// while `--code-mode` on any other profile trims declarations strictly to that
/// profile's operations (ADRs 0011, 0051; issues 1375 and 1516).
#[must_use]
pub fn code_mode_operations(product: Product, profile: ProfileName) -> Vec<&'static Operation> {
    let effective = match profile {
        ProfileName::Code => ProfileName::Full,
        other => other,
    };
    profile_operations(product, effective)
}

/// Generates TypeScript ambient declarations (`goodfetch://code-mode/declarations`)
/// trimmed strictly to the active profile's allowed operations, excluding every
/// kept-off, person-only and granting operation (ADRs 0011, 0051; issue 1516).
#[must_use]
pub fn code_mode_declarations(product: Product, profile: ProfileName) -> String {
    use std::collections::BTreeMap;
    use std::fmt::Write as _;

    let ops = code_mode_operations(product, profile);
    let mut by_namespace: BTreeMap<&str, Vec<&'static Operation>> = BTreeMap::new();
    for op in ops {
        let (ns, _) = op.name.split_once('.').unwrap_or(("goodfetch", op.name));
        by_namespace.entry(ns).or_default().push(op);
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "// Generated Code mode declarations for `{}` (profile: `{}`).",
        product.executable_name(),
        profile.as_str()
    );
    let _ = writeln!(
        out,
        "// Only operations permitted by this profile are declared."
    );
    let _ = writeln!(out, "declare const goodfetch: {{");
    for (ns, members) in by_namespace {
        let ts_ns = crate::naming::camel(ns);
        let _ = writeln!(out, "  readonly {ts_ns}: {{");
        for op in members {
            let member = op.name.split_once('.').map_or(op.name, |(_, m)| m);
            let ts_member = crate::naming::camel(member);
            let _ = writeln!(
                out,
                "    /** Catalog operation `{}` (`{}`). */",
                op.name,
                tool_name(op.name)
            );
            let _ = writeln!(
                out,
                "    {ts_member}(params?: Record<string, unknown>): Promise<unknown>;"
            );
        }
        let _ = writeln!(out, "  }};");
    }
    let _ = writeln!(out, "}};");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find_operation(name: &str) -> &'static Operation {
        operations_of(Product::Foxhound)
            .find(|op| op.name == name)
            .unwrap_or_else(|| panic!("missing catalog operation `{name}`"))
    }

    #[test]
    fn run_lifetime_openers_omit_timeout_setting_while_call_timeouts_resolve() {
        for opener in [
            "run.start",
            "recipe.start",
            "catalog_run.start",
            "crawl.start",
        ] {
            let op = find_operation(opener);
            assert_eq!(op.kind, OperationKind::Opener, "{opener} must be an opener");
            assert_eq!(
                project_operation(op).timeout_setting,
                None,
                "Run-lifetime opener `{opener}` must not project a call-wait timeout_setting"
            );
        }

        assert_eq!(
            project_operation(find_operation("run.finish")).timeout_setting,
            Some("timeout.run")
        );
        assert_eq!(
            project_operation(find_operation("page.goto")).timeout_setting,
            Some("timeout.navigation")
        );
        assert_eq!(
            project_operation(find_operation("engine.info")).timeout_setting,
            None
        );

        // Every non-opener operation declaring `properties.timeout.setting` resolves cleanly.
        for op in operations_of(Product::Foxhound) {
            let mut generator = SchemaSettings::draft2020_12().into_generator();
            let root = (op.params)(&mut generator).to_value();
            let defs = generator.definitions();
            let object = root.as_object().and_then(|map| {
                map.get("$ref")
                    .and_then(Value::as_str)
                    .and_then(|reference| reference.strip_prefix("#/$defs/"))
                    .and_then(|def_name| defs.get(def_name))
                    .and_then(Value::as_object)
                    .or(Some(map))
            });
            let declared = object
                .and_then(|obj| obj.get("properties"))
                .and_then(Value::as_object)
                .and_then(|props| props.get("timeout"))
                .and_then(Value::as_object)
                .and_then(|timeout| timeout.get("setting"))
                .and_then(Value::as_str);

            let projected = project_operation(op).timeout_setting;
            if op.kind == OperationKind::Opener {
                assert_eq!(
                    projected, None,
                    "opener `{}` must have no timeout_setting",
                    op.name
                );
            } else {
                assert_eq!(
                    projected, declared,
                    "operation `{}` timeout_setting mismatch",
                    op.name
                );
            }
        }
    }

    #[test]
    fn no_person_only_operation_is_mcp_eligible_or_projected() {
        for op in operations_of(Product::Foxhound) {
            if op.reach == Reach::PersonOnly {
                assert!(
                    !is_mcp_eligible(op),
                    "Reach::PersonOnly operation `{}` must never be MCP/adapter-eligible",
                    op.name
                );
            }
        }
        for profile in ProfileName::ALL {
            for op in profile_operations(Product::Collie, profile) {
                assert_ne!(
                    op.reach,
                    Reach::PersonOnly,
                    "Collie MCP profile `{profile:?}` must not include person-only operation `{}`",
                    op.name
                );
            }
        }
        for profile in ProfileName::FOXHOUND_ALL {
            for op in profile_operations(Product::Foxhound, profile) {
                assert_ne!(
                    op.reach,
                    Reach::PersonOnly,
                    "Foxhound MCP profile `{profile:?}` must not include person-only operation `{}`",
                    op.name
                );
            }
        }
    }

    fn assert_lending_op_kept_off(name: &str) {
        assert!(
            SDK_ONLY.contains(&name),
            "`{name}` must remain in `SDK_ONLY`"
        );
        assert!(
            KEPT_OFF_OPERATIONS.contains(&name),
            "`{name}` must remain in `KEPT_OFF_OPERATIONS`"
        );
        let op = find_operation(name);
        assert_eq!(
            op.reach,
            Reach::SdkOnly,
            "`{name}` must be `Reach::SdkOnly`"
        );
        assert!(!is_mcp_eligible(op), "`{name}` must not be MCP-eligible");

        let widened = Operation {
            reach: Reach::AllSurfaces,
            ..*op
        };
        assert!(
            !is_mcp_eligible(&widened),
            "`{name}` must stay refused by MCP/adapter projection even if marked `AllSurfaces`"
        );
    }

    fn assert_product_profiles_exclude_lending(product: Product) {
        for &profile in ProfileName::for_product(product) {
            for op in profile_operations(product, profile) {
                assert!(
                    op.name != "page.lend" && op.name != "cdp_endpoint.close",
                    "{product:?} profile `{profile:?}` must not expose `{}`",
                    op.name
                );
            }
            for op in code_mode_operations(product, profile) {
                assert!(
                    op.name != "page.lend" && op.name != "cdp_endpoint.close",
                    "{product:?} Code mode `{profile:?}` must not expose `{}`",
                    op.name
                );
            }
            let declarations = code_mode_declarations(product, profile);
            assert!(
                !declarations.contains("page.lend")
                    && !declarations.contains("page_lend")
                    && !declarations.contains("cdp_endpoint.close")
                    && !declarations.contains("cdp_endpoint_close"),
                "{product:?} Code mode declarations `{profile:?}` must not mention page.lend or cdp_endpoint.close"
            );
        }
    }

    /// Lending (`page.lend` and `cdp_endpoint.close`) is SDK-only and must
    /// never appear on any MCP profile, Framework adapter tool table, or
    /// Code mode declaration — even if its catalog `reach` were widened to
    /// `AllSurfaces` (ADR 0089, #1323).
    ///
    /// Covers: `story:11-147`
    #[test]
    fn page_lend_and_cdp_endpoint_close_are_excluded_from_mcp_profiles_adapters_and_code_mode() {
        assert_lending_op_kept_off("page.lend");
        assert_lending_op_kept_off("cdp_endpoint.close");
        assert_product_profiles_exclude_lending(Product::Collie);
        assert_product_profiles_exclude_lending(Product::Foxhound);
    }
}
