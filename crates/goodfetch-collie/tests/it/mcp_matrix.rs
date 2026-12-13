//! Rust `rmcp` MCP client matrix tests (ADR 0070, ticket #416):
//! drives `goodfetch-collie mcp` across all four supported MCP revisions
//! (`2025-03-26`, `2025-06-18`, `2025-11-25`, `2026-07-28`) over stdio (with
//! strict JSON-RPC stdout framing under `trace` logging) and Streamable HTTP
//! against a real local Proving ground, plus version-negotiation edge cases
//! and failure-catching proofs.
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests spawn Collie, configure trace logging, and poll the local Proving ground"
)]
#![expect(
    clippy::too_many_lines,
    reason = "end-to-end matrix cell exercises handshake, tools/list, Effect + Read against Proving ground, cancel, and docs read"
)]

use std::io::{BufRead as _, BufReader, Read as _};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_test_support::{ProvingGround, StrictStdout, Suite, TestEnv, Variables};
use rmcp::ClientHandler;
use rmcp::model::{
    CallToolRequestParams, CancelledNotificationParam, ClientConfig, ProtocolVersion,
    ReadResourceRequestParams, ResourceContents,
};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt as _, RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rstest::rstest;
use serde_json::{Map, Value, json};
use tokio::io::{
    AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader as AsyncBufReader,
};
use tokio_util::task::TaskTracker;

use crate::COLLIE;

const MATRIX_SEED: u64 = 416;
const PROTOCOL_VERSION_META_KEY: &str = "io.modelcontextprotocol/protocolVersion";

#[derive(Clone, Copy, Debug)]
enum TransportKind {
    Stdio,
    Http,
}

impl TransportKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
        }
    }
}

#[derive(Clone, Debug)]
struct PinnedClient {
    version: ProtocolVersion,
}

impl ClientHandler for PinnedClient {
    fn get_info(&self) -> ClientConfig {
        let mut info = ClientConfig::default();
        info.protocol_version = self.version.clone();
        info
    }
}

fn cell_error(transport: TransportKind, revision: &str, detail: impl std::fmt::Display) -> String {
    format!("[rmcp / {} / {revision}] {detail}", transport.as_str())
}

fn parse_revision(revision: &str) -> ProtocolVersion {
    match revision {
        "2025-03-26" => ProtocolVersion::V_2025_03_26,
        "2025-06-18" => ProtocolVersion::V_2025_06_18,
        "2025-11-25" => ProtocolVersion::V_2025_11_25,
        "2026-07-28" => ProtocolVersion::V_2026_07_28,
        other => panic!("unsupported test revision: {other}"),
    }
}

fn write_trace_config(env: &TestEnv, pg: Option<&ProvingGround>) {
    use std::fmt::Write as _;

    let config_dir = env.home().join("0.0");
    std::fs::create_dir_all(&config_dir).unwrap();
    let mut text = String::from("version = \"0.1\"\n\n[settings.log]\nlevel = \"trace\"\n\n");
    if let Some(pg) = pg {
        let resolve = pg.description().resolve;
        let ranges: Vec<String> = resolve
            .keys()
            .map(|h| serde_json::to_string(h).unwrap())
            .collect();
        let _ = writeln!(
            text,
            "[settings.egress]\nprivate_ranges = [{}]\n",
            ranges.join(", ")
        );
        text.push_str("[settings.network.resolve]\n");
        for (host, addr) in &resolve {
            let _ = writeln!(
                text,
                "{} = [{}]",
                serde_json::to_string(host).unwrap(),
                serde_json::to_string(addr).unwrap()
            );
        }
    }
    std::fs::write(config_dir.join("configuration.toml"), text).unwrap();
}

fn validate_jsonrpc_line(line: &str) -> Result<(), String> {
    if line.is_empty() || line != line.trim() {
        return Err(format!("empty or whitespace-padded stdout line: {line:?}"));
    }
    let parsed: Value = serde_json::from_str(line)
        .map_err(|err| format!("invalid JSON on stdout: {err}: {line:?}"))?;
    let Some(obj) = parsed.as_object() else {
        return Err(format!("stdout JSON is not an object: {line:?}"));
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(format!("stdout JSON missing jsonrpc: '2.0': {line:?}"));
    }
    Ok(())
}

