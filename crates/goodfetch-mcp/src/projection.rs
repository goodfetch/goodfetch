//! Projects Goodfetch catalog operations onto MCP tools, annotations,
//! input schemas and tool results (ADRs 0011, 0065, 0070, 0099; spec #608).
//!
//! Pure projection rules live in `goodfetch_protocol::mcp_projection` so the
//! MCP server and generated framework adapters share one canonical definition.

use std::borrow::Cow;
use std::sync::Arc;

use goodfetch_protocol::catalog::{ErrorGroup, Operation, OperationClass};
use goodfetch_protocol::cli::CommandError;
use goodfetch_protocol::jsonrpc::{ErrorObject, ProtocolFailure};
pub use goodfetch_protocol::mcp_projection::{
    MAX_DESCRIPTION_CHARS, MAX_TOOL_NAME_CHARS, ProjectionViolation, description_for,
    is_live_view_grant, is_open_world, is_valid_tool_name, tool_name, validate_operation,
};
use rmcp::model::{
    CallToolResult, ContentBlock, JsonObject, ListToolsResult, Tool, ToolAnnotations,
};
use serde_json::{Map, Value};

/// Compact JSON wire serialization of a `tools/list` response for `tools`
/// (ADR 0065, ADR 0071, #1360, #4708).
#[must_use]
pub fn tools_list_wire_json(tools: &[Tool]) -> String {
    let payload = ListToolsResult::with_all_items(tools.to_vec());
    serde_json::to_string(&payload).expect("invariant: ListToolsResult serializes")
}

/// Compact JSON wire byte count of a `tools/list` response for `tools`
/// (ADR 0065, ADR 0071, issue 1360).
#[must_use]
pub fn tools_list_wire_bytes(tools: &[Tool]) -> usize {
    tools_list_wire_json(tools).len()
}

/// Compact JSON wire byte count of a `tools/call` [`CallToolResult`]
/// (ADR 0065, ADR 0071, issue 1360).
#[must_use]
pub fn tool_result_wire_bytes(result: &CallToolResult) -> usize {
    serde_json::to_vec(result)
        .expect("invariant: CallToolResult serializes")
        .len()
}

/// An operation projected onto an MCP [`Tool`].
#[derive(Clone, Debug)]
pub struct ProjectedTool {
    /// Canonical catalog operation name, e.g. `run.start`.
    pub operation: &'static str,
    /// The operation's class (read, idempotent write or Effect).
    pub class: OperationClass,
    /// Whether the engine cancels an in-flight call on `$/cancel`.
    pub cancellable: bool,
    /// The MCP tool definition exposed by `tools/list`.
    pub tool: Tool,
}

/// Builds MCP [`ToolAnnotations`] from an operation's class and open-world rule.
#[must_use]
pub fn annotations_for(operation: &Operation) -> ToolAnnotations {
    let open_world = is_open_world(operation);
    match operation.class {
        OperationClass::Read => ToolAnnotations::new()
            .read_only(true)
            .open_world(open_world),
        OperationClass::IdempotentWrite => ToolAnnotations::new()
            .read_only(false)
            .destructive(false)
            .idempotent(true)
            .open_world(open_world),
        OperationClass::Effect => ToolAnnotations::new()
            .read_only(false)
            .destructive(true)
            .idempotent(false)
            .open_world(open_world),
    }
}

/// Builds the JSON Schema object for an operation's `inputSchema`.
#[must_use]
pub fn input_schema_for(operation: &Operation) -> Arc<JsonObject> {
    Arc::new(goodfetch_protocol::mcp_projection::input_schema_for(
        operation,
    ))
}

/// Projects a single catalog [`Operation`] onto an MCP [`ProjectedTool`].
#[must_use]
pub fn project_operation(operation: &'static Operation) -> ProjectedTool {
    let spec = goodfetch_protocol::mcp_projection::project_operation(operation);
    let annotations = annotations_for(operation);
    let tool = Tool::new(
        Cow::Owned(spec.name),
        Cow::Owned(spec.description),
        Arc::new(spec.input_schema),
    )
    .with_annotations(annotations);

    ProjectedTool {
        operation: spec.operation,
        class: spec.class,
        cancellable: spec.cancellable,
        tool,
    }
}

/// Determines the [`ErrorGroup`] of a JSON-RPC [`ErrorObject`] using the same
/// rule as the CLI (ADR 0069, ADR 0079).
#[must_use]
pub fn error_group(error: &ErrorObject) -> ErrorGroup {
    ErrorGroup::ALL
        .into_iter()
        .find(|group| group.json_rpc_class() == error.code)
        .or_else(|| {
            ProtocolFailure::ALL
                .into_iter()
                .find(|failure| failure.name() == error.data.code)
                .map(ProtocolFailure::group)
        })
        .unwrap_or(ErrorGroup::Internal)
}

