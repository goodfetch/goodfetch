//! Shared ADR 0033 stdio JSON-RPC 2.0 server loop for first-party HTTP/SaaS
//! Sink processes.
//!
//! Speaks strictly newline-delimited JSON-RPC 2.0 on stdout (never logs or
//! writes diagnostics there; all logging goes to stderr via `tracing`).
//! Handles `hello` (at [`NetworkLevel::Direct`]), `$/ping`, `$/cancel`,
//! `sink.probe`, `sink.deliver`, and `sink.finish`.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::process::ExitCode;
use std::sync::Arc;

use futures_util::stream::{FuturesUnordered, StreamExt as _};
use goodfetch_protocol::foxhound::sink::{
    SINK_KIND, SINK_PLUGIN_DELIVER, SINK_PLUGIN_FINISH, SINK_PLUGIN_PROBE, SinkPluginDeliverParams,
    SinkPluginDeliverResult, SinkPluginFinishParams, SinkPluginFinishResult, SinkPluginProbeParams,
    SinkPluginProbeResult,
};
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject, RequestId};
use goodfetch_protocol::plugin::{
    CANCEL, COOKIE, COOKIE_VARIABLE, DeclaredKind, HELLO, NetworkLevel, PING, PLUGIN_PROTOCOL,
    PLUGIN_PROTOCOL_UNSUPPORTED, PluginCancelParams, PluginHelloParams, PluginHelloResult,
    PluginPingResult,
};
use secrecy::SecretString;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::sync::oneshot;
use tracing_subscriber::EnvFilter;

use crate::config::{
    ENV_DATABASE, ENV_DESTINATION, ENV_FILES_JSON, ENV_SCHEMA_JSON, ENV_SINK_NAME, ENV_TARGET,
    FilesEnvConfig, ProcessEnv, SchemaEnvConfig,
};
use crate::error::{HttpSinkError, StartupError};

/// Maximum accepted NDJSON frame length in bytes (matches `goodfetch-engine`'s
/// 16 MiB `MAX_MESSAGE_BYTES`, ADRs 0033 and 0067).
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const PARSE_ERROR: i64 = -32700;

/// Boxed future returned by [`SinkBackend`] methods.
pub type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, HttpSinkError>> + Send + 'a>>;

/// Backend interface implemented by each first-party Sink process executable.
pub trait SinkBackend: Send + Sync + 'static {
    /// Plugin name declared in `hello` (e.g. `"goodfetch-plugin-sink-dropbox"`).
    fn plugin_name(&self) -> &'static str;

    /// Human-readable label used in error envelopes (e.g. `"Dropbox sink"`).
    fn label(&self) -> &'static str;

    /// Probes the destination and returns its Guarantee class and watermarks.
    fn probe<'a>(
        &'a self,
        params: &'a SinkPluginProbeParams,
    ) -> BackendFuture<'a, SinkPluginProbeResult>;

    /// Delivers a batch of committed Records.
    fn deliver<'a>(
        &'a self,
        params: &'a SinkPluginDeliverParams,
    ) -> BackendFuture<'a, SinkPluginDeliverResult>;

    /// Finalizes delivery at the end of a Run (e.g. final Files-mode part or
    /// `replace` staging swap).
    fn finish<'a>(
        &'a self,
        params: &'a SinkPluginFinishParams,
    ) -> BackendFuture<'a, SinkPluginFinishResult>;
}

