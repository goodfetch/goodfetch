//! The MCP [`ServerHandler`] implementation shared by Collie and Foxhound
//! (ADRs 0011, 0070, 0080, 0090, 0132; spec #608).
//!
//! The server asks nothing of its host: it advertises neither sampling nor
//! elicitation and never sends either request. `initialize` carries the
//! executable's name (`goodfetch-collie` or `goodfetch-foxhound`) and two
//! sentences of `instructions` naming the active profile and pointing to the
//! docs resources and skills.

mod continuation;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject, TraceContext};
use rmcp::ErrorData as McpError;
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, GetSkillRequestParams,
    GetSkillResult, Implementation, JsonObject, ListResourcesResult, ListSkillsResult,
    ListToolsResult, PaginatedRequestParams, ProgressNotificationParam, ProtocolVersion,
    ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Resource,
    ResourceContents, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use serde_json::{Map, Value, json};
use tokio::sync::{OnceCell, mpsc};
use tokio_util::task::TaskTracker;

use crate::continuation::{ContinuationConfig, ContinuationStore};
use crate::engine::{CallMeta, EngineLink, ProgressUpdate, SharedEngineConnector};
use crate::profiles::{
    CODE_MODE_OPERATION, CONTINUATION_CANCEL_TOOL_NAME, CONTINUATION_READ_TOOL_NAME,
    ResolvedProfile,
};
use crate::projection::{error_tool_result, success_tool_result};
use crate::resources::{EXPORTS_URI_PREFIX, ResourceStore};
use crate::revisions;
use crate::sync::Mutex;

/// Bounded queue for forwarding engine progress updates to MCP notifications.
const PROGRESS_BUFFER: usize = 32;

/// Maximum size in bytes of a `run_export` file exposed via an MCP resource
/// link (`goodfetch://exports/<export_id>`; spec #611, issue 1516).
pub const EXPORT_RESOURCE_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// Maximum number of `run_export` descriptors tracked per MCP session.
const MAX_TRACKED_EXPORTS: usize = 64;

#[derive(Clone, Debug)]
struct RegisteredExport {
    export_id: String,
    mime_type: &'static str,
    is_text: bool,
    size: u64,
}

#[derive(Debug)]
struct TrackedExport {
    export: RegisteredExport,
    inserted_seq: u64,
}

#[derive(Debug, Default)]
struct ExportRegistry {
    by_uri: BTreeMap<String, TrackedExport>,
    next_seq: u64,
}

impl ExportRegistry {
    fn get(&self, uri: &str) -> Option<RegisteredExport> {
        self.by_uri.get(uri).map(|entry| entry.export.clone())
    }

    fn insert(&mut self, uri: String, export: RegisteredExport) {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        if let Some(existing) = self.by_uri.get_mut(&uri) {
            existing.export = export;
            existing.inserted_seq = seq;
            return;
        }
        if self.by_uri.len() >= MAX_TRACKED_EXPORTS
            && let Some(oldest) = self
                .by_uri
                .iter()
                .min_by_key(|(_, entry)| entry.inserted_seq)
                .map(|(key, _)| key.clone())
        {
            self.by_uri.remove(&oldest);
        }
        self.by_uri.insert(
            uri,
            TrackedExport {
                export,
                inserted_seq: seq,
            },
        );
    }
}

/// Static configuration for an [`McpServer`] instance.
#[derive(Clone, Debug)]
pub struct ServerOptions {
    /// The Product this server serves (`Product::Collie` or `Product::Foxhound`).
    pub product: Product,
    /// The executable's version string (reported in `serverInfo.version`).
    pub version: String,
    /// The resolved tool profile to serve.
    pub profile: ResolvedProfile,
    /// Embedded docs resources and rendered skills served over MCP (#1371).
    pub resources: ResourceStore,
    /// Optional MCP call continuation configuration (`None` when
    /// `mcp.continuation.enabled` is false -> zero allocation and zero added
    /// tools; spec #4770, issue 4834).
    pub continuation: Option<ContinuationConfig>,
}

impl ServerOptions {
    /// Builds minimal options for a test-only conformance fixture server backed
    /// by `McpServer` (ADR 0070).
    #[must_use]
    pub fn for_fixture(version: String, resources: ResourceStore) -> Self {
        Self {
            product: Product::Collie,
            version,
            profile: ResolvedProfile::from_operations("fixture".to_owned(), Vec::new()),
            resources,
            continuation: None,
        }
    }
}

