//! ADR 0033 stdio JSON-RPC 2.0 server loop for `goodfetch-plugin-sink-mongodb`.
//!
//! Speaks strictly newline-delimited JSON-RPC 2.0 on stdout (never logs or
//! writes diagnostics there; all logging goes to stderr via `tracing`).
//! Handles `hello` (at [`NetworkLevel::Direct`]), `$/ping`, `$/cancel`,
//! `sink.probe`, `sink.deliver`, and `sink.finish`.

use std::collections::BTreeSet;
use std::io;

use goodfetch_protocol::foxhound::sink::{
    SINK_KIND, SINK_PLUGIN_DELIVER, SINK_PLUGIN_FINISH, SINK_PLUGIN_PROBE, SinkPluginDeliverParams,
    SinkPluginFinishParams, SinkPluginProbeParams,
};
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject};
use goodfetch_protocol::plugin::{
    CANCEL, DeclaredKind, HELLO, NetworkLevel, PING, PLUGIN_PROTOCOL, PLUGIN_PROTOCOL_UNSUPPORTED,
    PluginCancelParams, PluginHelloParams, PluginHelloResult, PluginPingResult,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader};

use crate::error::MongoSinkError;
use crate::mongo::MongoBackend;

/// Plugin name declared in `hello`.
pub(crate) const PLUGIN_NAME: &str = "goodfetch-plugin-sink-mongodb";
/// JSON-RPC predefined code for an unknown method.
const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC predefined code for invalid params.
const INVALID_PARAMS: i64 = -32602;
/// JSON-RPC predefined code for malformed JSON input.
const PARSE_ERROR: i64 = -32700;

/// Serves newline-delimited JSON-RPC 2.0 requests from `input` to `output`
/// until `input` reaches EOF.
///
/// # Errors
///
/// Returns an [`io::Error`] if reading `input` or writing `output` fails.
pub(crate) async fn serve<R, W>(
    input: R,
    mut output: W,
    backend: &mut MongoBackend,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = input.lines();
    while let Some(line) = lines.next_line().await? {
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
                    "error": { "code": PARSE_ERROR, "message": "invalid JSON-RPC message" }
                });
                write_json_line(&mut output, &reply).await?;
                continue;
            }
        };
        if let Some(reply) = handle_message(&message, backend).await {
            write_json_line(&mut output, &reply).await?;
        }
    }
    Ok(())
}

/// Convenience wrapper buffering an `AsyncRead` into [`serve`].
pub(crate) async fn serve_stdio<R, W>(
    input: R,
    output: W,
    backend: &mut MongoBackend,
) -> io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    serve(BufReader::new(input), output, backend).await
}

/// Processes one parsed JSON-RPC message, returning `Some(response)` for
/// requests and `None` for notifications (such as `$/cancel`).
pub(crate) async fn handle_message(message: &Value, backend: &mut MongoBackend) -> Option<Value> {
    let method = message.get("method").and_then(Value::as_str);
    let params = message.get("params").cloned().unwrap_or(Value::Null);

    if method == Some(CANCEL) {
        if let Ok(cancel) = serde_json::from_value::<PluginCancelParams>(params) {
            tracing::debug!(call_id = ?cancel.call_id, deadline = cancel.deadline, "received $/cancel");
        }
        return None;
    }

    let id = message.get("id")?.clone();
    let outcome = match method {
        Some(HELLO) => handle_hello(params),
        Some(PING) => Ok(serde_json::to_value(PluginPingResult::default())
            .expect("invariant: PluginPingResult serializes")),
        Some(SINK_PLUGIN_PROBE) => match serde_json::from_value::<SinkPluginProbeParams>(params) {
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
        Some(SINK_PLUGIN_DELIVER) => {
            match serde_json::from_value::<SinkPluginDeliverParams>(params) {
                Ok(p) => backend
                    .deliver(&p)
                    .await
                    .map(|r| serde_json::to_value(r).expect("invariant: deliver result serializes"))
                    .map_err(|err| error_to_value(&err)),
                Err(err) => Err(protocol_error(
                    INVALID_PARAMS,
                    &format!("invalid `sink.deliver` params: {err}"),
                )),
            }
        }
        Some(SINK_PLUGIN_FINISH) => {
            match serde_json::from_value::<SinkPluginFinishParams>(params) {
                Ok(p) => backend
                    .finish(&p)
                    .await
                    .map(|r| serde_json::to_value(r).expect("invariant: finish result serializes"))
                    .map_err(|err| error_to_value(&err)),
                Err(err) => Err(protocol_error(
                    INVALID_PARAMS,
                    &format!("invalid `sink.finish` params: {err}"),
                )),
            }
        }
        _ => Err(protocol_error(
            METHOD_NOT_FOUND,
            "method not supported by goodfetch-plugin-sink-mongodb",
        )),
    };

    Some(match outcome {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error }),
    })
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
    use goodfetch_protocol::plugin::{NetworkLevel, PluginHelloResult};
    use secrecy::SecretString;
    use serde_json::{Value, json};

    use super::{PLUGIN_NAME, serve};
    use crate::mongo::{DEFAULT_TARGET, MongoBackend, MongoConfig};

    fn test_backend() -> MongoBackend {
        MongoBackend::new(MongoConfig {
            uri: SecretString::from(String::new()),
            database: None,
            target: DEFAULT_TARGET.to_owned(),
        })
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
            let mut backend = test_backend();
            serve(wire_in.as_bytes(), &mut wire_out, &mut backend)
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
            let mut backend = test_backend();
            serve(wire_in.as_bytes(), &mut wire_out, &mut backend)
                .await
                .unwrap();
            let reply: Value = serde_json::from_slice(&wire_out).unwrap();
            assert_eq!(
                reply["error"]["data"]["code"],
                json!("plugin_protocol_unsupported")
            );
        });
    }
}
