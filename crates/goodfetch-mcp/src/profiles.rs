//! MCP tool profiles (ADRs 0011, 0090, 0095, 0099; specs #608 and #611):
//! each profile selects a deterministic set of catalog operations, with
//! Collie's profiles identical in Collie and Foxhound executables and
//! Foxhound adding `crawl` (its default) and `data`. Granting, person-only and
//! SDK-only operations are kept off every profile.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_protocol::catalog::{Operation, OperationClass, Product};
pub use goodfetch_protocol::mcp_projection::{
    KEPT_OFF_OPERATIONS, OMITTED_HANDLER_PARAMS, ProfileName, code_mode_declarations,
    code_mode_operations, is_mcp_eligible, profile_operations,
};
use rmcp::model::{Tool, ToolAnnotations};
use serde_json::{Map, Value, json};

use crate::continuation::{ContinuationPolicy, policy_for_operation};
use crate::projection::{ProjectedTool, project_operation};

/// MCP tool name for Code mode execution (ADRs 0011, 0051; issues 1375 and 1516).
pub const CODE_MODE_TOOL_NAME: &str = "code_mode_run";

/// Engine operation name for Code mode execution.
pub const CODE_MODE_OPERATION: &str = "code_mode.run";

/// MCP tool name for reading progress and output of a continued call (#4834).
pub const CONTINUATION_READ_TOOL_NAME: &str = "continuation_read";

/// MCP tool name for explicitly cancelling a continued call (#4834).
pub const CONTINUATION_CANCEL_TOOL_NAME: &str = "continuation_cancel";

/// Synthetic operation name for `continuation_read`.
pub const CONTINUATION_READ_OPERATION: &str = "mcp.continuation.read";

/// Synthetic operation name for `continuation_cancel`.
pub const CONTINUATION_CANCEL_OPERATION: &str = "mcp.continuation.cancel";

/// A resolved MCP profile ready to serve `tools/list` and dispatch calls.
#[derive(Clone, Debug)]
pub struct ResolvedProfile {
    /// The profile's name (e.g. `"browser"` or `"crawl"`).
    pub name: String,
    /// Projected tools sorted by tool name for deterministic snapshots.
    tools: Vec<ProjectedTool>,
    /// Pre-built MCP tool descriptors cached in sorted order so `list_tools`
    /// serves a shared slice instead of cloning every `Tool` on every request.
    cached_tools: Arc<[Tool]>,
    /// Lookup from MCP tool name to index in `tools`.
    index: BTreeMap<String, usize>,
    /// Catalog operation names permitted to `code_mode_run` when `--code-mode`
    /// is enabled (trimmed strictly to the active profile, or `full` for `code`).
    code_mode_allowed: Option<Vec<&'static str>>,
    /// MCP tool names eligible for call continuation when `mcp.continuation.enabled`
    /// is `true` (`None` when continuation is disabled -> zero added tools/bytes).
    continuation_eligible_tools: Option<Vec<String>>,
}

impl ResolvedProfile {
    /// Builds a profile for `product`.
    #[must_use]
    pub fn for_product(product: Product, profile: ProfileName) -> Self {
        let ops = profile_operations(product, profile);
        Self::from_operations(profile.as_str().to_owned(), ops)
    }

    /// Enables `--code-mode` on this resolved profile, adding `code_mode_run`
    /// with its allowed catalog operations trimmed strictly to `(product, profile)`
    /// (ADRs 0011, 0051; issue 1516).
    #[must_use]
    pub fn with_code_mode(mut self, product: Product, profile: ProfileName) -> Self {
        let allowed: Vec<&'static str> = code_mode_operations(product, profile)
            .into_iter()
            .map(|op| op.name)
            .collect();
        self.code_mode_allowed = Some(allowed);
        if !self.index.contains_key(CODE_MODE_TOOL_NAME) {
            self.tools.push(code_mode_projected_tool());
            self.tools.sort_by(|a, b| a.tool.name.cmp(&b.tool.name));
            self.cached_tools = self
                .tools
                .iter()
                .map(|projected| projected.tool.clone())
                .collect();
            self.index = self
                .tools
                .iter()
                .enumerate()
                .map(|(i, projected)| (projected.tool.name.to_string(), i))
                .collect();
        }
        self
    }