/// Entrypoint helper for a first-party Sink process `main()`.
///
/// Configures stderr-only `tracing`, verifies `GOODFETCH_PLUGIN_COOKIE` (exiting
/// with 0 stdout bytes on mismatch), reads standard `GOODFETCH_SINK_*` env
/// vars, builds the backend, and runs the ADR 0033 JSON-RPC loop over stdio.
#[must_use]
pub fn run_main<B, F>(plugin_name: &'static str, default_target: &'static str, build: F) -> ExitCode
where
    B: SinkBackend,
    F: FnOnce(ProcessEnv) -> Result<B, StartupError>,
{
    match run_inner(plugin_name, default_target, build) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(plugin = plugin_name, %error, "sink process stopped with error");
            ExitCode::FAILURE
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "Sink process entrypoint reads plugin cookie/config env vars and binds stdio JSON-RPC + stderr tracing (ADRs 0033 and 0059)"
)]
fn run_inner<B, F>(
    plugin_name: &'static str,
    default_target: &'static str,
    build: F,
) -> Result<(), StartupError>
where
    B: SinkBackend,
    F: FnOnce(ProcessEnv) -> Result<B, StartupError>,
{
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_target(false)
        .init();

    let cookie = std::env::var_os(COOKIE_VARIABLE);
    if cookie.as_deref() != Some(COOKIE.as_ref()) {
        return Err(StartupError(format!(
            "{plugin_name} is started by Goodfetch: {COOKIE_VARIABLE} is not set"
        )));
    }

    let destination = SecretString::from(std::env::var(ENV_DESTINATION).unwrap_or_default());
    let target = std::env::var(ENV_TARGET)
        .ok()
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| default_target.to_owned());
    let database = std::env::var(ENV_DATABASE)
        .ok()
        .filter(|d| !d.trim().is_empty());
    let sink_name = std::env::var(ENV_SINK_NAME)
        .ok()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| plugin_name.to_owned());
    let files = FilesEnvConfig::parse_opt(std::env::var(ENV_FILES_JSON).ok().as_deref())
        .map_err(|err| StartupError(err.to_string()))?;
    let schema = SchemaEnvConfig::parse_opt(std::env::var(ENV_SCHEMA_JSON).ok().as_deref())
        .map_err(|err| StartupError(err.to_string()))?;

    let env = ProcessEnv {
        destination,
        target,
        database,
        sink_name,
        files,
        schema,
    };

    let runtime = goodfetch_runtime::multi_thread()
        .enable_all()
        .build()
        .map_err(|err| StartupError(format!("failed to build Tokio runtime: {err}")))?;

    let backend = Arc::new(build(env)?);
    runtime.block_on(async move {
        serve_stdio(tokio::io::stdin(), tokio::io::stdout(), backend)
            .await
            .map_err(|err| StartupError(format!("stdio protocol error: {err}")))
    })
}

type InFlightFuture = Pin<Box<dyn Future<Output = (Option<RequestId>, Option<Value>)>>>;

enum LineRead {
    Eof,
    Line(String),
    TooLong,
    InvalidUtf8,
}

/// Convenience wrapper buffering an `AsyncRead` into [`serve`].
///
/// # Errors
///
/// Returns an [`io::Error`] if reading `input` or writing `output` fails.
pub async fn serve_stdio<R, W, B>(input: R, output: W, backend: Arc<B>) -> io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    B: SinkBackend,
{
    serve(BufReader::new(input), output, backend).await
}

/// Serves newline-delimited JSON-RPC 2.0 requests from `input` to `output`
/// until `input` reaches EOF and all in-flight operations complete.
///
/// # Errors
///
/// Returns an [`io::Error`] if reading `input` or writing `output` fails.
pub async fn serve<R, W, B>(input: R, output: W, backend: Arc<B>) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
    B: SinkBackend,
{
    serve_with_limit(input, output, backend, MAX_LINE_BYTES).await
}