/// Converts a JSON-RPC [`ErrorObject`] into the CLI's [`CommandError`] object.
#[must_use]
pub fn command_error(error: &ErrorObject, operation: Option<&str>) -> CommandError {
    CommandError {
        code: error.data.code.clone(),
        group: error_group(error),
        retryable: error.data.retryable,
        message: error.message.clone(),
        operation: operation.map(str::to_owned),
        details: error.data.details.clone(),
    }
}

/// Formats an engine [`ErrorObject`] as an MCP [`CallToolResult`] with
/// `isError: true`, `structuredContent` carrying the CLI's [`CommandError`],
/// and `fix` first in the text block when present (ADR 0070, #1359).
#[must_use]
pub fn error_tool_result(error: &ErrorObject, operation: Option<&str>) -> CallToolResult {
    let command_err = command_error(error, operation);
    let structured =
        serde_json::to_value(&command_err).expect("invariant: CommandError serializes");
    let json_text = serde_json::to_string(&structured).expect("invariant: JSON value serializes");
    let text = match command_err.details.get("fix").and_then(Value::as_str) {
        Some(fix) if !fix.is_empty() => format!("{fix}\n{json_text}"),
        _ => json_text,
    };
    let mut result = CallToolResult::error(vec![ContentBlock::text(text)]);
    result.structured_content = Some(structured);
    result
}

/// Formats a successful engine result as an MCP [`CallToolResult`] carrying
/// `structuredContent` (`snake_case`), its JSON serialized as text for hosts
/// without structure, and an image content block when the result carries a
/// screenshot (ADR 0070, #1359, #4708).
///
/// Raw base64 image payloads are stripped from both `ContentBlock::text` and
/// `structuredContent`, keeping both as valid compact JSON objects carrying
/// `bytes`, `mime_type`, `omitted_base64: true`, and optional `resource_uri`,
/// while `ContentBlock::image` carries the sole intact base64 copy. Failed
/// captures never project an image block or leak raw image bytes into JSON.
#[must_use]
pub fn success_tool_result(mut value: Value) -> CallToolResult {
    let screenshot = extract_and_strip_screenshot(&mut value);
    let json_text = serde_json::to_string(&value).expect("invariant: JSON value serializes");
    let mut content = vec![ContentBlock::text(json_text)];
    if let Some((data, mime_type)) = screenshot {
        content.push(ContentBlock::image(data, mime_type));
    }
    let mut result = CallToolResult::success(content);
    result.structured_content = Some(value);
    result
}

/// Verifies that neither `ContentBlock::text` nor `structuredContent` carries
/// raw inline base64 image bytes (a `data:image/...;base64,` URI or an image
/// object still holding `data`/`base64`).
///
/// # Errors
///
/// Returns a diagnostic message describing the first inline base64 violation.
pub fn verify_zero_inline_base64_in_json(result: &CallToolResult) -> Result<(), String> {
    for (idx, block) in result.content.iter().enumerate() {
        if let Some(text) = block.as_text() {
            if text.text.contains("data:image/") && text.text.contains(";base64,") {
                return Err(format!(
                    "content[{idx}] text block contains an inline data:image base64 URI"
                ));
            }
            if let Ok(parsed) = serde_json::from_str::<Value>(&text.text) {
                check_value_for_inline_image_base64(&parsed, &format!("content[{idx}].text"))?;
            }
        }
    }
    if let Some(structured) = result.structured_content.as_ref() {
        check_value_for_inline_image_base64(structured, "structuredContent")?;
    }
    Ok(())
}