    /// Enables MCP call continuation on this profile (`mcp.continuation.enabled = true`):
    /// attaches a compact optional `continuation` property to eligible bounded
    /// non-Run tools and exposes `continuation_read` and `continuation_cancel`
    /// when at least one eligible tool is present (spec #4770, issue 4834).
    ///
    /// Leaves profiles with zero eligible tools (such as `run` or `data`)
    /// untouched.
    #[must_use]
    pub fn with_continuation(mut self) -> Self {
        let mut eligible = Vec::new();
        let continuation_prop = continuation_opt_in_schema();

        for projected in &mut self.tools {
            if matches!(
                policy_for_operation(projected.operation, projected.timeout_setting),
                ContinuationPolicy::BoundedOperation { .. }
            ) {
                let mut schema = (*projected.tool.input_schema).clone();
                if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
                    props.insert("continuation".to_owned(), continuation_prop.clone());
                }
                projected.tool.input_schema = Arc::new(schema);
                eligible.push(projected.tool.name.to_string());
            }
        }

        if eligible.is_empty() {
            return self;
        }

        if !self.index.contains_key(CONTINUATION_READ_TOOL_NAME) {
            self.tools.push(continuation_read_projected_tool());
        }
        if !self.index.contains_key(CONTINUATION_CANCEL_TOOL_NAME) {
            self.tools.push(continuation_cancel_projected_tool());
        }
        self.tools.sort_by(|a, b| a.tool.name.cmp(&b.tool.name));
        self.cached_tools = self
            .tools
            .iter()
            .map(|projected| projected.tool.clone())
            .collect();
        self.index = self
            .tools
            .iter()
            .enumerate()
            .map(|(i, projected)| (projected.tool.name.to_string(), i))
            .collect();
        self.continuation_eligible_tools = Some(eligible);
        self
    }

    /// Builds a profile from an explicit list of operations (used by fixture
    /// servers or custom test profiles).
    #[must_use]
    pub fn from_operations(name: String, operations: Vec<&'static Operation>) -> Self {
        let mut tools: Vec<ProjectedTool> = operations.into_iter().map(project_operation).collect();
        tools.sort_by(|a, b| a.tool.name.cmp(&b.tool.name));
        let cached_tools: Arc<[Tool]> = tools
            .iter()
            .map(|projected| projected.tool.clone())
            .collect();
        let index = tools
            .iter()
            .enumerate()
            .map(|(i, projected)| (projected.tool.name.to_string(), i))
            .collect();
        Self {
            name,
            tools,
            cached_tools,
            index,
            code_mode_allowed: None,
            continuation_eligible_tools: None,
        }
    }

    /// Returns the catalog operation names permitted to `code_mode_run` when
    /// Code mode is enabled on this profile.
    #[must_use]
    pub fn code_mode_allowed_operations(&self) -> Option<&[&'static str]> {
        self.code_mode_allowed.as_deref()
    }

    /// Returns the MCP tool names eligible for call continuation when enabled
    /// on this profile.
    #[must_use]
    pub fn continuation_eligible_tools(&self) -> Option<&[String]> {
        self.continuation_eligible_tools.as_deref()
    }

    /// Returns the cached shared MCP tool descriptors exposed by this profile
    /// in sorted order without cloning every [`Tool`] per call.
    #[must_use]
    pub fn list_tools(&self) -> Arc<[Tool]> {
        Arc::clone(&self.cached_tools)
    }

    /// Looks up a projected tool by its MCP tool name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&ProjectedTool> {
        self.index.get(name).map(|&idx| &self.tools[idx])
    }
}