/// Server-scoped continuation store and supervisor task tracker shared across
/// stateless `2026-07-28` OAuth HTTP POSTs (spec #4770 D2, issue 4834).
pub(crate) struct StatelessContinuationState {
    pub(crate) store: Arc<ContinuationStore>,
    pub(crate) tasks: TaskTracker,
}

enum SessionEngine {
    Connected(EngineLink),
    Lazy {
        connector: SharedEngineConnector,
        link: OnceCell<EngineLink>,
        /// Shared persistent link used by stateless `2026-07-28` HTTP requests
        /// (which construct and drop a fresh `McpServer` per HTTP POST), so
        /// Runs stay alive across tool calls until the HTTP server stops.
        stateless_link: Option<Arc<OnceCell<EngineLink>>>,
    },
}

struct SessionState {
    engine: SessionEngine,
    tasks: TaskTracker,
    exports: Mutex<ExportRegistry>,
    continuations: Option<Arc<ContinuationStore>>,
    stateless_continuations: Option<Arc<StatelessContinuationState>>,
}

impl Drop for SessionState {
    fn drop(&mut self) {
        if let Some(store) = &self.continuations {
            store.mark_all_running_lost(
                "The MCP session disconnected before confirming the continued call's outcome.",
            );
        }
        match &self.engine {
            SessionEngine::Connected(link) => link.close_now(),
            SessionEngine::Lazy { link, .. } => {
                if let Some(connected) = link.get() {
                    connected.close_now();
                }
            }
        }
        self.tasks.close();
    }
}

/// The Goodfetch MCP server handler, backed by one [`EngineLink`] per session.
#[derive(Clone)]
pub struct McpServer {
    options: Arc<ServerOptions>,
    session: Arc<SessionState>,
}

impl McpServer {
    /// Creates an MCP server bound to an open [`EngineLink`].
    #[must_use]
    pub fn new(options: ServerOptions, engine: EngineLink) -> Self {
        let continuations = options
            .continuation
            .as_ref()
            .map(|cfg| Arc::new(ContinuationStore::new(cfg.clone())));
        Self {
            options: Arc::new(options),
            session: Arc::new(SessionState {
                engine: SessionEngine::Connected(engine),
                tasks: TaskTracker::new(),
                exports: Mutex::new(ExportRegistry::default()),
                continuations,
                stateless_continuations: None,
            }),
        }
    }

    /// Creates a fresh MCP server session that opens its own dedicated
    /// [`EngineLink`] lazily via `connector` on its first tool call, keeping
    /// per-session Limits and cancellation isolated across concurrent
    /// Streamable HTTP sessions (ADRs 0041, 0070).
    #[must_use]
    pub fn with_connector(options: ServerOptions, connector: SharedEngineConnector) -> Self {
        Self::with_connector_and_stateless_state(options, connector, None, None)
    }

    /// Like [`Self::with_connector`], also supplying server-scoped shared
    /// [`EngineLink`] and continuation state for stateless `2026-07-28` HTTP
    /// requests so Runs and OAuth-isolated continuations outlive a single HTTP
    /// POST while stateful sessions remain isolated.
    #[must_use]
    pub(crate) fn with_connector_and_stateless_state(
        options: ServerOptions,
        connector: SharedEngineConnector,
        stateless_link: Option<Arc<OnceCell<EngineLink>>>,
        stateless_continuations: Option<Arc<StatelessContinuationState>>,
    ) -> Self {
        let continuations = options
            .continuation
            .as_ref()
            .map(|cfg| Arc::new(ContinuationStore::new(cfg.clone())));
        Self {
            options: Arc::new(options),
            session: Arc::new(SessionState {
                engine: SessionEngine::Lazy {
                    connector,
                    link: OnceCell::new(),
                    stateless_link,
                },
                tasks: TaskTracker::new(),
                exports: Mutex::new(ExportRegistry::default()),
                continuations,
                stateless_continuations,
            }),
        }
    }

