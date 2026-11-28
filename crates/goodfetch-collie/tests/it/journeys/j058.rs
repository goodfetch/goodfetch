//! J-058, "Connect a coding agent to the MCP server, read a page, finish a
//! Run, and see it in the CLI", on `mcp-stdio` and `mcp-http` (ADRs 0063,
//! 0070, 0137; spec #609, issue 1452).
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_support::{
    JourneyRun, McpHttpJourneyClient, McpJourneyOptions, McpStdioJourneyClient,
    browser_cache_in_home,
};
use serde_json::{Value, json};

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

const STEP_SETUP: &str = "Configure local Proving ground host resolution (including the Fake model host) with no external model credentials";
const STEP_CONNECT: &str =
    "Connect an MCP client to Collie's MCP server with one config line and list the offered tools";
const STEP_READ_AND_FINISH: &str = "Start a Run, open a rendered page on the Proving ground, read its script-rendered fields, and finish the Run over MCP";
const STEP_CLI: &str = "List Runs through Collie's CLI to see the finished Run";

const CHECK_TOOLS: &str =
    "The MCP client connects with one config line and receives the browser profile's tools";
const CHECK_READ: &str = "The MCP server reads the script-rendered item fields (shadow DOM name, AJAX price, and iframe description) accurately";
const CHECK_CLI_RUN: &str = "The finished Run is visible in the CLI's run list";

#[derive(Clone, Copy)]
enum Transport {
    Stdio,
    Http,
}

/// RAII wrapper holding one live MCP Journey client across steps so any panic
/// tears down the child process before `JourneyRun::finish()`.
enum McpClient {
    Stdio(Option<McpStdioJourneyClient>),
    Http(Option<McpHttpJourneyClient>),
}

impl McpClient {
    fn start<C>(run: &JourneyRun<C>, transport: Transport) -> Self {
        let options = McpJourneyOptions::default();
        match transport {
            Transport::Stdio => Self::Stdio(Some(
                McpStdioJourneyClient::start(run, &options).expect("MCP stdio client starts"),
            )),
            Transport::Http => Self::Http(Some(
                McpHttpJourneyClient::start(run, &options).expect("MCP HTTP client starts"),
            )),
        }
    }

    fn list_tools(&mut self) -> Vec<String> {
        let tools = match self {
            Self::Stdio(client) => client
                .as_mut()
                .expect("MCP stdio client open")
                .list_tools()
                .expect("tools/list over stdio"),
            Self::Http(client) => client
                .as_mut()
                .expect("MCP HTTP client open")
                .list_tools()
                .expect("tools/list over http"),
        };
        tools.into_iter().map(|tool| tool.name).collect()
    }

    fn call_structured(&mut self, name: &str, arguments: &Value) -> Value {
        let result = match self {
            Self::Stdio(client) => client
                .as_mut()
                .expect("MCP stdio client open")
                .call_tool(name, arguments)
                .unwrap_or_else(|error| panic!("MCP stdio tool `{name}` failed: {error}")),
            Self::Http(client) => client
                .as_mut()
                .expect("MCP HTTP client open")
                .call_tool(name, arguments)
                .unwrap_or_else(|error| panic!("MCP HTTP tool `{name}` failed: {error}")),
        };
        assert_ne!(
            result.get("isError").and_then(Value::as_bool),
            Some(true),
            "MCP tool `{name}` returned error: {result:?}"
        );
        result
            .get("structuredContent")
            .cloned()
            .unwrap_or_else(|| panic!("MCP tool `{name}` missing structuredContent: {result:?}"))
    }

    fn close(mut self) {
        match &mut self {
            Self::Stdio(client) => {
                if let Some(stdio) = client.take() {
                    stdio
                        .close()
                        .expect("MCP stdio closes cleanly with StrictStdout");
                }
            }
            Self::Http(client) => {
                if let Some(http) = client.take() {
                    http.close();
                }
            }
        }
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        match self {
            Self::Stdio(client) => {
                if let Some(stdio) = client.take() {
                    let _ = stdio.close();
                }
            }
            Self::Http(client) => {
                if let Some(http) = client.take() {
                    http.close();
                }
            }
        }
    }
}

