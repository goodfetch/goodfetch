//! J-058, "Connect a coding agent to the MCP server, read a page, finish a
//! Run, and see it in the CLI", on `mcp-stdio` and `mcp-http` (ADRs 0063,
//! 0070, 0137; spec #609, issue 1452).
#![expect(
    clippy::disallowed_methods,
    reason = "Journey test spawns goodfetch-collie mcp and drives an rmcp client"
)]

use std::io::{BufRead as _, BufReader, Read as _};
use std::path::Path;
use std::process::Stdio;

use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_support::{JourneyRun, browser_cache_in_home};
use rmcp::ServiceExt as _;
use rmcp::model::CallToolRequestParams;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use serde_json::{Map, Value};

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

const STEP_SETUP: &str = "Configure the Proving ground's Fake model and host resolution so the MCP server reaches only the local Proving ground";
const STEP_CONNECT: &str =
    "Connect an MCP client to Collie's MCP server with one config line and list the offered tools";
const STEP_READ_AND_FINISH: &str = "Start a Run, open a rendered page on the Proving ground, read its content, and finish the Run over MCP";
const STEP_CLI: &str = "List Runs through Collie's CLI to see the finished Run";

const CHECK_TOOLS: &str =
    "The MCP client connects with one config line and receives the browser profile's tools";
const CHECK_READ_FINISH: &str =
    "The MCP server navigates to the rendered page, reads its content, and finishes the Run";
const CHECK_CLI_RUN: &str = "The finished Run is visible in the CLI's run list";

#[derive(Clone, Copy)]
enum Transport {
    Stdio,
    Http,
}

fn call_structured<S>(
    rt: &tokio::runtime::Runtime,
    client: &rmcp::service::RunningService<rmcp::RoleClient, S>,
    name: &'static str,
    arguments: Map<String, Value>,
) -> Value
where
    S: rmcp::service::Service<rmcp::RoleClient>,
{
    let result = rt
        .block_on(client.call_tool(CallToolRequestParams::new(name).with_arguments(arguments)))
        .unwrap_or_else(|error| panic!("MCP tool `{name}` call failed: {error}"));
    assert_ne!(
        result.is_error,
        Some(true),
        "MCP tool `{name}` returned error: {result:?}"
    );
    result
        .structured_content
        .unwrap_or_else(|| panic!("MCP tool `{name}` missing structuredContent"))
}