    /// The two-sentence `instructions` string returned by `initialize` (#1359).
    #[must_use]
    pub fn instructions(&self) -> String {
        format!(
            "Goodfetch {} MCP server running the `{}` profile. Read `goodfetch://docs/llms.txt` for product documentation and use `skills/list` to inspect available skills.",
            self.options.product.name(),
            self.options.profile.name,
        )
    }

    /// Closes the underlying engine connection and waits for active forwarders.
    ///
    /// # Cancel safety
    ///
    /// Safe to cancel; closing is idempotent.
    pub async fn shutdown(&self) {
        match &self.session.engine {
            SessionEngine::Connected(link) => link.close().await,
            SessionEngine::Lazy { link, .. } => {
                if let Some(connected) = link.get() {
                    connected.close().await;
                }
            }
        }
        self.session.tasks.close();
        self.session.tasks.wait().await;
        if let Some(store) = &self.session.continuations {
            store.mark_all_running_lost(
                "The MCP server shut down before confirming the continued call's outcome.",
            );
        }
    }

    async fn engine_link(&self, is_stateless: bool) -> Result<&EngineLink, McpError> {
        match &self.session.engine {
            SessionEngine::Connected(link) => Ok(link),
            SessionEngine::Lazy {
                connector,
                link,
                stateless_link,
            } => {
                let (target, shared) =
                    if is_stateless && let Some(shared_cell) = stateless_link.as_deref() {
                        (shared_cell, true)
                    } else {
                        (link, false)
                    };
                target
                    .get_or_try_init(|| async move {
                        let connected = connector.connect().await?;
                        if shared {
                            connected.mark_shared_across_callers();
                        }
                        Ok(connected)
                    })
                    .await
                    .map_err(|err: crate::engine::EngineLinkError| {
                        McpError::internal_error(err.to_string(), None)
                    })
            }
        }
    }

    fn continuation_owner(
        &self,
        is_stateless: bool,
    ) -> Option<(&Arc<ContinuationStore>, &TaskTracker)> {
        if is_stateless && let Some(stateless) = self.session.stateless_continuations.as_deref() {
            return Some((&stateless.store, &stateless.tasks));
        }
        self.session
            .continuations
            .as_ref()
            .map(|store| (store, &self.session.tasks))
    }

