//! `rmcp` stdio MCP runner wrapped in a `StrictStdout` JSON-RPC 2.0 framing
//! proxy under `trace` logging (ADRs 0068 and 0070).
#![expect(
    clippy::disallowed_methods,
    reason = "synchronous test-support helper reading MCP pair files"
)]

use std::future::Future;
use std::path::Path;
use std::process::Stdio;

use rmcp::ServiceExt as _;
use rmcp::model::{CallToolRequestParams, GetPromptRequestParams, ReadResourceRequestParams};
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader as AsyncBufReader,
};
use tokio::sync::oneshot;
use tokio_util::task::TaskTracker;

use crate::env::TestEnv;
use crate::strict_stdout::is_json_rpc;

use super::{DocsSamplesError, McpPair, materialize_sample};

/// Reads and materializes one MCP request/answer pair JSON file.
///
/// # Errors
/// Returns [`DocsSamplesError`] if the file cannot be read, contains the online
/// origin, or fails JSON parsing.
pub fn read_mcp_pair(
    source: &Path,
    work_dir: &Path,
    origin: &str,
) -> Result<McpPair, DocsSamplesError> {
    let name = source
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("pair.json");
    let target = work_dir.join(name);
    let contents = materialize_sample(source, &target, origin)?;
    serde_json::from_str(&contents).map_err(|err| DocsSamplesError::Json {
        path: source.to_path_buf(),
        source: err,
    })
}

/// Checks whether `actual` JSON matches every field specified in `expected`
/// (objects match by subset of keys; arrays and scalars match exactly).
#[must_use]
pub fn json_matches_expected(expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::Object(exp_map), Value::Object(act_map)) => exp_map.iter().all(|(k, v)| {
            act_map
                .get(k)
                .is_some_and(|act_v| json_matches_expected(v, act_v))
        }),
        (Value::Array(exp_arr), Value::Array(act_arr)) => {
            exp_arr.len() == act_arr.len()
                && exp_arr
                    .iter()
                    .zip(act_arr.iter())
                    .all(|(e, a)| json_matches_expected(e, a))
        }
        _ => expected == actual,
    }
}

fn validate_jsonrpc_line(line: &str) -> Result<(), String> {
    if line.is_empty()
        || line.starts_with(char::is_whitespace)
        || line.ends_with(char::is_whitespace)
    {
        return Err(format!("line is not framed JSON: {line:?}"));
    }
    let parsed: Value =
        serde_json::from_str(line).map_err(|err| format!("line is not JSON ({err}): {line:?}"))?;
    if !is_json_rpc(&parsed) {
        return Err(format!("line is not JSON-RPC 2.0: {line:?}"));
    }
    Ok(())
}

fn mcp_error_value(err: &rmcp::ServiceError) -> Result<Value, DocsSamplesError> {
    match err {
        rmcp::ServiceError::McpError(data) => Ok(json!({
            "error": {
                "code": data.code.0,
                "message": data.message,
                "data": data.data,
            }
        })),
        other => Err(DocsSamplesError::Mcp {
            message: format!("MCP transport/service error: {other}"),
        }),
    }
}

pub(super) async fn dispatch_mcp_request(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    request: &Value,
) -> Result<Value, DocsSamplesError> {
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .ok_or_else(|| DocsSamplesError::Mcp {
            message: "MCP request missing `method`".to_owned(),
        })?;
    match method {
        "tools/list" => match client.list_tools(None).await {
            Ok(list) => Ok(json!({ "result": serde_json::to_value(list)? })),
            Err(err) => mcp_error_value(&err),
        },
        "tools/call" => {
            let params = request.get("params").ok_or_else(|| DocsSamplesError::Mcp {
                message: "tools/call missing `params`".to_owned(),
            })?;
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| DocsSamplesError::Mcp {
                    message: "tools/call missing `params.name`".to_owned(),
                })?
                .to_owned();
            let arguments = params.get("arguments").and_then(Value::as_object).cloned();
            let mut call = CallToolRequestParams::new(name);
            if let Some(args) = arguments {
                call = call.with_arguments(args);
            }
            match client.call_tool(call).await {
                Ok(result) => Ok(json!({ "result": serde_json::to_value(result)? })),
                Err(err) => mcp_error_value(&err),
            }
        }
        "resources/list" => match client.list_resources(None).await {
            Ok(list) => Ok(json!({ "result": serde_json::to_value(list)? })),
            Err(err) => mcp_error_value(&err),
        },
        "resources/read" => {
            let uri = request
                .get("params")
                .and_then(|p| p.get("uri"))
                .and_then(Value::as_str)
                .ok_or_else(|| DocsSamplesError::Mcp {
                    message: "resources/read missing `params.uri`".to_owned(),
                })?
                .to_owned();
            match client
                .read_resource(ReadResourceRequestParams::new(uri))
                .await
            {
                Ok(res) => Ok(json!({ "result": serde_json::to_value(res)? })),
                Err(err) => mcp_error_value(&err),
            }
        }
        "prompts/list" => match client.list_prompts(None).await {
            Ok(list) => Ok(json!({ "result": serde_json::to_value(list)? })),
            Err(err) => mcp_error_value(&err),
        },
        "prompts/get" => {
            let params = request.get("params").ok_or_else(|| DocsSamplesError::Mcp {
                message: "prompts/get missing `params`".to_owned(),
            })?;
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| DocsSamplesError::Mcp {
                    message: "prompts/get missing `params.name`".to_owned(),
                })?
                .to_owned();
            let arguments = params.get("arguments").and_then(Value::as_object).cloned();
            let mut req = GetPromptRequestParams::new(name);
            if let Some(args) = arguments {
                req = req.with_arguments(args);
            }
            match client.get_prompt(req).await {
                Ok(res) => Ok(json!({ "result": serde_json::to_value(res)? })),
                Err(err) => mcp_error_value(&err),
            }
        }
        other => Err(DocsSamplesError::Mcp {
            message: format!("unsupported MCP docs sample method `{other}`"),
        }),
    }
}