fn check_value_for_inline_image_base64(value: &Value, path: &str) -> Result<(), String> {
    match value {
        Value::String(s) => {
            if s.contains("data:image/") && s.contains(";base64,") {
                return Err(format!("{path} contains an inline data:image base64 URI"));
            }
            Ok(())
        }
        Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                check_value_for_inline_image_base64(item, &format!("{path}[{idx}]"))?;
            }
            Ok(())
        }
        Value::Object(map) => {
            let is_image_obj = map
                .get("mime_type")
                .or_else(|| map.get("content_type"))
                .and_then(Value::as_str)
                .is_some_and(|mime| mime.starts_with("image/"))
                || map.get("omitted_base64").and_then(Value::as_bool) == Some(true);
            if is_image_obj {
                for key in ["data", "base64"] {
                    if map
                        .get(key)
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                    {
                        return Err(format!(
                            "{path}.{key} retains raw base64 image payload in JSON projection"
                        ));
                    }
                }
            }
            for (k, v) in map {
                check_value_for_inline_image_base64(v, &format!("{path}.{k}"))?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Extracts base64 screenshot `(data, mime_type)` and strips raw base64 fields
/// in place, leaving a compact JSON summary (`bytes`, `mime_type`,
/// `omitted_base64: true`, and any existing `resource_uri`).
fn extract_and_strip_screenshot(value: &mut Value) -> Option<(String, String)> {
    let object = value.as_object_mut()?;
    if is_failed_capture(object) {
        strip_failed_capture_fields(object);
        if let Some(nested) = object.get_mut("screenshot").and_then(Value::as_object_mut) {
            strip_raw_capture_fields(nested);
        }
        return None;
    }
    if let Some(extracted) = strip_image_fields(object) {
        return Some(extracted);
    }
    if let Some(nested) = object.get_mut("screenshot").and_then(Value::as_object_mut) {
        if is_failed_capture(nested) {
            strip_raw_capture_fields(nested);
            return None;
        }
        return strip_image_fields(nested);
    }
    None
}

fn is_failed_capture(object: &Map<String, Value>) -> bool {
    object.get("ok").and_then(Value::as_bool) == Some(false)
        || object.get("failed").and_then(Value::as_bool) == Some(true)
        || object.get("error").is_some_and(|v| !v.is_null())
}

fn has_image_mime(object: &Map<String, Value>) -> bool {
    object
        .get("mime_type")
        .or_else(|| object.get("content_type"))
        .and_then(Value::as_str)
        .is_some_and(|mime| mime.starts_with("image/"))
}

fn is_inline_data_image_uri(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|s| s.contains("data:image/") && s.contains(";base64,"))
}

fn strip_failed_capture_fields(object: &mut Map<String, Value>) {
    if has_image_mime(object) {
        strip_raw_capture_fields(object);
        return;
    }
    for key in ["data", "base64"] {
        if object.get(key).is_some_and(is_inline_data_image_uri) {
            object.remove(key);
        }
    }
}

fn strip_raw_capture_fields(object: &mut Map<String, Value>) {
    object.remove("data");
    object.remove("base64");
}

fn strip_image_fields(object: &mut Map<String, Value>) -> Option<(String, String)> {
    let mime = object
        .get("mime_type")
        .or_else(|| object.get("content_type"))
        .and_then(Value::as_str)
        .filter(|m| m.starts_with("image/"))?
        .to_owned();

    let has_data = object
        .get("data")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let has_base64 = object
        .get("base64")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if !has_data && !has_base64 {
        return None;
    }

    let removed_data = object.remove("data").and_then(|v| match v {
        Value::String(s) if !s.is_empty() => Some(s),
        _ => None,
    });
    let removed_base64 = object.remove("base64").and_then(|v| match v {
        Value::String(s) if !s.is_empty() => Some(s),
        _ => None,
    });
    let data = removed_data.or(removed_base64)?;

    let decoded_bytes = decoded_base64_byte_len(&data);
    object.insert("mime_type".to_owned(), Value::String(mime.clone()));
    object.insert("bytes".to_owned(), Value::Number(decoded_bytes.into()));
    object.insert("omitted_base64".to_owned(), Value::Bool(true));

    Some((data, mime))
}

fn decoded_base64_byte_len(data: &str) -> u64 {
    let mut symbols: usize = 0;
    let mut padding: usize = 0;
    let mut valid_base64 = true;

    for byte in data.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            padding += 1;
            if padding > 2 {
                valid_base64 = false;
            }
            continue;
        }
        if padding > 0
            || !matches!(
                byte,
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' | b'-' | b'_'
            )
        {
            valid_base64 = false;
        }
        symbols += 1;
    }

    let total = symbols + padding;
    if total == 0 {
        return 0;
    }
    if valid_base64 && padding > 0 && total.is_multiple_of(4) {
        // Every 4 padded base64 bytes decode to 3 bytes minus trailing `=` padding.
        return u64::try_from((total / 4) * 3 - padding).unwrap_or(u64::MAX);
    }
    if valid_base64 && padding == 0 {
        let tail = match symbols % 4 {
            0 => Some(0),
            2 => Some(1),
            3 => Some(2),
            _ => None,
        };
        if let Some(tail) = tail {
            return u64::try_from((symbols / 4) * 3 + tail).unwrap_or(u64::MAX);
        }
    }
    u64::try_from(data.len())
        .unwrap_or(u64::MAX)
        .saturating_mul(3)
        / 4
}