    pub(super) fn spawn_progress_forwarder(
        &self,
        context: &RequestContext<RoleServer>,
    ) -> (
        Option<mpsc::Sender<ProgressUpdate>>,
        Option<tokio::task::JoinHandle<()>>,
    ) {
        let Some(token) = context.meta.get_progress_token() else {
            return (None, None);
        };
        let (tx, mut rx) = mpsc::channel::<ProgressUpdate>(PROGRESS_BUFFER);
        let peer = context.peer.clone();
        let handle = self.session.tasks.spawn(async move {
            while let Some(update) = rx.recv().await {
                let mut param = ProgressNotificationParam::new(token.clone(), update.progress)
                    .with_message(update.message);
                if let Some(total) = update.total {
                    param = param.with_total(total);
                }
                if let Err(error) = peer.notify_progress(param).await {
                    tracing::debug!(%error, "MCP progress notification failed");
                    break;
                }
            }
        });
        (Some(tx), Some(handle))
    }
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .enable_skills()
            .build();
        if let Some(cont_cfg) = &self.options.continuation
            && cont_cfg.limits.is_configured()
            && let Some(eligible_tools) = self.options.profile.continuation_eligible_tools()
        {
            let mut experimental = capabilities.experimental.unwrap_or_default();
            let discovery: JsonObject = serde_json::from_value(json!({
                "read_tool": CONTINUATION_READ_TOOL_NAME,
                "cancel_tool": CONTINUATION_CANCEL_TOOL_NAME,
                "eligible_tools": eligible_tools,
                "limits": cont_cfg.limits.discovery_json(),
            }))
            .expect("invariant: continuation discovery object serializes");
            experimental.insert("goodfetch/continuation".to_owned(), discovery);
            capabilities.experimental = Some(experimental);
        }
        let mut info = ServerConfig::new(capabilities)
            .with_protocol_version(revisions::DEFAULT_HANDSHAKE_VERSION)
            .with_server_info(Implementation::new(
                self.options.product.executable_name(),
                self.options.version.clone(),
            ));
        info.instructions = Some(self.instructions());
        info
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(revisions::SUPPORTED)
    }

    fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListResourcesResult, McpError>> + Send + '_ {
        std::future::ready(Ok(ListResourcesResult::with_all_items(
            self.options.resources.list_resources(),
        )))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        if let Some(result) = self.options.resources.read_resource(&request.uri) {
            return Ok(ReadResourceResponse::from(result));
        }
        if request.uri.starts_with(EXPORTS_URI_PREFIX) {
            let registered = self.session.exports.lock().get(&request.uri);
            if let Some(export) = registered {
                return self
                    .read_export_resource(&request.uri, &export, &context)
                    .await;
            }
        }
        Err(McpError::resource_not_found(
            format!("unknown resource `{}`", request.uri),
            Some(serde_json::json!({ "uri": request.uri })),
        ))
    }

    fn list_skills(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListSkillsResult, McpError>> + Send + '_ {
        std::future::ready(Ok(ListSkillsResult::with_all_items(
            self.options.resources.list_skills(),
        )))
    }

    fn get_skill(
        &self,
        request: GetSkillRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<GetSkillResult, McpError>> + Send + '_ {
        let outcome = match self.options.resources.get_skill(&request.uri) {
            Some(skill) => Ok(GetSkillResult::new(skill)),
            None => Err(McpError::invalid_params(
                format!("unknown skill `{}`", request.uri),
                None,
            )),
        };
        std::future::ready(outcome)
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListToolsResult, McpError>> + Send + '_ {
        let tools = self.options.profile.list_tools();
        std::future::ready(Ok(ListToolsResult::with_all_items(tools.to_vec())))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.options
            .profile
            .get(name)
            .map(|projected| projected.tool.clone())
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let is_stateless = context
            .meta
            .protocol_version()
            .is_some_and(|v| v.as_str() >= ProtocolVersion::V_2026_07_28.as_str());

        if request.name == CONTINUATION_READ_TOOL_NAME {
            let arguments = request.arguments.unwrap_or_default();
            return Ok(CallToolResponse::from(
                self.handle_continuation_read(&arguments, &context, is_stateless)
                    .await,
            ));
        }
        if request.name == CONTINUATION_CANCEL_TOOL_NAME {
            let arguments = request.arguments.unwrap_or_default();
            return Ok(CallToolResponse::from(
                self.handle_continuation_cancel(&arguments, &context, is_stateless)
                    .await,
            ));
        }

        let Some(projected) = self.options.profile.get(&request.name) else {
            return Err(McpError::invalid_params(
                format!("unknown tool `{}`", request.name),
                None,
            ));
        };

        // Propagate W3C traceparent and tracestate; never pass baggage (ADR 0132).
        let trace = TraceContext {
            traceparent: context.meta.get_traceparent().map(str::to_owned),
            tracestate: context.meta.get_tracestate().map(str::to_owned),
        };

        let mut arguments = request.arguments.unwrap_or_default();

        // Always strip MCP-only `continuation` before anything reaches the
        // engine's `#[serde(deny_unknown_fields)]` param structs.
        if let Some(continuation_arg) = arguments.remove("continuation") {
            let tool_result = self
                .call_tool_with_continuation(
                    projected,
                    arguments,
                    &continuation_arg,
                    trace,
                    context,
                    is_stateless,
                )
                .await?;
            return Ok(CallToolResponse::from(tool_result));
        }

        let (progress_tx, forwarder) = self.spawn_progress_forwarder(&context);

        // No SDK handler or Hook in code crosses MCP (ADR 0104, issue 1516).
        if projected.operation == "crawl.start"
            && let Err(error) = validate_crawl_start_args(&arguments)
        {
            return Ok(CallToolResponse::from(error_tool_result(
                &error,
                Some(projected.operation),
            )));
        }

        if projected.operation == CODE_MODE_OPERATION
            && let Some(allowed) = self.options.profile.code_mode_allowed_operations()
        {
            arguments.insert(
                "allowed_operations".to_owned(),
                Value::Array(
                    allowed
                        .iter()
                        .map(|name| Value::String((*name).to_owned()))
                        .collect(),
                ),
            );
        }

        let engine = self.engine_link(is_stateless).await?;
        let meta = CallMeta {
            cancellable: projected.cancellable,
            timeout_setting: projected.timeout_setting,
        };
        let outcome = if projected.operation == "run.records" {
            engine
                .call_records(arguments, trace, progress_tx, meta, context.ct.clone())
                .await
        } else {
            engine
                .call(
                    projected.operation,
                    arguments,
                    trace,
                    progress_tx,
                    meta,
                    context.ct.clone(),
                )
                .await
        };

        if let Some(handle) = forwarder {
            let _ = handle.await;
        }

        let tool_result = match outcome {
            Ok(value) if projected.operation == "run.export" => self.export_tool_result(value),
            Ok(value) => success_tool_result(value),
            Err(error) => error_tool_result(&error, Some(projected.operation)),
        };
        Ok(CallToolResponse::from(tool_result))
    }
}