fn extract_structured(
    result: &rmcp::model::CallToolResult,
    label: &str,
) -> Result<Map<String, Value>, String> {
    if result.is_error == Some(true) {
        return Err(format!("{label}: tool returned isError=true: {result:?}"));
    }
    if let Some(Value::Object(map)) = &result.structured_content {
        return Ok(map.clone());
    }
    for block in &result.content {
        if let Some(text) = block.as_text()
            && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text.text)
        {
            return Ok(map);
        }
    }
    Err(format!("{label}: missing structuredContent and JSON text"))
}

fn reqwest_client() -> reqwest::Client {
    #[expect(
        deprecated,
        reason = "rustls 0.23.48 deprecated ring::default_provider for lacking post-quantum algorithms; workspace uses ring rather than aws-lc-rs"
    )]
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(rustls::RootCertStore::empty())
    .with_no_client_auth();
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap()
}

async fn proving_ground_start_url(pg: &ProvingGround, task_id: &str) -> String {
    let client = reqwest_client();
    let body: Value = client
        .get(format!("http://{}/tasks", pg.address()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    body["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"].as_str() == Some(task_id))
        .and_then(|t| t["start_url"].as_str())
        .expect("catalog/2 start_url present")
        .to_owned()
}

fn proving_ground_observation_count(pg: &ProvingGround) -> usize {
    pg.received_requests()
        .expect("read Proving ground requests")
        .of_the_case()
        .count()
}

async fn exercise_rmcp_client(
    client: &RunningService<RoleClient, PinnedClient>,
    transport: TransportKind,
    revision: &str,
    pg: &ProvingGround,
) -> Result<(), String> {
    let expected = parse_revision(revision);
    let negotiated = client
        .peer_info()
        .map(|info| info.protocol_version.clone())
        .ok_or_else(|| cell_error(transport, revision, "missing peer_info after connect"))?;
    if negotiated != expected {
        return Err(cell_error(
            transport,
            revision,
            format!("expected negotiated version {expected}, got {negotiated}"),
        ));
    }

    // 1. tools/list
    let tools = client
        .list_all_tools()
        .await
        .map_err(|err| cell_error(transport, revision, format!("list_all_tools failed: {err}")))?;
    for required in [
        "run_start",
        "run_new_session",
        "session_new_page",
        "page_goto",
        "page_formats",
        "run_report",
        "run_finish",
    ] {
        if !tools.iter().any(|t| t.name == required) {
            return Err(cell_error(
                transport,
                revision,
                format!("tools/list missing `{required}`"),
            ));
        }
    }

    // 2. Effect + Read tools against the Proving ground
    let start_url = proving_ground_start_url(pg, "catalog/2").await;
    let obs_before = proving_ground_observation_count(pg);

    let resolve_map: Map<String, Value> = pg
        .description()
        .resolve
        .iter()
        .map(|(host, addr)| (host.clone(), json!([addr])))
        .collect();
    let mut run_start_args = Map::new();
    run_start_args.insert(
        "settings".to_owned(),
        json!({ "network": { "resolve": resolve_map } }),
    );
    let started = client
        .call_tool(CallToolRequestParams::new("run_start").with_arguments(run_start_args))
        .await
        .map_err(|err| cell_error(transport, revision, format!("run_start failed: {err}")))?;
    let started_map = extract_structured(&started, "run_start")
        .map_err(|err| cell_error(transport, revision, err))?;
    let run_id = started_map
        .get("run_id")
        .and_then(Value::as_str)
        .ok_or_else(|| cell_error(transport, revision, "run_start missing run_id"))?
        .to_owned();

    let mut new_session_args = Map::new();
    new_session_args.insert("run_id".to_owned(), Value::String(run_id.clone()));
    let sess = client
        .call_tool(CallToolRequestParams::new("run_new_session").with_arguments(new_session_args))
        .await
        .map_err(|err| {
            cell_error(
                transport,
                revision,
                format!("run_new_session failed: {err}"),
            )
        })?;
    let session_id = extract_structured(&sess, "run_new_session")
        .map_err(|err| cell_error(transport, revision, err))?
        .get("session_id")
        .and_then(Value::as_str)
        .ok_or_else(|| cell_error(transport, revision, "run_new_session missing session_id"))?
        .to_owned();

    let mut new_page_args = Map::new();
    new_page_args.insert("session_id".to_owned(), Value::String(session_id));
    let opened = client
        .call_tool(CallToolRequestParams::new("session_new_page").with_arguments(new_page_args))
        .await
        .map_err(|err| {
            cell_error(
                transport,
                revision,
                format!("session_new_page failed: {err}"),
            )
        })?;
    let page_id = extract_structured(&opened, "session_new_page")
        .map_err(|err| cell_error(transport, revision, err))?
        .get("page_id")
        .and_then(Value::as_str)
        .ok_or_else(|| cell_error(transport, revision, "session_new_page missing page_id"))?
        .to_owned();

    // Effect: page_goto against the Proving ground
    let mut goto_args = Map::new();
    goto_args.insert("page_id".to_owned(), Value::String(page_id.clone()));
    goto_args.insert("url".to_owned(), Value::String(start_url));
    let navigated = client
        .call_tool(CallToolRequestParams::new("page_goto").with_arguments(goto_args))
        .await
        .map_err(|err| cell_error(transport, revision, format!("page_goto failed: {err}")))?;
    let _ = extract_structured(&navigated, "page_goto")
        .map_err(|err| cell_error(transport, revision, err))?;

    // Read tool: page_read against the Proving ground
    let mut read_args = Map::new();
    read_args.insert("page_id".to_owned(), Value::String(page_id));
    read_args.insert(
        "fields".to_owned(),
        json!({ "name": { "locator": { "kind": "css", "selector": "h1.name" } } }),
    );
    let read_res = client
        .call_tool(CallToolRequestParams::new("page_read").with_arguments(read_args))
        .await
        .map_err(|err| cell_error(transport, revision, format!("page_read failed: {err}")))?;
    let read_map = extract_structured(&read_res, "page_read")
        .map_err(|err| cell_error(transport, revision, err))?;
    let text = read_map
        .get("values")
        .and_then(|v| v.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if text.trim().is_empty() {
        return Err(cell_error(
            transport,
            revision,
            "page_read returned empty value for Proving ground page",
        ));
    }

    let obs_after = proving_ground_observation_count(pg);
    if obs_after <= obs_before {
        return Err(cell_error(
            transport,
            revision,
            format!("Proving ground recorded no request (before={obs_before}, after={obs_after})"),
        ));
    }

    // 3. Cancel a long call (`run_report` on a still-live Run)
    let mut report_args = Map::new();
    report_args.insert("run_id".to_owned(), Value::String(run_id.clone()));
    let handle = client
        .send_cancellable_request(
            rmcp::model::ClientRequest::CallToolRequest(rmcp::model::CallToolRequest::new(
                CallToolRequestParams::new("run_report").with_arguments(report_args),
            )),
            rmcp::service::PeerRequestOptions::no_options(),
        )
        .await
        .map_err(|err| {
            cell_error(
                transport,
                revision,
                format!("send run_report failed: {err}"),
            )
        })?;
    let request_id = handle.id.clone();
    tokio::time::sleep(Duration::from_millis(150)).await;
    client
        .peer()
        .notify_cancelled(CancelledNotificationParam::new(
            Some(request_id),
            Some("matrix cancel test".to_owned()),
        ))
        .await
        .map_err(|err| {
            cell_error(
                transport,
                revision,
                format!("notify_cancelled failed: {err}"),
            )
        })?;
    match tokio::time::timeout(Duration::from_secs(5), handle.await_response()).await {
        Ok(Err(_)) => {}
        Ok(Ok(reply)) => {
            return Err(cell_error(
                transport,
                revision,
                format!("run_report on a live Run unexpectedly succeeded after cancel: {reply:?}"),
            ));
        }
        Err(_) => {
            return Err(cell_error(
                transport,
                revision,
                "cancelled run_report timed out after 5s instead of cancelling cleanly",
            ));
        }
    }

    // Finish the Run to confirm session health after cancel
    let mut finish_args = Map::new();
    finish_args.insert("run_id".to_owned(), Value::String(run_id));
    let finished = client
        .call_tool(CallToolRequestParams::new("run_finish").with_arguments(finish_args))
        .await
        .map_err(|err| cell_error(transport, revision, format!("run_finish failed: {err}")))?;
    let _ = extract_structured(&finished, "run_finish")
        .map_err(|err| cell_error(transport, revision, err))?;

    // 4. Read a docs resource
    let resources = client.list_all_resources().await.map_err(|err| {
        cell_error(
            transport,
            revision,
            format!("list_all_resources failed: {err}"),
        )
    })?;
    if !resources
        .iter()
        .any(|r| r.uri == "goodfetch://docs/llms.txt")
    {
        return Err(cell_error(
            transport,
            revision,
            "resources/list missing `goodfetch://docs/llms.txt`",
        ));
    }
    let docs = client
        .read_resource(ReadResourceRequestParams::new("goodfetch://docs/llms.txt"))
        .await
        .map_err(|err| cell_error(transport, revision, format!("read_resource failed: {err}")))?;
    let docs_text = docs
        .contents
        .iter()
        .find_map(|item| match item {
            ResourceContents::TextResourceContents { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .unwrap_or("");
    if !docs_text.contains("Goodfetch Collie") {
        return Err(cell_error(
            transport,
            revision,
            format!("docs resource missing expected title: {docs_text:?}"),
        ));
    }

    Ok(())
}

fn run_rmcp_matrix_cell(
    binary: &str,
    base_args: &[&str],
    transport: TransportKind,
    revision: &str,
    pg: &ProvingGround,
) -> Result<(), String> {
    let env = TestEnv::new();
    write_trace_config(&env, Some(pg));
    let version = parse_revision(revision);
    let lifecycle = if version == ProtocolVersion::V_2026_07_28 {
        ClientLifecycleMode::Discover {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        }
    } else {
        ClientLifecycleMode::Initialize
    };

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    match transport {
        TransportKind::Stdio => rt.block_on(async {
            let mut command = tokio::process::Command::new(binary);
            command
                .env_clear()
                .envs(env.env_os())
                .args(base_args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = command
                .spawn()
                .map_err(|err| cell_error(transport, revision, format!("spawn failed: {err}")))?;
            let child_stdin = child.stdin.take().unwrap();
            let child_stdout = child.stdout.take().unwrap();
            let mut child_stderr = child.stderr.take().unwrap();

            // StrictStdout framing proxy: every line emitted on child stdout
            // must be valid JSON-RPC 2.0 before forwarding to rmcp, while
            // stderr is kept apart and attached to any failure diagnostic.
            let (client_side, mut proxy_side) = tokio::io::duplex(64 * 1024);
            let violation: Arc<goodfetch_engine::sync::AsyncMutex<Option<String>>> =
                Arc::new(goodfetch_engine::sync::AsyncMutex::new(None));
            let stderr_buf: Arc<goodfetch_engine::sync::AsyncMutex<String>> =
                Arc::new(goodfetch_engine::sync::AsyncMutex::new(String::new()));
            let tasks = TaskTracker::new();

            let violation_clone = Arc::clone(&violation);
            tasks.spawn(async move {
                let mut reader = AsyncBufReader::new(child_stdout).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    if let Err(reason) = validate_jsonrpc_line(&line) {
                        *violation_clone.lock().await = Some(reason);
                        break;
                    }
                    if proxy_side.write_all(line.as_bytes()).await.is_err()
                        || proxy_side.write_all(b"\n").await.is_err()
                    {
                        break;
                    }
                }
            });

            let stderr_clone = Arc::clone(&stderr_buf);
            tasks.spawn(async move {
                let mut buf = Vec::new();
                let _ = child_stderr.read_to_end(&mut buf).await;
                *stderr_clone.lock().await = String::from_utf8_lossy(&buf).into_owned();
            });
            tasks.close();

            let handler = PinnedClient { version };
            let client = match handler
                .serve_with_lifecycle((client_side, child_stdin), lifecycle)
                .await
            {
                Ok(client) => client,
                Err(err) => {
                    let _ = child.kill().await;
                    tasks.wait().await;
                    let strict_msg = violation.lock().await.clone();
                    let stderr_text = stderr_buf.lock().await.clone();
                    let suffix = if stderr_text.trim().is_empty() {
                        String::new()
                    } else {
                        format!("\nstderr:\n{stderr_text}")
                    };
                    return Err(match strict_msg {
                        Some(reason) => cell_error(
                            transport,
                            revision,
                            format!("StrictStdout violation: {reason}{suffix}"),
                        ),
                        None => cell_error(
                            transport,
                            revision,
                            format!("connect failed: {err}{suffix}"),
                        ),
                    });
                }
            };

            let outcome = exercise_rmcp_client(&client, transport, revision, pg).await;
            let _ = client.cancel().await;
            let _ = child.kill().await;
            tasks.wait().await;
            let stderr_text = stderr_buf.lock().await.clone();
            let suffix = if stderr_text.trim().is_empty() {
                String::new()
            } else {
                format!("\nstderr:\n{stderr_text}")
            };
            if let Some(reason) = violation.lock().await.clone() {
                return Err(cell_error(
                    transport,
                    revision,
                    format!("StrictStdout violation: {reason}{suffix}"),
                ));
            }
            outcome.map_err(|err| format!("{err}{suffix}"))
        }),
        TransportKind::Http => {
            let mut command = std::process::Command::new(binary);
            command
                .env_clear()
                .envs(env.env_os())
                .args(base_args)
                .args(["--http", "127.0.0.1:0"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let process = env
                .spawn(&mut command)
                .map_err(|err| cell_error(transport, revision, format!("spawn failed: {err}")))?;
            let stdout = process.child().stdout.take().unwrap();
            let mut stderr_pipe = process.child().stderr.take().unwrap();
            let stderr_thread = std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = stderr_pipe.read_to_end(&mut buf);
                String::from_utf8_lossy(&buf).into_owned()
            });
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            let startup_result = reader.read_line(&mut line).map_err(|err| {
                cell_error(
                    transport,
                    revision,
                    format!("read startup JSON failed: {err}"),
                )
            });
            let outcome = match startup_result.and_then(|_| {
                let record: Value = serde_json::from_str(line.trim()).map_err(|err| {
                    cell_error(
                        transport,
                        revision,
                        format!("invalid startup JSON {line:?}: {err}"),
                    )
                })?;
                let url = record["address"]
                    .as_str()
                    .ok_or_else(|| cell_error(transport, revision, "startup JSON missing address"))?
                    .to_owned();
                let token = record["token"]
                    .as_str()
                    .ok_or_else(|| cell_error(transport, revision, "startup JSON missing token"))?
                    .to_owned();
                Ok((url, token))
            }) {
                Ok((url, token)) => rt.block_on(async {
                    let http = reqwest_client();
                    let http_transport = StreamableHttpClientTransport::with_client(
                        http,
                        StreamableHttpClientTransportConfig::with_uri(url).auth_header(token),
                    );
                    let handler = PinnedClient { version };
                    let client = handler
                        .serve_with_lifecycle(http_transport, lifecycle)
                        .await
                        .map_err(|err| {
                            cell_error(transport, revision, format!("HTTP connect failed: {err}"))
                        })?;
                    let res = exercise_rmcp_client(&client, transport, revision, pg).await;
                    let _ = client.cancel().await;
                    res
                }),
                Err(err) => Err(err),
            };
            let _ = process.child().kill();
            let _ = process.child().wait();
            let stderr_text = stderr_thread.join().unwrap_or_default();
            outcome.map_err(|err| {
                if stderr_text.trim().is_empty() {
                    err
                } else {
                    format!("{err}\nstderr:\n{stderr_text}")
                }
            })
        }
    }
}

/// Covers: story:11-233
#[rstest]
#[case::stdio_2025_03_26(TransportKind::Stdio, "2025-03-26")]
#[case::http_2025_03_26(TransportKind::Http, "2025-03-26")]
#[case::stdio_2025_06_18(TransportKind::Stdio, "2025-06-18")]
#[case::http_2025_06_18(TransportKind::Http, "2025-06-18")]
#[case::stdio_2025_11_25(TransportKind::Stdio, "2025-11-25")]
#[case::http_2025_11_25(TransportKind::Http, "2025-11-25")]
#[case::stdio_2026_07_28(TransportKind::Stdio, "2026-07-28")]
#[case::http_2026_07_28(TransportKind::Http, "2026-07-28")]
fn rmcp_client_matrix_cell(#[case] transport: TransportKind, #[case] revision: &str) {
    // ADR 0070 (#1369): Pre-merge runs only the TypeScript v2 client on Linux;
    // Release, T3 (`GOODFETCH_MCP_MATRIX_FULL=1`), and direct `just mcp-matrix`
    // run every `rmcp` cell on Linux and the stdio cells on non-Linux.
    let suite = Variables::from_process()
        .suite()
        .expect("GOODFETCH_TEST_SUITE names a suite");
    let full_matrix =
        suite == Suite::Release || std::env::var("GOODFETCH_MCP_MATRIX_FULL").as_deref() == Ok("1");
    if !full_matrix && suite == Suite::PreMerge {
        return;
    }
    if cfg!(not(target_os = "linux")) && !matches!(transport, TransportKind::Stdio) {
        return;
    }
    let pg_env = TestEnv::new();
    let pg = ProvingGround::start(&pg_env, MATRIX_SEED).expect("start Proving ground");
    let result = run_rmcp_matrix_cell(COLLIE, &["mcp", "--attached"], transport, revision, &pg);
    assert_eq!(result, Ok(()), "matrix cell failed: {result:?}");
}

/// Covers: story:11-233
#[test]
fn rmcp_matrix_negotiation_edge_cases() {
    let env = TestEnv::new();
    write_trace_config(&env, None);
    let mut command = std::process::Command::new(COLLIE);
    command
        .env_clear()
        .envs(env.env_os())
        .args(["mcp", "--attached", "--http", "127.0.0.1:0"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let process = env.spawn(&mut command).unwrap();
    let stdout = process.child().stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let record: Value = serde_json::from_str(line.trim()).unwrap();
    let url = record["address"].as_str().unwrap().to_owned();
    let token = record["token"].as_str().unwrap().to_owned();

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let http = reqwest_client();

        let post = |body: Value| {
            let http = http.clone();
            let url = url.clone();
            let token = token.clone();
            async move {
                let resp = http
                    .post(&url)
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .header("authorization", format!("Bearer {token}"))
                    .json(&body)
                    .send()
                    .await
                    .unwrap();
                let status = resp.status().as_u16();
                let text = resp.text().await.unwrap();
                let trimmed = text.trim();
                let parsed = if trimmed.starts_with('{') {
                    serde_json::from_str(trimmed).ok()
                } else {
                    trimmed
                        .lines()
                        .map(str::trim)
                        .filter_map(|l| l.strip_prefix("data:").map(str::trim))
                        .find(|p| p.starts_with('{'))
                        .and_then(|p| serde_json::from_str(p).ok())
                };
                (status, parsed)
            }
        };

        let (_, older) = post(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "rmcp-negotiation-older", "version": "1.0.0" }
            }
        }))
        .await;
        assert_eq!(
            older
                .as_ref()
                .and_then(|v: &Value| v["result"]["protocolVersion"].as_str()),
            Some("2025-11-25")
        );

        let (_, newer) = post(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "initialize",
            "params": {
                "protocolVersion": "2099-01-01",
                "capabilities": {},
                "clientInfo": { "name": "rmcp-negotiation-newer", "version": "1.0.0" }
            }
        }))
        .await;
        assert_eq!(
            newer
                .as_ref()
                .and_then(|v: &Value| v["result"]["protocolVersion"].as_str()),
            Some("2025-11-25")
        );

        let (missing_status, missing_json) = post(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/list",
            "params": {}
        }))
        .await;
        assert!(
            missing_status >= 400
                || missing_json
                    .as_ref()
                    .is_some_and(|v: &Value| v.get("error").is_some()),
            "missing _meta version must be rejected: status={missing_status}, body={missing_json:?}"
        );

        let (stale_status, stale_json) = post(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/list",
            "params": {
                "_meta": { PROTOCOL_VERSION_META_KEY: "2024-11-05" }
            }
        }))
        .await;
        assert!(
            stale_status >= 400
                || stale_json
                    .as_ref()
                    .is_some_and(|v: &Value| v.get("error").is_some()),
            "stale _meta version must be rejected: status={stale_status}, body={stale_json:?}"
        );
    });

    let _ = process.child().kill();
    let _ = process.child().wait();
}