pub(super) async fn with_strict_mcp_client<T, F, Fut>(
    env: &TestEnv,
    binary: &Path,
    run_session: F,
) -> Result<T, DocsSamplesError>
where
    F: FnOnce(rmcp::service::RunningService<rmcp::RoleClient, ()>) -> Fut,
    Fut: Future<Output = Result<T, DocsSamplesError>>,
{
    env.log_level("trace");
    let mut command = tokio::process::Command::new(binary);
    command
        .env_clear()
        .envs(env.env_os())
        .args(["mcp", "--attached"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|err| DocsSamplesError::Mcp {
        message: format!("starting {} mcp: {err}", binary.display()),
    })?;
    let child_stdin = child
        .stdin
        .take()
        .expect("invariant: child stdin was piped");
    let child_stdout = child
        .stdout
        .take()
        .expect("invariant: child stdout was piped");
    let mut child_stderr = child
        .stderr
        .take()
        .expect("invariant: child stderr was piped");

    let (client_side, mut proxy_side) = tokio::io::duplex(64 * 1024);
    let (violation_tx, violation_rx) = oneshot::channel::<Option<String>>();
    let (stderr_tx, stderr_rx) = oneshot::channel::<String>();
    let tasks = TaskTracker::new();

    tasks.spawn(async move {
        let mut reader = AsyncBufReader::new(child_stdout).lines();
        let mut violation = None;
        while let Ok(Some(line)) = reader.next_line().await {
            if let Err(reason) = validate_jsonrpc_line(&line) {
                violation = Some(reason);
                break;
            }
            if proxy_side.write_all(line.as_bytes()).await.is_err()
                || proxy_side.write_all(b"\n").await.is_err()
            {
                break;
            }
        }
        let _ = violation_tx.send(violation);
    });

    tasks.spawn(async move {
        let mut buf = Vec::new();
        let _ = child_stderr.read_to_end(&mut buf).await;
        let _ = stderr_tx.send(String::from_utf8_lossy(&buf).into_owned());
    });
    tasks.close();

    let outcome = match ().serve((client_side, child_stdin)).await {
        Ok(client) => run_session(client).await,
        Err(err) => Err(DocsSamplesError::Mcp {
            message: format!("initializing rmcp client: {err}"),
        }),
    };

    let _ = child.kill().await;
    let _ = child.wait().await;
    tasks.wait().await;

    let stderr_text = stderr_rx.await.unwrap_or_default();
    let suffix = if stderr_text.trim().is_empty() {
        String::new()
    } else {
        format!("\nstderr:\n{stderr_text}")
    };
    if let Ok(Some(reason)) = violation_rx.await {
        return Err(DocsSamplesError::StrictStdoutViolation {
            message: format!("{reason}{suffix}"),
        });
    }
    outcome.map_err(|err| match err {
        DocsSamplesError::Mcp { message } => DocsSamplesError::Mcp {
            message: format!("{message}{suffix}"),
        },
        other => other,
    })
}

/// Plays one or more MCP requests through `rmcp` over stdio against `binary`
/// (`mcp --attached`), with `env.log_level("trace")` and a strict JSON-RPC
/// stdout framing proxy (ADR 0070, `docs/testing/shared-helpers.md`).
///
/// # Errors
/// Returns [`DocsSamplesError`] on spawn, handshake, framing, or dispatch failure.
pub async fn play_mcp_requests(
    env: &TestEnv,
    binary: &Path,
    requests: &[Value],
) -> Result<Vec<Value>, DocsSamplesError> {
    with_strict_mcp_client(env, binary, |client| async move {
        let mut responses = Vec::with_capacity(requests.len());
        let mut dispatch_res = Ok(());
        for req in requests {
            match dispatch_mcp_request(&client, req).await {
                Ok(resp) => responses.push(resp),
                Err(err) => {
                    dispatch_res = Err(err);
                    break;
                }
            }
        }
        let _ = client.cancel().await;
        dispatch_res.map(|()| responses)
    })
    .await
}

/// Plays a single [`McpPair`] request through `rmcp` over `StrictStdout`-framed
/// stdio under `trace` logging.
///
/// # Errors
/// Returns [`DocsSamplesError`] on spawn, handshake, framing, or dispatch failure.
pub async fn play_mcp_pair(
    env: &TestEnv,
    binary: &Path,
    pair: &McpPair,
) -> Result<Value, DocsSamplesError> {
    let mut responses = play_mcp_requests(env, binary, std::slice::from_ref(&pair.request)).await?;
    responses.pop().ok_or_else(|| DocsSamplesError::Mcp {
        message: "rmcp returned no response".to_owned(),
    })
}