impl McpServer {
    fn export_tool_result(&self, value: Value) -> CallToolResult {
        let json_text = serde_json::to_string(&value).expect("invariant: JSON value serializes");
        let mut content = vec![ContentBlock::text(json_text)];
        if let Some((uri, export)) = parse_export_descriptor(&value)
            && export.size <= EXPORT_RESOURCE_MAX_BYTES
        {
            let link = Resource::new(uri.clone(), export.export_id.clone())
                .with_mime_type(export.mime_type)
                .with_size(export.size);
            self.session.exports.lock().insert(uri, export);
            content.push(ContentBlock::resource_link(link));
        }
        let mut result = CallToolResult::success(content);
        result.structured_content = Some(value);
        result
    }

    async fn read_export_resource(
        &self,
        uri: &str,
        export: &RegisteredExport,
        context: &RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let trace = TraceContext {
            traceparent: context.meta.get_traceparent().map(str::to_owned),
            tracestate: context.meta.get_tracestate().map(str::to_owned),
        };
        let is_stateless = context
            .meta
            .protocol_version()
            .is_some_and(|v| v.as_str() >= ProtocolVersion::V_2026_07_28.as_str());
        let engine = self.engine_link(is_stateless).await?;
        let bytes = engine
            .stream_export(
                &export.export_id,
                EXPORT_RESOURCE_MAX_BYTES,
                trace,
                context.ct.clone(),
            )
            .await
            .map_err(|err| McpError::internal_error(err.message, None))?;

        let contents = if export.is_text {
            match String::from_utf8(bytes) {
                Ok(text) => ResourceContents::TextResourceContents {
                    uri: uri.to_owned(),
                    mime_type: Some(export.mime_type.to_owned()),
                    text,
                    meta: None,
                },
                Err(error) => ResourceContents::BlobResourceContents {
                    uri: uri.to_owned(),
                    mime_type: Some(export.mime_type.to_owned()),
                    blob: data_encoding::BASE64.encode(error.as_bytes()),
                    meta: None,
                },
            }
        } else {
            ResourceContents::BlobResourceContents {
                uri: uri.to_owned(),
                mime_type: Some(export.mime_type.to_owned()),
                blob: data_encoding::BASE64.encode(&bytes),
                meta: None,
            }
        };
        Ok(ReadResourceResponse::from(ReadResourceResult::new(vec![
            contents,
        ])))
    }
}

/// Rejects handler-bearing `crawl_start` inputs over MCP (ADR 0104, issue 1516):
/// `crawl_start` on MCP runs only code-free crawls from `declaration` or
/// `extraction`, never from Hooks in code or SDK handlers.
fn validate_crawl_start_args(arguments: &Map<String, Value>) -> Result<(), ErrorObject> {
    let has_non_empty = |key: &str| match arguments.get(key) {
        None | Some(Value::Null) => false,
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
        Some(_) => true,
    };

    if has_non_empty("hooks") {
        return Err(handler_input_refused(
            "crawl_start over MCP does not accept `hooks` in code (ADR 0104).",
        ));
    }
    if has_non_empty("handler") || has_non_empty("handlers") {
        return Err(handler_input_refused(
            "crawl_start over MCP does not accept SDK handlers (ADR 0104).",
        ));
    }
    if has_non_empty("labels") {
        return Err(handler_input_refused(
            "crawl_start over MCP does not accept SDK handler `labels`; declare Labels inside `declaration` or use `extraction`.",
        ));
    }
    let has_extraction = arguments.get("extraction").is_some_and(|v| !v.is_null());
    let has_declaration = arguments.get("declaration").is_some_and(|v| !v.is_null());
    if !has_extraction && !has_declaration {
        return Err(handler_input_refused(
            "crawl_start over MCP starts only a code-free crawl and requires `declaration` or `extraction` (no SDK handler crosses MCP).",
        ));
    }
    Ok(())
}

