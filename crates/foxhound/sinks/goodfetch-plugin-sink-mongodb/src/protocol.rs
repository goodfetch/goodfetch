//! ADR 0033 stdio JSON-RPC 2.0 server loop for `goodfetch-plugin-sink-mongodb`.
//!
//! Speaks strictly newline-delimited JSON-RPC 2.0 on stdout (never logs or
//! writes diagnostics there; all logging goes to stderr via `tracing`).
//! Handles `hello` (at [`NetworkLevel::Direct`]), `$/ping`, `$/cancel`,
//! `sink.probe`, `sink.deliver`, and `sink.finish`.
//!
//! Enforces bounded line reads ([`MAX_LINE_BYTES`], matching
//! `goodfetch-engine::framing::MAX_MESSAGE_BYTES`) and runs `sink.*` calls
//! concurrently so `$/ping` and `$/cancel` are never head-of-line blocked and
//! `$/cancel` actively cancels in-flight MongoDB futures.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;

use futures_util::stream::{FuturesUnordered, StreamExt as _};
use goodfetch_protocol::foxhound::sink::{
    SINK_KIND, SINK_PLUGIN_DELIVER, SINK_PLUGIN_FINISH, SINK_PLUGIN_PROBE, SinkPluginDeliverParams,
    SinkPluginFinishParams, SinkPluginProbeParams,
};
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject, RequestId};
use goodfetch_protocol::plugin::{
    CANCEL, DeclaredKind, HELLO, NetworkLevel, PING, PLUGIN_PROTOCOL, PLUGIN_PROTOCOL_UNSUPPORTED,
    PluginCancelParams, PluginHelloParams, PluginHelloResult, PluginPingResult,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::sync::oneshot;

use crate::error::MongoSinkError;
use crate::mongo::MongoBackend;

/// Plugin name declared in `hello`.
pub(crate) const PLUGIN_NAME: &str = "goodfetch-plugin-sink-mongodb";
/// Maximum accepted NDJSON frame length in bytes (matches `goodfetch-engine`'s
/// 16 MiB `MAX_MESSAGE_BYTES`, ADRs 0033 and 0067).
pub(crate) const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
/// JSON-RPC predefined code for an invalid request object or oversized frame.
const INVALID_REQUEST: i64 = -32600;
/// JSON-RPC predefined code for an unknown method.
const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC predefined code for invalid params.
const INVALID_PARAMS: i64 = -32602;
/// JSON-RPC predefined code for malformed JSON input.
const PARSE_ERROR: i64 = -32700;

type InFlightFuture = Pin<Box<dyn Future<Output = (Option<RequestId>, Option<Value>)>>>;

enum LineRead {
    Eof,
    Line(String),
    TooLong,
    InvalidUtf8,
}

/// Serves newline-delimited JSON-RPC 2.0 requests from `input` to `output`
/// until `input` reaches EOF and all in-flight operations complete.
///
/// # Errors
///
/// Returns an [`io::Error`] if reading `input` or writing `output` fails.
pub(crate) async fn serve<R, W>(input: R, output: W, backend: Arc<MongoBackend>) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    serve_with_limit(input, output, backend, MAX_LINE_BYTES).await
}

async fn serve_with_limit<R, W>(
    mut input: R,
    mut output: W,
    backend: Arc<MongoBackend>,
    max_line_bytes: usize,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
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

/// Convenience wrapper buffering an `AsyncRead` into [`serve`].
///
/// # Errors
///
/// Returns an [`io::Error`] if reading `input` or writing `output` fails.
///
/// # Cancel safety
///
/// Dropping the returned future stops polling `input`, `output`, and any
/// in-flight `sink.*` operations; buffered unread bytes inside the internal
/// `BufReader` are discarded and any response partially written to `output`
/// is not resumed. The server loop is intended to run to EOF or process
/// termination rather than inside a repeated `select!` loop.
pub async fn serve_stdio<R, W>(input: R, output: W, backend: Arc<MongoBackend>) -> io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    serve(BufReader::new(input), output, backend).await
}