/// Serves newline-delimited JSON-RPC 2.0 requests with a custom line limit.
///
/// # Errors
///
/// Returns an [`io::Error`] if reading `input` or writing `output` fails.
pub async fn serve_with_limit<R, W, B>(
    mut input: R,
    mut output: W,
    backend: Arc<B>,
    max_line_bytes: usize,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
    B: SinkBackend,
{
    let mut in_flight: FuturesUnordered<InFlightFuture> = FuturesUnordered::new();
    let mut cancel_tokens: BTreeMap<RequestId, oneshot::Sender<()>> = BTreeMap::new();
    let mut line_reader = BoundedLineReader::new(max_line_bytes);
    let mut eof = false;

    loop {
        if eof {
            if let Some((completed_id, reply)) = in_flight.next().await {
                if let Some(id) = completed_id {
                    cancel_tokens.remove(&id);
                }
                if let Some(reply) = reply {
                    write_json_line(&mut output, &reply).await?;
                }
            } else {
                break;
            }
            continue;
        }

        tokio::select! {
            biased;
            Some((completed_id, reply)) = in_flight.next(), if !in_flight.is_empty() => {
                if let Some(id) = completed_id {
                    cancel_tokens.remove(&id);
                }
                if let Some(reply) = reply {
                    write_json_line(&mut output, &reply).await?;
                }
            }
            read_res = line_reader.next_line(&mut input) => {
                match read_res? {
                    LineRead::Eof => {
                        eof = true;
                    }
                    LineRead::TooLong => {
                        tracing::warn!(
                            max_line_bytes,
                            "rejecting oversized JSON-RPC line received on stdin"
                        );
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": Value::Null,
                            "error": protocol_error(INVALID_REQUEST, "JSON-RPC message exceeds maximum frame size"),
                        });
                        write_json_line(&mut output, &reply).await?;
                    }
                    LineRead::InvalidUtf8 => {
                        tracing::warn!("rejecting non-UTF-8 line received on stdin");
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": Value::Null,
                            "error": protocol_error(PARSE_ERROR, "invalid UTF-8 in JSON-RPC message"),
                        });
                        write_json_line(&mut output, &reply).await?;
                    }
                    LineRead::Line(line) => {
                        if line.trim().is_empty() {
                            continue;
                        }
                        let message: Value = match serde_json::from_str(&line) {
                            Ok(msg) => msg,
                            Err(error) => {
                                tracing::warn!(%error, "ignoring non-JSON line received on stdin");
                                let reply = json!({
                                    "jsonrpc": "2.0",
                                    "id": Value::Null,
                                    "error": protocol_error(PARSE_ERROR, "invalid JSON-RPC message"),
                                });
                                write_json_line(&mut output, &reply).await?;
                                continue;
                            }
                        };
                        dispatch_message(
                            &message,
                            &backend,
                            &mut output,
                            &mut in_flight,
                            &mut cancel_tokens,
                        )
                        .await?;
                    }
                }
            }
        }
    }
    Ok(())
}

struct BoundedLineReader {
    buf: Vec<u8>,
    oversized: bool,
    max_bytes: usize,
}

impl BoundedLineReader {
    const fn new(max_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            oversized: false,
            max_bytes,
        }
    }

    async fn next_line<R: AsyncBufRead + Unpin>(&mut self, reader: &mut R) -> io::Result<LineRead> {
        loop {
            let chunk = reader.fill_buf().await?;
            if chunk.is_empty() {
                if self.oversized {
                    self.oversized = false;
                    self.buf.clear();
                    return Ok(LineRead::TooLong);
                }
                if self.buf.is_empty() {
                    return Ok(LineRead::Eof);
                }
                return Ok(self.take_finished_line());
            }

            let newline_pos = chunk.iter().position(|&b| b == b'\n');
            let slice_end = newline_pos.unwrap_or(chunk.len());
            if !self.oversized {
                if self.buf.len().saturating_add(slice_end) > self.max_bytes {
                    self.oversized = true;
                    self.buf.clear();
                    self.buf.shrink_to(0);
                } else {
                    self.buf.extend_from_slice(&chunk[..slice_end]);
                }
            }

            let consumed = newline_pos.map_or(chunk.len(), |pos| pos + 1);
            reader.consume(consumed);

            if newline_pos.is_some() {
                if self.oversized {
                    self.oversized = false;
                    self.buf.clear();
                    return Ok(LineRead::TooLong);
                }
                return Ok(self.take_finished_line());
            }
        }
    }

    fn take_finished_line(&mut self) -> LineRead {
        if self.buf.last() == Some(&b'\r') {
            self.buf.pop();
        }
        let outcome = match std::str::from_utf8(&self.buf) {
            Ok(text) => LineRead::Line(text.to_owned()),
            Err(_) => LineRead::InvalidUtf8,
        };
        self.buf.clear();
        outcome
    }
}