fn handler_input_refused(message: &str) -> ErrorObject {
    let mut details = Map::new();
    details.insert(
        "fix".to_owned(),
        Value::String(
            "Pass a code-free `declaration` or `extraction` without `hooks` or SDK `labels`."
                .to_owned(),
        ),
    );
    ErrorObject {
        code: -32001,
        message: message.to_owned(),
        data: ErrorData {
            code: "invalid_params".to_owned(),
            retryable: false,
            details,
        },
    }
}

fn parse_export_descriptor(value: &Value) -> Option<(String, RegisteredExport)> {
    let obj = value.as_object()?;
    let export_id = obj.get("export_id").and_then(Value::as_str)?.to_owned();
    let format = obj.get("format").and_then(Value::as_str).unwrap_or("json");
    let compression = obj
        .get("compression")
        .and_then(Value::as_str)
        .unwrap_or("none");
    let size = obj.get("size").and_then(Value::as_u64)?;
    let (mime_type, is_text) = export_mime_type(format, compression);
    let uri = format!("{EXPORTS_URI_PREFIX}{export_id}");
    Some((
        uri,
        RegisteredExport {
            export_id,
            mime_type,
            is_text,
            size,
        },
    ))
}

fn export_mime_type(format: &str, compression: &str) -> (&'static str, bool) {
    if compression == "gzip" {
        return ("application/gzip", false);
    }
    if compression == "zstd" {
        return ("application/zstd", false);
    }
    match format {
        "json" => ("application/json", true),
        "jsonl" => ("application/x-ndjson", true),
        "csv" => ("text/csv", true),
        "html_table" => ("text/html", true),
        "markdown" => ("text/markdown", true),
        "xml" => ("application/xml", true),
        "rss" => ("application/rss+xml", true),
        "atom" => ("application/atom+xml", true),
        "xlsx" => (
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            false,
        ),
        "parquet" => ("application/vnd.apache.parquet", false),
        "avro" => ("application/avro", false),
        "arrow_ipc" => ("application/vnd.apache.arrow.file", false),
        _ => ("application/octet-stream", false),
    }
}

#[cfg(test)]
mod export_registry_tests {
    use super::{ExportRegistry, MAX_TRACKED_EXPORTS, RegisteredExport};

    fn dummy_export(id: &str) -> RegisteredExport {
        RegisteredExport {
            export_id: id.to_owned(),
            mime_type: "application/json",
            is_text: true,
            size: 16,
        }
    }

    #[test]
    fn evicts_oldest_insertion_not_lexicographically_smallest_and_updates_in_place() {
        let mut registry = ExportRegistry::default();
        // First insertion has a lexicographically large URI (`z_oldest`).
        registry.insert(
            "goodfetch://exports/z_oldest".to_owned(),
            dummy_export("z_oldest"),
        );
        for index in 1..MAX_TRACKED_EXPORTS {
            let id = format!("a_{index:03}");
            registry.insert(format!("goodfetch://exports/{id}"), dummy_export(&id));
        }

        // Updating an existing URI at capacity must not evict any other entry.
        registry.insert(
            "goodfetch://exports/a_001".to_owned(),
            dummy_export("a_001_updated"),
        );
        assert!(registry.get("goodfetch://exports/z_oldest").is_some());
        assert_eq!(
            registry
                .get("goodfetch://exports/a_001")
                .map(|e| e.export_id),
            Some("a_001_updated".to_owned())
        );

        // Inserting a brand-new URI at capacity must evict `z_oldest`, not `a_001`.
        registry.insert(
            "goodfetch://exports/m_new".to_owned(),
            dummy_export("m_new"),
        );
        assert!(registry.get("goodfetch://exports/z_oldest").is_none());
        assert!(registry.get("goodfetch://exports/a_001").is_some());
        assert!(registry.get("goodfetch://exports/m_new").is_some());
    }
}