/// Cross-platform child command that writes `bytes` to stdout and exits,
/// avoiding Unix-only `/bin/sh` so Windows Release CI runs cleanly (ADR 0070).
fn bad_stdout_command(env: &TestEnv, file_name: &str, bytes: &[u8]) -> (String, Vec<String>) {
    let path = env.folder().join(file_name);
    std::fs::write(&path, bytes).unwrap();
    if cfg!(windows) {
        let shell = env
            .env()
            .get("ComSpec")
            .cloned()
            .unwrap_or_else(|| "cmd.exe".to_owned());
        (
            shell,
            vec!["/C".to_owned(), format!("type \"{}\"", path.display())],
        )
    } else {
        (
            "/bin/sh".to_owned(),
            vec!["-c".to_owned(), format!("cat '{}'", path.display())],
        )
    }
}

#[test]
fn rmcp_matrix_catches_non_jsonrpc_stdout_and_names_cell_on_failure() {
    // 1. StrictStdout catches non-JSON-RPC output
    let env = TestEnv::new();
    let (program, args) = bad_stdout_command(&env, "stray-stdout.txt", b"stray stdout line\n");
    let mut bad_cmd = env.process_command(&program);
    bad_cmd
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let proc = env.spawn(&mut bad_cmd).unwrap();
    let mut strict = StrictStdout::of(&proc)
        .unwrap()
        .within(Duration::from_secs(5));
    assert!(
        strict.try_next().is_err(),
        "StrictStdout must reject non-JSON-RPC line"
    );

    // 2. Failing stdio matrix cell error names client, transport, and revision
    let pg = ProvingGround::start(&env, MATRIX_SEED).expect("start Proving ground");
    let (bad_bin, bad_args) = bad_stdout_command(&env, "bad-stdio.txt", b"not jsonrpc\n");
    let bad_arg_refs: Vec<&str> = bad_args.iter().map(String::as_str).collect();
    let err = run_rmcp_matrix_cell(
        &bad_bin,
        &bad_arg_refs,
        TransportKind::Stdio,
        "2026-07-28",
        &pg,
    )
    .expect_err("bad stdio server must fail the matrix cell");
    assert!(err.contains("rmcp"), "error must name client: {err}");
    assert!(err.contains("stdio"), "error must name transport: {err}");
    assert!(
        err.contains("2026-07-28"),
        "error must name revision: {err}"
    );

    // 3. Failing HTTP matrix cell error names client, transport, and revision
    let http_err = run_rmcp_matrix_cell(
        &bad_bin,
        &bad_arg_refs,
        TransportKind::Http,
        "2025-11-25",
        &pg,
    )
    .expect_err("bad HTTP server must fail the matrix cell");
    assert!(
        http_err.contains("rmcp"),
        "error must name client: {http_err}"
    );
    assert!(
        http_err.contains("http"),
        "error must name transport: {http_err}"
    );
    assert!(
        http_err.contains("2025-11-25"),
        "error must name revision: {http_err}"
    );
}