fn code_mode_projected_tool() -> ProjectedTool {
    let schema: Map<String, Value> = serde_json::from_value(json!({
        "type": "object",
        "properties": {
            "run_id": {
                "type": "string",
                "description": "The Run ID to execute the program against."
            },
            "program": {
                "type": "string",
                "description": "JavaScript or TypeScript async body calling only the operations declared in `goodfetch://code-mode/declarations`."
            },
            "timeout": {
                "type": "integer",
                "minimum": 1,
                "description": "Optional execution timeout in milliseconds."
            }
        },
        "required": ["run_id", "program"],
        "additionalProperties": false
    }))
    .expect("invariant: code_mode_run schema is a JSON object");

    let annotations = ToolAnnotations::new()
        .read_only(false)
        .destructive(true)
        .idempotent(false)
        .open_world(true);

    let tool = Tool::new(
        Cow::Borrowed(CODE_MODE_TOOL_NAME),
        Cow::Borrowed(
            "Runs a JavaScript or TypeScript program inside the Script sandbox using the profile-trimmed API declared in `goodfetch://code-mode/declarations`.",
        ),
        Arc::new(schema),
    )
    .with_annotations(annotations);

    ProjectedTool {
        operation: CODE_MODE_OPERATION,
        class: OperationClass::Effect,
        cancellable: true,
        // Synthetic MCP tool without a catalog `timeout.*` key; optional
        // `timeout` passes through untouched to `code_mode.run`.
        timeout_setting: None,
        tool,
    }
}

fn continuation_opt_in_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "wait_ms": { "type": "integer", "minimum": 0 },
            "max_bytes": { "type": "integer", "minimum": 1 }
        },
        "required": ["wait_ms"],
        "additionalProperties": false
    })
}

fn continuation_read_projected_tool() -> ProjectedTool {
    let schema: Map<String, Value> = serde_json::from_value(json!({
        "type": "object",
        "properties": {
            "continuation_id": { "type": "string", "minLength": 1 },
            "cursor": { "type": "integer", "minimum": 0 },
            "wait_ms": { "type": "integer", "minimum": 0 },
            "max_bytes": { "type": "integer", "minimum": 1 }
        },
        "required": ["continuation_id"],
        "additionalProperties": false
    }))
    .expect("invariant: continuation_read schema is a JSON object");

    let annotations = ToolAnnotations::new().read_only(true).open_world(false);
    let tool = Tool::new(
        Cow::Borrowed(CONTINUATION_READ_TOOL_NAME),
        Cow::Borrowed(
            "Reads bounded progress or terminal output of a continued MCP call idempotently from `cursor` without re-invoking it or extending its fixed expiry.",
        ),
        Arc::new(schema),
    )
    .with_annotations(annotations);

    ProjectedTool {
        operation: CONTINUATION_READ_OPERATION,
        class: OperationClass::Read,
        cancellable: true,
        timeout_setting: None,
        tool,
    }
}

fn continuation_cancel_projected_tool() -> ProjectedTool {
    let schema: Map<String, Value> = serde_json::from_value(json!({
        "type": "object",
        "properties": {
            "continuation_id": { "type": "string", "minLength": 1 },
            "wait_ms": { "type": "integer", "minimum": 0 }
        },
        "required": ["continuation_id"],
        "additionalProperties": false
    }))
    .expect("invariant: continuation_cancel schema is a JSON object");

    let annotations = ToolAnnotations::new()
        .read_only(false)
        .destructive(false)
        .idempotent(true)
        .open_world(false);
    let tool = Tool::new(
        Cow::Borrowed(CONTINUATION_CANCEL_TOOL_NAME),
        Cow::Borrowed(
            "Explicitly cancels a continued MCP call and reports confirmed cancellation, prior completion, or uncertain Effect state.",
        ),
        Arc::new(schema),
    )
    .with_annotations(annotations);

    ProjectedTool {
        operation: CONTINUATION_CANCEL_OPERATION,
        class: OperationClass::IdempotentWrite,
        cancellable: true,
        timeout_setting: None,
        tool,
    }
}