async fn dispatch_message<W, B>(
    message: &Value,
    backend: &Arc<B>,
    output: &mut W,
    in_flight: &mut FuturesUnordered<InFlightFuture>,
    cancel_tokens: &mut BTreeMap<RequestId, oneshot::Sender<()>>,
) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
    B: SinkBackend,
{
    let Some(obj) = message.as_object() else {
        let reply = json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": protocol_error(INVALID_REQUEST, "JSON-RPC frame must be an object"),
        });
        return write_json_line(output, &reply).await;
    };

    let method = obj.get("method").and_then(Value::as_str);
    let params = obj.get("params").cloned().unwrap_or(Value::Null);

    if method == Some(CANCEL) {
        if let Ok(cancel) = serde_json::from_value::<PluginCancelParams>(params) {
            let cancelled = cancel_tokens
                .remove(&cancel.call_id)
                .is_some_and(|tx| tx.send(()).is_ok());
            tracing::debug!(
                call_id = ?cancel.call_id,
                deadline = cancel.deadline,
                cancelled,
                "handled $/cancel"
            );
        }
        return Ok(());
    }

    let Some(id_val) = obj.get("id").cloned() else {
        return Ok(());
    };

    match method {
        Some(HELLO) => {
            let reply = reply_envelope(&id_val, handle_hello(backend.plugin_name(), params));
            write_json_line(output, &reply).await
        }
        Some(PING) => {
            let result = serde_json::to_value(PluginPingResult::default())
                .expect("invariant: PluginPingResult serializes");
            let reply = reply_envelope(&id_val, Ok(result));
            write_json_line(output, &reply).await
        }
        Some(SINK_PLUGIN_PROBE | SINK_PLUGIN_DELIVER | SINK_PLUGIN_FINISH) => {
            let method_owned = method.expect("invariant: matched Some").to_owned();
            let parsed_id = serde_json::from_value::<RequestId>(id_val.clone()).ok();
            let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
            if let Some(ref req_id) = parsed_id {
                cancel_tokens.insert(req_id.clone(), cancel_tx);
            }
            let backend = Arc::clone(backend);
            in_flight.push(Box::pin(async move {
                let op = execute_sink_method(method_owned.clone(), params, backend);
                tokio::select! {
                    biased;
                    _ = cancel_rx => {
                        tracing::debug!(id = ?id_val, method = %method_owned, "cancelled in-flight sink operation");
                        (parsed_id, None)
                    }
                    outcome = op => (parsed_id, Some(reply_envelope(&id_val, outcome))),
                }
            }));
            Ok(())
        }
        _ => {
            let reply = reply_envelope(
                &id_val,
                Err(protocol_error(
                    METHOD_NOT_FOUND,
                    &format!("method not supported by {}", backend.plugin_name()),
                )),
            );
            write_json_line(output, &reply).await
        }
    }
}

async fn execute_sink_method<B: SinkBackend>(
    method: String,
    params: Value,
    backend: Arc<B>,
) -> Result<Value, Value> {
    let label = backend.label();
    match method.as_str() {
        SINK_PLUGIN_PROBE => match serde_json::from_value::<SinkPluginProbeParams>(params) {
            Ok(p) => backend
                .probe(&p)
                .await
                .map(|r| serde_json::to_value(r).expect("invariant: probe result serializes"))
                .map_err(|err| error_to_value(label, &err)),
            Err(err) => Err(protocol_error(
                INVALID_PARAMS,
                &format!("invalid `sink.probe` params: {err}"),
            )),
        },
        SINK_PLUGIN_DELIVER => match serde_json::from_value::<SinkPluginDeliverParams>(params) {
            Ok(p) => backend
                .deliver(&p)
                .await
                .map(|r| serde_json::to_value(r).expect("invariant: deliver result serializes"))
                .map_err(|err| error_to_value(label, &err)),
            Err(err) => Err(protocol_error(
                INVALID_PARAMS,
                &format!("invalid `sink.deliver` params: {err}"),
            )),
        },
        SINK_PLUGIN_FINISH => match serde_json::from_value::<SinkPluginFinishParams>(params) {
            Ok(p) => backend
                .finish(&p)
                .await
                .map(|r| serde_json::to_value(r).expect("invariant: finish result serializes"))
                .map_err(|err| error_to_value(label, &err)),
            Err(err) => Err(protocol_error(
                INVALID_PARAMS,
                &format!("invalid `sink.finish` params: {err}"),
            )),
        },
        _ => Err(protocol_error(
            METHOD_NOT_FOUND,
            &format!("method not supported by {}", backend.plugin_name()),
        )),
    }
}

fn reply_envelope(id: &Value, outcome: Result<Value, Value>) -> Value {
    match outcome {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error }),
    }
}