#[test]
fn rmcp_matrix_cases_match_matrix_toml() {
    let manifest_path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/mcp/matrix.toml");
    let raw = std::fs::read_to_string(&manifest_path).expect("read conformance/mcp/matrix.toml");
    let mut manifest_cells = std::collections::BTreeSet::new();
    for block in raw.split("[[cell]]").skip(1) {
        let mut revision = None;
        let mut client = None;
        let mut transport = None;
        for line in block.lines() {
            let trimmed = line.trim();
            if let Some(v) = trimmed.strip_prefix("revision = ") {
                revision = Some(v.trim_matches('"').to_owned());
            } else if let Some(v) = trimmed.strip_prefix("client = ") {
                client = Some(v.trim_matches('"').to_owned());
            } else if let Some(v) = trimmed.strip_prefix("transport = ") {
                transport = Some(v.trim_matches('"').to_owned());
            }
        }
        if client.as_deref() == Some("rmcp")
            && let (Some(rev), Some(tr)) = (revision, transport)
        {
            manifest_cells.insert((tr, rev));
        }
    }
    let expected: std::collections::BTreeSet<(String, String)> = [
        ("stdio", "2025-03-26"),
        ("http", "2025-03-26"),
        ("stdio", "2025-06-18"),
        ("http", "2025-06-18"),
        ("stdio", "2025-11-25"),
        ("http", "2025-11-25"),
        ("stdio", "2026-07-28"),
        ("http", "2026-07-28"),
    ]
    .into_iter()
    .map(|(t, r)| (t.to_owned(), r.to_owned()))
    .collect();
    assert_eq!(
        manifest_cells, expected,
        "rmcp matrix cases must stay in parity with conformance/mcp/matrix.toml"
    );
}