/// Cancel-safe bounded `\n`-delimited line reader that never allocates beyond
/// `max_bytes` even if an adversarial peer sends gigabytes without newlines.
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

    /// Reads the next bounded line. Cancel-safe: partial bytes stay in `self`
    /// if the future is dropped by `tokio::select!`.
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

async fn dispatch_message<W: AsyncWrite + Unpin>(
    message: &Value,
    backend: &Arc<MongoBackend>,
    output: &mut W,
    in_flight: &mut FuturesUnordered<InFlightFuture>,
    cancel_tokens: &mut BTreeMap<RequestId, oneshot::Sender<()>>,
) -> io::Result<()> {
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
        // Unrecognized notification without an `id`: no reply per JSON-RPC 2.0.
        return Ok(());
    };

    // Fast-path synchronous protocol control methods immediately so `$/ping`
    // and `hello` are never blocked behind slow MongoDB network calls.
    match method {
        Some(HELLO) => {
            let reply = reply_envelope(&id_val, handle_hello(params));
            return write_json_line(output, &reply).await;
        }
        Some(PING) => {
            let result = serde_json::to_value(PluginPingResult::default())
                .expect("invariant: PluginPingResult serializes");
            let reply = reply_envelope(&id_val, Ok(result));
            return write_json_line(output, &reply).await;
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
                        tracing::debug!(id = ?id_val, method = %method_owned, "cancelled in-flight MongoDB operation");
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
                    "method not supported by goodfetch-plugin-sink-mongodb",
                )),
            );
            write_json_line(output, &reply).await
        }
    }
}

async fn execute_sink_method(
    method: String,
    params: Value,
    backend: Arc<MongoBackend>,
) -> Result<Value, Value> {
    match method.as_str() {
        SINK_PLUGIN_PROBE => match serde_json::from_value::<SinkPluginProbeParams>(params) {
            Ok(p) => backend
                .probe(&p)
                .await
                .map(|r| serde_json::to_value(r).expect("invariant: probe result serializes"))
                .map_err(|err| error_to_value(&err)),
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
                .map_err(|err| error_to_value(&err)),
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
                .map_err(|err| error_to_value(&err)),
            Err(err) => Err(protocol_error(
                INVALID_PARAMS,
                &format!("invalid `sink.finish` params: {err}"),
            )),
        },
        _ => Err(protocol_error(
            METHOD_NOT_FOUND,
            "method not supported by goodfetch-plugin-sink-mongodb",
        )),
    }
}

fn reply_envelope(id: &Value, outcome: Result<Value, Value>) -> Value {
    match outcome {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error }),
    }
}