fn non_empty_str(values: &Value, key: &str) -> Option<String> {
    values[key]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn exercise_browser_session(client: &mut McpClient, rendered_url: &str) -> (String, Value, String) {
    let started = client.call_structured("run_start", &json!({}));
    let run_id = started["run_id"]
        .as_str()
        .expect("run_start returns run_id")
        .to_owned();

    let session = client.call_structured("run_new_session", &json!({ "run_id": run_id }));
    let session_id = session["session_id"]
        .as_str()
        .expect("run_new_session returns session_id")
        .to_owned();

    let opened = client.call_structured("session_new_page", &json!({ "session_id": session_id }));
    let page_id = opened["page_id"]
        .as_str()
        .expect("session_new_page returns page_id")
        .to_owned();

    let _ = client.call_structured(
        "page_goto",
        &json!({ "page_id": page_id, "url": rendered_url }),
    );

    // `ITEM_SCRIPT` populates the shadow-root `h1.name` and AJAX `span.price`
    // asynchronously after `load`; poll `page_read` within a short deadline
    // until the AJAX-populated `span.price` is present, then read the shadow
    // DOM heading from `page_formats`.
    let deadline = Instant::now() + Duration::from_secs(10);
    let (id, price, details_url) = loop {
        let read = client.call_structured(
            "page_read",
            &json!({
                "page_id": page_id,
                "fields": {
                    "id": {
                        "locator": { "kind": "css", "selector": "item-card" },
                        "attribute": "data-id"
                    },
                    "price": {
                        "locator": { "kind": "css", "selector": "span.price" },
                        "attribute": "data-price"
                    },
                    "details_url": {
                        "locator": { "kind": "css", "selector": "iframe.details" },
                        "attribute": "src"
                    }
                }
            }),
        );
        let values = &read["values"];
        if let (Some(id), Some(price), Some(details_url)) = (
            non_empty_str(values, "id"),
            non_empty_str(values, "price"),
            non_empty_str(values, "details_url"),
        ) {
            break (id, price, details_url);
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for rendered/2 script fields; last read: {read}"
        );
        thread::sleep(Duration::from_millis(50));
    };

    let formats = client.call_structured(
        "page_formats",
        &json!({
            "page_id": page_id,
            "formats": { "markdown": { "content": "full" } }
        }),
    );
    let markdown = formats["markdown"]
        .as_str()
        .unwrap_or_else(|| panic!("rendered/2 page_formats missing markdown: {formats}"));
    let name = markdown
        .lines()
        .find_map(|line| line.trim().strip_prefix("# ").map(str::trim))
        .filter(|heading| !heading.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            panic!("rendered/2 shadow-root h1.name missing from markdown: {markdown:?}")
        });

    let _ = client.call_structured(
        "page_goto",
        &json!({ "page_id": page_id, "url": details_url }),
    );
    let details = client.call_structured(
        "page_read",
        &json!({
            "page_id": page_id,
            "fields": {
                "description": {
                    "locator": { "kind": "css", "selector": "p.description" }
                }
            }
        }),
    );
    let description = non_empty_str(&details["values"], "description")
        .unwrap_or_else(|| panic!("rendered/2 details iframe missing description: {details}"));

    let finished = client.call_structured("run_finish", &json!({ "run_id": run_id }));
    let lifecycle = finished["lifecycle"]
        .as_str()
        .unwrap_or_default()
        .to_owned();

    let record = json!({
        "id": id,
        "name": name,
        "price": price,
        "description": description,
    });
    (run_id, record, lifecycle)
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
    let mut rendered_record = Value::Null;
    let mut finish_lifecycle = String::new();
    let mut cli_runs = Value::Null;

    {
        let mut client: Option<McpClient> = None;

        run.step(STEP_SETUP, |run| {
            let proving_ground = run.proving_ground().expect("J-058 has a Proving ground");
            browser_cache_in_home(run.env()).expect("Playwright's Chrome for Testing is installed");
            run.env()
                .user_configuration(&proving_ground.description().reaching());
            run.env().log_level("trace");
            rendered_url = proving_ground
                .start_url("rendered/2")
                .expect("rendered/2 start URL is served");
        });

        run.step(STEP_CONNECT, |run| {
            let mut started = McpClient::start(run, transport);
            offered_tools = started.list_tools();
            client = Some(started);
        });

        run.step(STEP_READ_AND_FINISH, |_| {
            let mut active = client
                .take()
                .expect("MCP client connected in previous step");
            let (id, record, lifecycle) = exercise_browser_session(&mut active, &rendered_url);
            run_id = id;
            rendered_record = record;
            finish_lifecycle = lifecycle;
            active.close();
        });
    }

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

    run.expect_task(
        CHECK_READ,
        &json!({ "status": "success", "records": [rendered_record] }),
    );

    run.check(CHECK_CLI_RUN, |_| {
        assert_eq!(finish_lifecycle, "finished");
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