fn handle_hello(plugin_name: &str, params: Value) -> Result<Value, Value> {
    let params: PluginHelloParams = serde_json::from_value(params)
        .map_err(|_| protocol_error(INVALID_PARAMS, "invalid `hello` params"))?;
    let Some(protocol_version) = PLUGIN_PROTOCOL.newest_shared(params.protocol) else {
        let refusal = ErrorObject {
            code: PLUGIN_PROTOCOL_UNSUPPORTED.group.json_rpc_class(),
            message: format!(
                "{plugin_name} speaks plugin protocol {PLUGIN_PROTOCOL}, and the starter {}",
                params.protocol
            ),
            data: ErrorData {
                code: PLUGIN_PROTOCOL_UNSUPPORTED.name.to_owned(),
                retryable: PLUGIN_PROTOCOL_UNSUPPORTED.retryable,
                details: Map::new(),
            },
        };
        return Err(serde_json::to_value(refusal).expect("invariant: ErrorObject serializes"));
    };
    let result = PluginHelloResult {
        protocol_version,
        name: plugin_name.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        kinds: vec![DeclaredKind {
            kind: SINK_KIND,
            capabilities: vec!["deliver".to_owned()],
        }],
        hook_stages: BTreeSet::new(),
        network_level: NetworkLevel::Direct,
    };
    Ok(serde_json::to_value(result).expect("invariant: PluginHelloResult serializes"))
}

fn error_to_value(label: &str, err: &HttpSinkError) -> Value {
    serde_json::to_value(err.to_error_object(label)).expect("invariant: ErrorObject serializes")
}

fn protocol_error(code: i64, message: &str) -> Value {
    json!({ "code": code, "message": message })
}

async fn write_json_line<W: AsyncWrite + Unpin>(output: &mut W, value: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(value).expect("invariant: JSON-RPC Value serializes");
    bytes.push(b'\n');
    output.write_all(&bytes).await?;
    output.flush().await
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use goodfetch_protocol::foxhound::sink::{
        GuaranteeClass, SinkPluginDeliverParams, SinkPluginDeliverResult, SinkPluginFinishParams,
        SinkPluginFinishResult, SinkPluginProbeParams, SinkPluginProbeResult,
    };
    use goodfetch_protocol::plugin::{NetworkLevel, PluginHelloResult};
    use serde_json::{Value, json};

    use super::{BackendFuture, SinkBackend, serve};

    struct StubBackend;

    impl SinkBackend for StubBackend {
        fn plugin_name(&self) -> &'static str {
            "goodfetch-plugin-sink-stub"
        }

        fn label(&self) -> &'static str {
            "Stub sink"
        }

        fn probe<'a>(
            &'a self,
            _params: &'a SinkPluginProbeParams,
        ) -> BackendFuture<'a, SinkPluginProbeResult> {
            Box::pin(async {
                Ok(SinkPluginProbeResult {
                    guarantee_class: GuaranteeClass::Keyed,
                    delivered: BTreeMap::new(),
                })
            })
        }

        fn deliver<'a>(
            &'a self,
            _params: &'a SinkPluginDeliverParams,
        ) -> BackendFuture<'a, SinkPluginDeliverResult> {
            Box::pin(async {
                Ok(SinkPluginDeliverResult {
                    delivered: true,
                    superseded_run_epoch: None,
                    rejected: Vec::new(),
                })
            })
        }

        fn finish<'a>(
            &'a self,
            _params: &'a SinkPluginFinishParams,
        ) -> BackendFuture<'a, SinkPluginFinishResult> {
            Box::pin(async {
                Ok(SinkPluginFinishResult {
                    delivered: true,
                    superseded_run_epoch: None,
                })
            })
        }
    }

    #[test]
    fn hello_ping_and_probe_round_trip() {
        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let frames = [
                json!({
                    "jsonrpc": "2.0",
                    "id": 0,
                    "method": "hello",
                    "params": {
                        "protocol": { "min": "0.1", "max": "0.1" },
                        "product": "foxhound",
                        "network_level": "direct",
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "$/ping",
                    "params": {}
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "sink.probe",
                    "params": {
                        "run_id": "run-1",
                        "run_epoch": 1,
                        "write_mode": "append",
                    }
                }),
            ];
            let mut input = String::new();
            for frame in &frames {
                input.push_str(&serde_json::to_string(frame).unwrap());
                input.push('\n');
            }
            let mut out = Vec::new();
            serve(input.as_bytes(), &mut out, Arc::new(StubBackend))
                .await
                .unwrap();
            let replies: Vec<Value> = String::from_utf8(out)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            assert_eq!(replies.len(), 3);
            let hello: PluginHelloResult =
                serde_json::from_value(replies[0]["result"].clone()).unwrap();
            assert_eq!(hello.name, "goodfetch-plugin-sink-stub");
            assert_eq!(hello.network_level, NetworkLevel::Direct);
            assert_eq!(replies[1]["result"], json!({}));
            assert_eq!(replies[2]["result"]["guarantee_class"], json!("keyed"));
        });
    }
}