fn handle_hello(params: Value) -> Result<Value, Value> {
    let params: PluginHelloParams = serde_json::from_value(params)
        .map_err(|_| protocol_error(INVALID_PARAMS, "invalid `hello` params"))?;
    let Some(protocol_version) = PLUGIN_PROTOCOL.newest_shared(params.protocol) else {
        let refusal = ErrorObject {
            code: PLUGIN_PROTOCOL_UNSUPPORTED.group.json_rpc_class(),
            message: format!(
                "{PLUGIN_NAME} speaks plugin protocol {PLUGIN_PROTOCOL}, and the starter {}",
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
        name: PLUGIN_NAME.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        kinds: vec![DeclaredKind {
            kind: SINK_KIND,
            capabilities: vec!["deliver".to_owned()],
        }],
        hook_stages: BTreeSet::new(),
        content_types: BTreeSet::new(),
        network_level: NetworkLevel::Direct,
    };
    Ok(serde_json::to_value(result).expect("invariant: PluginHelloResult serializes"))
}

fn error_to_value(err: &MongoSinkError) -> Value {
    serde_json::to_value(err.to_error_object()).expect("invariant: ErrorObject serializes")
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
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_protocol::plugin::{NetworkLevel, PluginHelloResult};
    use secrecy::SecretString;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    use super::{INVALID_REQUEST, PLUGIN_NAME, serve, serve_with_limit};
    use crate::mongo::{DEFAULT_TARGET, MongoBackend, MongoConfig};

    fn test_backend() -> Arc<MongoBackend> {
        Arc::new(MongoBackend::new(MongoConfig {
            uri: SecretString::from(String::new()),
            database: None,
            target: DEFAULT_TARGET.to_owned(),
        }))
    }

    fn block_on<F: std::future::Future>(fut: F) -> F::Output {
        goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(fut)
    }

    #[test]
    fn hello_ping_cancel_and_unknown_method_speak_strict_json_rpc() {
        block_on(async {
            let input_lines = [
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
                    "method": "$/cancel",
                    "params": { "call_id": 99, "deadline": true }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "sink.nonexistent",
                    "params": {}
                }),
            ];
            let mut wire_in = String::new();
            for line in &input_lines {
                wire_in.push_str(&serde_json::to_string(line).unwrap());
                wire_in.push('\n');
            }

            let mut wire_out = Vec::new();
            let backend = test_backend();
            serve(wire_in.as_bytes(), &mut wire_out, backend)
                .await
                .unwrap();

            let text = String::from_utf8(wire_out).unwrap();
            let replies: Vec<Value> = text
                .lines()
                .map(|l| serde_json::from_str::<Value>(l).unwrap())
                .collect();
            // Notification $/cancel emits no reply; 3 requests emit 3 replies.
            assert_eq!(replies.len(), 3, "{replies:?}");

            let hello: PluginHelloResult =
                serde_json::from_value(replies[0]["result"].clone()).unwrap();
            assert_eq!(hello.name, PLUGIN_NAME);
            assert_eq!(hello.version, env!("CARGO_PKG_VERSION"));
            assert_eq!(hello.network_level, NetworkLevel::Direct);
            assert_eq!(hello.kinds.len(), 1);
            assert_eq!(hello.kinds[0].kind.as_str(), "sink");

            assert_eq!(replies[1]["id"], json!(1));
            assert_eq!(replies[1]["result"], json!({}));

            assert_eq!(replies[2]["id"], json!(2));
            assert_eq!(replies[2]["error"]["code"], json!(-32601));
        });
    }

    #[test]
    fn hello_refuses_incompatible_protocol_range() {
        block_on(async {
            let wire_in = format!(
                "{}\n",
                json!({
                    "jsonrpc": "2.0",
                    "id": 0,
                    "method": "hello",
                    "params": {
                        "protocol": { "min": "9.0", "max": "9.1" },
                        "product": "foxhound",
                        "network_level": "direct",
                    }
                })
            );
            let mut wire_out = Vec::new();
            let backend = test_backend();
            serve(wire_in.as_bytes(), &mut wire_out, backend)
                .await
                .unwrap();
            let reply: Value = serde_json::from_slice(&wire_out).unwrap();
            assert_eq!(
                reply["error"]["data"]["code"],
                json!("plugin_protocol_unsupported")
            );
        });
    }

    #[test]
    fn non_object_json_frames_return_invalid_request() {
        block_on(async {
            let wire_in = "123\n[]\n\"str\"\n";
            let mut wire_out = Vec::new();
            let backend = test_backend();
            serve(wire_in.as_bytes(), &mut wire_out, backend)
                .await
                .unwrap();
            let text = String::from_utf8(wire_out).unwrap();
            let replies: Vec<Value> = text
                .lines()
                .map(|l| serde_json::from_str::<Value>(l).unwrap())
                .collect();
            assert_eq!(replies.len(), 3, "{replies:?}");
            for reply in replies {
                assert_eq!(reply["error"]["code"], json!(INVALID_REQUEST));
            }
        });
    }

    #[test]
    fn oversized_stdin_line_is_rejected_and_server_recovers() {
        block_on(async {
            let huge = "x".repeat(512);
            let ping = json!({ "jsonrpc": "2.0", "id": 7, "method": "$/ping", "params": {} });
            let wire_in = format!("{huge}\n{ping}\n");
            let mut wire_out = Vec::new();
            let backend = test_backend();
            serve_with_limit(wire_in.as_bytes(), &mut wire_out, backend, 128)
                .await
                .unwrap();
            let text = String::from_utf8(wire_out).unwrap();
            let replies: Vec<Value> = text
                .lines()
                .map(|l| serde_json::from_str::<Value>(l).unwrap())
                .collect();
            assert_eq!(replies.len(), 2, "{replies:?}");
            assert_eq!(replies[0]["error"]["code"], json!(INVALID_REQUEST));
            assert_eq!(replies[1]["id"], json!(7));
            assert_eq!(replies[1]["result"], json!({}));
        });
    }

    #[test]
    #[expect(
        clippy::disallowed_types,
        reason = "unit test binds a loopback stall listener to prove $/ping and $/cancel are not head-of-line blocked"
    )]
    fn ping_and_cancel_are_not_head_of_line_blocked_by_stalled_mongodb_op() {
        block_on(async {
            // Bind a TCP listener that accepts and never replies so MongoDB
            // `hello` stalls for CONNECT_TIMEOUT (5s) unless cancelled.
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();

            let backend = Arc::new(MongoBackend::new(MongoConfig {
                uri: SecretString::from(format!(
                    "mongodb://{addr}/goodfetch?directConnection=true"
                )),
                database: Some("goodfetch".to_owned()),
                target: DEFAULT_TARGET.to_owned(),
            }));

            let (mut client_in, server_in) = tokio::io::duplex(8192);
            let (server_out, client_out) = tokio::io::duplex(8192);

            let run_server = async move {
                serve(BufReader::new(server_in), server_out, backend)
                    .await
                    .unwrap();
            };

            let run_client = async move {
                let mut reader = BufReader::new(client_out).lines();
                let probe = json!({
                    "jsonrpc": "2.0",
                    "id": 10,
                    "method": "sink.probe",
                    "params": { "run_id": "r", "run_epoch": 1, "write_mode": "append" }
                });
                let ping = json!({
                    "jsonrpc": "2.0",
                    "id": 11,
                    "method": "$/ping",
                    "params": {}
                });
                let cancel = json!({
                    "jsonrpc": "2.0",
                    "method": "$/cancel",
                    "params": { "call_id": 10, "deadline": true }
                });

                client_in
                    .write_all(format!("{probe}\n{ping}\n").as_bytes())
                    .await
                    .unwrap();

                // $/ping must reply immediately well below CONNECT_TIMEOUT (5s).
                let ping_line = tokio::time::timeout(Duration::from_secs(1), reader.next_line())
                    .await
                    .expect("$/ping must not be head-of-line blocked by stalled probe")
                    .unwrap()
                    .expect("ping reply");
                let ping_reply: Value = serde_json::from_str(&ping_line).unwrap();
                assert_eq!(ping_reply["id"], json!(11));
                assert_eq!(ping_reply["result"], json!({}));

                // $/cancel must abort the stalled probe so EOF exits promptly
                // (well below the 5s server_selection_timeout).
                client_in
                    .write_all(format!("{cancel}\n").as_bytes())
                    .await
                    .unwrap();
                drop(client_in);

                let eof = tokio::time::timeout(Duration::from_secs(1), reader.next_line())
                    .await
                    .expect("$/cancel must abort stalled probe promptly")
                    .unwrap();
                assert!(
                    eof.is_none(),
                    "cancelled probe should emit no late reply, got {eof:?}"
                );
            };

            // Keep the listener bound so incoming TCP connections stall without replying.
            let _listener_guard = listener;
            tokio::join!(run_server, run_client);
        });
    }
}