fn exercise_browser_session<S>(
    rt: &tokio::runtime::Runtime,
    client: &rmcp::service::RunningService<rmcp::RoleClient, S>,
    rendered_url: &str,
) -> (Vec<String>, String, String, String)
where
    S: rmcp::service::Service<rmcp::RoleClient>,
{
    let tools: Vec<String> = rt
        .block_on(client.list_all_tools())
        .expect("list_all_tools")
        .into_iter()
        .map(|tool| tool.name.into_owned())
        .collect();

    let started = call_structured(rt, client, "run_start", Map::new());
    let run_id = started["run_id"]
        .as_str()
        .expect("run_start returns run_id")
        .to_owned();

    let mut session_args = Map::new();
    session_args.insert("run_id".to_owned(), Value::String(run_id.clone()));
    let session = call_structured(rt, client, "run_new_session", session_args);
    let session_id = session["session_id"]
        .as_str()
        .expect("run_new_session returns session_id")
        .to_owned();

    let mut page_args = Map::new();
    page_args.insert("session_id".to_owned(), Value::String(session_id));
    let opened = call_structured(rt, client, "session_new_page", page_args);
    let page_id = opened["page_id"]
        .as_str()
        .expect("session_new_page returns page_id")
        .to_owned();

    let mut goto_args = Map::new();
    goto_args.insert("page_id".to_owned(), Value::String(page_id.clone()));
    goto_args.insert("url".to_owned(), Value::String(rendered_url.to_owned()));
    let _ = call_structured(rt, client, "page_goto", goto_args);

    let mut read_args = Map::new();
    read_args.insert("page_id".to_owned(), Value::String(page_id));
    read_args.insert(
        "fields".to_owned(),
        serde_json::json!({
            "body": { "locator": { "kind": "css", "selector": "body" } }
        }),
    );
    let read_result = call_structured(rt, client, "page_read", read_args);
    let page_text = read_result["values"]["body"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();

    let mut finish_args = Map::new();
    finish_args.insert("run_id".to_owned(), Value::String(run_id.clone()));
    let finished = call_structured(rt, client, "run_finish", finish_args);
    let status = finished["lifecycle"]
        .as_str()
        .unwrap_or_default()
        .to_owned();

    (tools, run_id, page_text, status)
}

#[expect(
    clippy::too_many_lines,
    reason = "a Journey variant is one test of its every step and check, in its file's order (TESTING.md, Journeys)"
)]
fn run_variant(surface: &str, transport: Transport) {
    let mut run = JourneyRun::start("J-058", surface, Path::new(COLLIE), ResultDocument::journey)
        .unwrap_or_else(|error| panic!("J-058 {surface} starts: {error}"));

    let mut rendered_url = String::new();
    let mut offered_tools = Vec::new();
    let mut run_id = String::new();
    let mut page_text = String::new();
    let mut finish_status = String::new();
    let mut cli_runs = Value::Null;

    run.step(STEP_SETUP, |run| {
        let proving_ground = run.proving_ground().expect("J-058 has a Proving ground");
        browser_cache_in_home(run.env()).expect("Playwright's Chrome for Testing is installed");
        run.env()
            .user_configuration(&proving_ground.description().reaching());
        rendered_url = proving_ground
            .start_url("rendered/2")
            .expect("rendered/2 start URL is served");
    });

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");

    let _ = rustls::crypto::ring::default_provider().install_default();

    let mut http_process = None;
    let mut http_stderr = None;
    let mut http_endpoint = (String::new(), String::new());

    run.step(STEP_CONNECT, |run| match transport {
        Transport::Stdio => {
            let mut command = tokio::process::Command::new(run.engine());
            command
                .env_clear()
                .envs(run.env().env_os())
                .args(["mcp", "--attached"])
                .stderr(Stdio::piped());
            offered_tools = rt.block_on(async {
                let child = TokioChildProcess::new(command).expect("spawn goodfetch-collie mcp");
                let client = ().serve(child).await.expect("rmcp stdio connects");
                let tools = client
                    .list_all_tools()
                    .await
                    .expect("list_all_tools over stdio")
                    .into_iter()
                    .map(|tool| tool.name.into_owned())
                    .collect();
                let _ = client.cancel().await;
                tools
            });
        }
        Transport::Http => {
            let mut command = run.env().process_command(run.engine());
            command
                .args(["mcp", "--http", "--attached"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let process = run.env().spawn(&mut command).expect("spawn mcp --http");
            let stdout = process.child().stdout.take().expect("stdout");
            let stderr = process.child().stderr.take().expect("stderr");
            let stderr_thread = std::thread::spawn(move || {
                let mut buf = String::new();
                let mut reader = BufReader::new(stderr);
                let _ = reader.read_to_string(&mut buf);
                buf
            });
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            assert!(
                reader.read_line(&mut line).expect("read startup line") > 0,
                "mcp --http prints its startup record"
            );
            let record: Value =
                serde_json::from_str(line.trim()).expect("valid JSON startup record");
            let url = record["address"]
                .as_str()
                .expect("address field")
                .to_owned();
            let token = record["token"].as_str().expect("token field").to_owned();
            let http = reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("reqwest client");
            offered_tools = rt.block_on(async {
                let transport = StreamableHttpClientTransport::with_client(
                    http,
                    StreamableHttpClientTransportConfig::with_uri(url.clone())
                        .auth_header(token.clone()),
                );
                let client = ().serve(transport).await.expect("rmcp http connects");
                let tools = client
                    .list_all_tools()
                    .await
                    .expect("list_all_tools over http")
                    .into_iter()
                    .map(|tool| tool.name.into_owned())
                    .collect();
                let _ = client.cancel().await;
                tools
            });
            http_endpoint = (url, token);
            http_process = Some(process);
            http_stderr = Some(stderr_thread);
        }
    });

    run.step(STEP_READ_AND_FINISH, |run| match transport {
        Transport::Stdio => {
            let mut command = tokio::process::Command::new(run.engine());
            command
                .env_clear()
                .envs(run.env().env_os())
                .args(["mcp", "--attached"])
                .stderr(Stdio::piped());
            let client = rt.block_on(async {
                let child = TokioChildProcess::new(command).expect("spawn goodfetch-collie mcp");
                ().serve(child).await.expect("rmcp stdio connects")
            });
            let (_, id, text, status) = exercise_browser_session(&rt, &client, &rendered_url);
            run_id = id;
            page_text = text;
            finish_status = status;
            let _ = rt.block_on(client.cancel());
        }
        Transport::Http => {
            let (url, token) = &http_endpoint;
            let http = reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("reqwest client");
            let client = rt.block_on(async {
                let transport = StreamableHttpClientTransport::with_client(
                    http,
                    StreamableHttpClientTransportConfig::with_uri(url.clone())
                        .auth_header(token.clone()),
                );
                ().serve(transport).await.expect("rmcp http connects")
            });
            let (_, id, text, status) = exercise_browser_session(&rt, &client, &rendered_url);
            run_id = id;
            page_text = text;
            finish_status = status;
            let _ = rt.block_on(client.cancel());
            if let Some(process) = http_process.take() {
                let _ = process.child().kill();
                let _ = process.child().wait();
            }
            if let Some(thread) = http_stderr.take() {
                let _ = thread.join();
            }
        }
    });

    run.step(STEP_CLI, |run| {
        let output = run
            .command()
            .args(["run", "list", "--attached", "--json"])
            .output()
            .expect("goodfetch-collie run list runs");
        assert!(
            output.status.success(),
            "run list failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        cli_runs =
            serde_json::from_slice(&output.stdout).expect("run list prints valid JSON document");
    });

    run.check(CHECK_TOOLS, |_| {
        for required in [
            "run_start",
            "run_new_session",
            "session_new_page",
            "page_goto",
            "page_read",
            "run_finish",
        ] {
            assert!(
                offered_tools.iter().any(|name| name == required),
                "browser profile must offer `{required}`; got {offered_tools:?}"
            );
        }
    });

    run.check(CHECK_READ_FINISH, |_| {
        assert!(!run_id.is_empty(), "run_id must be non-empty");
        assert!(
            !page_text.is_empty(),
            "rendered page read must return non-empty content"
        );
        assert_eq!(finish_status, "finished");
    });

    run.check(CHECK_CLI_RUN, |_| {
        let listed = cli_runs["runs"]
            .as_array()
            .expect("run list JSON has `runs` array");
        assert!(
            listed
                .iter()
                .any(|entry| entry["run_id"].as_str() == Some(run_id.as_str())),
            "CLI run list must include finished Run `{run_id}`; got {cli_runs}"
        );
    });

    run.finish()
        .unwrap_or_else(|error| panic!("J-058 {surface} finishes: {error}"))
        .assert_proved();
}

#[test]
fn mcp_stdio() {
    run_variant("mcp-stdio", Transport::Stdio);
}

#[test]
fn mcp_http() {
    run_variant("mcp-http", Transport::Http);
}
